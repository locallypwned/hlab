# hlab bus protocol — v1

Transport: MQTT 3.1.1 over a private network (tailnet or LAN). Broker
authenticates each box with one shared identity in phase 1; per-box identities
are a broker-side change that does not touch this spec.

The bus is never public. A listener on `0.0.0.0` is a bug, not a deployment
option.

## Message envelope

Every message, including presence and last-will, is one JSON object on one line:

```json
{"v":1,"ts":1796617985,"box":"node-a","group":"gpu","interval_ms":2000,"boot":1796429699,"junction_c":72,"power_w":145}
```

| field | meaning |
|---|---|
| `v` | protocol version. Starts at 1 on the first message ever published. |
| `ts` | publisher's epoch seconds at publish time. Authoritative for staleness. |
| `box` | topic box segment, repeated so a payload is self-describing. |
| `group` | telemetry group (`cpu`/`gpu`/`mem`/`services`/`storage`); absent on state. |
| `interval_ms` | publisher cadence, so a consumer can size its staleness window. |
| `boot` | publisher boot epoch (`/proc/stat btime`), to tell a reboot from a gap. |

Rules:

- **Additive only.** New optional fields are allowed. A field name is never
  reused with new semantics, and an existing field never changes meaning or
  units. Consumers ignore unknown fields.
- **Units are in the field name**: `_c` Celsius, `_w` watts, `_rpm`, `_mb`
  mebibytes, `_pct` percent, `ms` milliseconds.
- **Missing ≠ zero.** A metric that could not be read is absent, never 0. A
  consumer must treat absence as unknown, not as "safe".

## Retained state

Telemetry and presence are published with the MQTT retain flag. A subscriber
that connects at any time receives the current state immediately, with no
request. This is the whole point: no polling.

Publication policy: **publish on change, plus heartbeat.** Every group is
compared body-only (the envelope's `ts` does not count) against the last
published body; identical bodies are published every `heartbeat` intervals.
A quiet box therefore produces one message per group per heartbeat, and its
`ts` still advances.

## Presence

`hlab/<box>/state`, retained:

```json
{"v":1,"ts":...,"state":"online","box":"node-a","agent":"rhlab","agent_version":"1.4.0","boot":...,"interval_ms":2000}
```

Kinds: `online`, `offline`. `online` is republished on every heartbeat, so the
`ts` on the state topic is a liveness signal: a state message older than about
twice the heartbeat interval means the agent stopped publishing, even when the
last-will has not fired yet (a partition the broker has not noticed). Without
that refresh, `state.ts` freezes at connect time and a healthy box reads as
"online, 600 s old" — indistinguishable from a wedged one. `offline` is the MQTT last-will, fixed at connect
time, so it carries no `ts`; a consumer dates it by receipt time (or by the
`state` topic's prior `ts`). A missing state topic is not "fine" — it means the
box was never seen by this broker. `boot` changing between two `online`
messages means the box rebooted.

## Staleness

A consumer compares `now - ts` against a budget it chooses per group:

| group | fresh | stale | refuse |
|---|---|---|---|
| gpu (2 s interval) | < 6 s | 6–30 s | > 30 s |
| cpu / mem / storage (2–10 s) | < 3 × interval | < 10 × interval | beyond |
| services (slow) | < 60 s | < 300 s | beyond |

Stale data is still useful for "what was it doing", never for "what is it doing
now". Nothing in phase 2 acts on stale telemetry: a write request carries its
own `ts` and the agent refuses expired requests.

## Commands (phase 2: power-cap, fan-mode)

```
request   hlab/<box>/cmd          {"v":1,"ts":...,"id":"<id>","action":"power-cap","args":{"watts":150},"reply_to":"hlab/<box>/reply/<id>","caller":"<name>"}
ack       hlab/<box>/reply/<id>   {"v":1,"ts":...,"id":"<id>","action":"power-cap","ack":true}
reply     hlab/<box>/reply/<id>   {"v":1,"ts":...,"id":"<id>","ok":true,"took_ms":0,"result":{"applied_watts":150,"readback_watts":150,"previous_watts":175,"config_min_w":120,"config_max_w":180,"cap_min_w":120,"cap_max_w":175}}
error     hlab/<box>/reply/<id>   {"v":1,"ts":...,"id":"<id>","ok":false,"error":"out-of-range","detail":"watts must be within configured and hardware bounds","took_ms":0}
```

- `id` is mandatory, 1..128 chars of `[A-Za-z0-9._:-]`. The reply topic is
  **computed by the agent** as `hlab/<box>/reply/<id>`; `reply_to` is
  informational and never followed, so a request cannot redirect a reply.
- At most 32 inbound packets are drained per telemetry tick; the rest stay in
  the socket, so a command flood cannot starve telemetry.
- An `ack` is published on receipt, before validation. A write is never
  fire-and-forget: the caller waits for the final `ok` message.
- Requests whose `ts` differs from the agent clock by more than
  `request_max_age_s` (default 30) are refused `stale-request`. This rejects
  requests that were queued and fired after the caller gave up.
- Duplicate `id` within the last 64 requests replays the cached final reply and
  does **not** re-run the write (`"duplicate":true` in the audit line).
- Missing or wrongly typed args are `bad-args`; outside the configured bounds or
  out-of-hardware values are `out-of-range`; unlisted actions are
  `not-allowed`; a write that cannot be read back is `io-error`.
- The agent publishes telemetry and serves commands from one thread, so a write
  cannot race a probe read. Commands are drained across the whole tick, not
  once per interval (see Reply latency, phase 4): a command is handled as it
  arrives, about 500 ms end to end, never a full telemetry interval.
- Every request, including malformed and refused ones, appends one line to the
  size-capped audit log.

## Not in v1 and why

- **QoS 1/2.** A private hop with retained state makes duplicate suppression
  redundant; a lost publish is corrected by the next change or heartbeat.
  Revisit if a box ever crosses a lossy link.
- **TLS.** The transport is a WireGuard tailnet. Adding TLS would mean a
  certificate per box for no threat-model gain here.
- **Sessions with `clean_session=false`.** Presence plus retained topics give
  the same "consumer gets state on connect" property without broker-side state
  to reason about.

## Reply latency (phase 4)

Commands are drained across the whole tick, not once per `interval_ms`: while the
agent waits for its next publish it keeps reading the socket with a 500 ms idle
timeout, so a command is handled as it arrives. Measured after the change:
514–546 ms end-to-end for an off-list refusal on four boxes with
`interval_ms = 10000`. The earlier build drained once per tick and produced
0–10 s latency plus ~50 % client timeouts at `--timeout 5`; that is a regression
class worth keeping out: **a reply must never wait for the telemetry cadence.**

`rhlab bus selftest --live` is the check that catches it: it asserts each named
box has a retained `online` state fresher than `--max-age`.
