---
name: hlab-bus
description: "Use when reading or watching hlab bus telemetry."
version: "1.0"
platforms: [linux]
author: Hermes Agent
license: MIT
metadata:
  hermes:
    tags: [homelab, telemetry, mqtt, gpu, thermal, presence, storage]
---

# Reading the hlab bus

A homelab state channel: one broker on an always-on box, one read-only
`rhlab bus agent` per box, retained MQTT state. You read it instead of SSHing
into boxes to ask what they are doing. Every box publishes the same topic shape,
so one skill covers all of them.

Read-only is the default and the normal case. Writes exist only where the owner
set `allow_writes = true` **and** named the action; the daemon revalidates every
argument, so an action that is not listed refuses with a named error. Do not
improvise an SSH write for an unlisted action, and never edit sysfs directly.
`chlab bus ...` is a byte-for-byte copy of `rhlab bus ...` (status|watch|cmd); use
whichever is installed.

## Read it

```sh
rhlab bus status                        # one line per box: state, age, groups
rhlab bus watch 'hlab/+/telemetry/#'    # live messages, one line each
rhlab bus watch --duration 60 'hlab/<box>/telemetry/gpu'
rhlab bus selftest --live --expect box1,box2   # every named box online + fresh
```

`bus status` reads retained state, so the answer is current as of each message's
`ts` — no polling loop. It needs the reader config (`~/.config/hlab/reader.conf`:
`broker`, `user`, `password_file`). A generic MQTT client works too:

```sh
mosquitto_sub -h <broker> -u <user> -P <pass> -t 'hlab/+/telemetry/gpu' -C 1
```

## Topic layout (v1 — final for the current release)

```
hlab/<box>/state                  retained  {"state":"online|offline","boot":<epoch>,
                                             "agent":"rhlab","agent_version":"x.y"}
hlab/<box>/telemetry/cpu          retained  sensor, tctl_c, load1, freq_mhz
hlab/<box>/telemetry/gpu          retained  vendor, edge_c, junction_c, mem_temp_c,
                                             fan_rpm, fan_pct, power_w,
                                             vram_used_mb, vram_total_mb, busy_pct
hlab/<box>/telemetry/mem          retained  total_mb, avail_mb, used_pct
hlab/<box>/telemetry/services     retained  units: [{unit, active}]
hlab/<box>/telemetry/storage      retained  pools: [{pool, state, used_pct?}]
hlab/<box>/cmd                    request   {v,ts,id,action,args,caller,reply_to}
hlab/<box>/reply/<id>             response  {ok,result|error,took_ms} (then ack first)
```

Every payload: `{"v":1,"ts":<epoch>,"box":...,"group":...,"interval_ms":...}`.
Groups that a box cannot measure are simply absent: no `gpu` on a box without a
GPU, no `storage` where there are no ZFS pools.

## Staleness rules (do not skip these)

- `ts` is the publisher's clock. Compare against **now**, not against when you
  happened to read the topic.
- Budgets: `gpu` fresh < 6 s, stale 6–30 s, refuse > 30 s. `cpu`/`mem`/`storage`:
  fresh < 3 × `interval_ms`, refuse > 10 ×. `services`: fresh < 60 s, refuse >
  5 min. `state`: presence is republished on the heartbeat, so fresh <
  `heartbeat` × `interval_ms` (6 × 10 s = 60 s by default), refuse > 3 × that.
- Stale telemetry is fine for "what was it doing", never for "what is it doing
  now". Say which one you are reporting.
- **Missing field ≠ zero.** A metric that could not be read is absent. "No
  `junction_c`" means unknown, not 0 °C and not cool. A pool with no `used_pct`
  means capacity was not readable, not 0 %.
- `state: offline` is a broker last-will with **no `ts`** — date it by when you
  received it. Absence of any state topic means the box was never seen, which is
  different from offline.

## Allowlist (the whole write surface)

| action      | args                     | bounds / enum       | notes                    |
|-------------|--------------------------|---------------------|--------------------------|
| `power-cap` | `watts` int              | configured min/max ∩ card min/max | readback: `result.readback_watts` |
| `fan-mode`  | `mode` enum              | `auto` \| `manual`  | readback: `pwm1_enable`  |

Nothing else exists. `fan-duty`, `render-arm`, `service-restart` and
`endpoint-health` are named in the design brief but **not implemented** — an
attempt returns `not-allowed`. Never promise them.

```sh
rhlab bus cmd <box> power-cap --watts <configured-watts> --caller my-agent
rhlab bus cmd <box> fan-mode --mode auto --caller my-agent
rhlab bus cmd <box> power-cap --watts <outside-configured-range> --caller my-agent   # -> out-of-range
```

Refusals: `not-allowed` (writes off, action unlisted, or unknown action),
`bad-args` (wrong type/missing), `out-of-range`, `stale-request` (message older
than `request_max_age_s`), `unsupported` (no amdgpu hwmon), `io-error`.

Rules for an agent driving a write:

- Send one command, wait for its final reply. Do not retry a command whose
  reply timed out by re-sending a new id — the first may have executed. Reuse
  the same id to get the cached reply instead.
- `power-cap` is reversible with `power-cap <previous_watts>`; the reply
  includes the previous value. `fan-mode` is reversible the same way.
- `fan-mode manual` does not set a duty cycle; it only hands control to the
  current `pwm1`.
- Replies arrive in ~0.5 s (the agent drains its socket across the tick), so a
  timeout of 10 s means no reply was published, not a slow agent.
- Audit lines are the record: `state_dir/audit.jsonl`, size-capped and rotated.
  Reads of the log are fine; never edit it.

## Interpreting the numbers

- Under load a GPU junction temperature climbs ~1–2 °C/s; a 20 s burst shows as
  a 30–40 °C rise in `gpu.junction_c` with `power_w` jumping to the cap and
  `busy_pct` to ~99. A rise in `fan_rpm` only after that is normal (firmware
  curve), not a fault.
- `boot` changing between two `online` messages for the same box means a reboot;
  a telemetry gap without a `boot` change is a loss of connection, not a reboot.
- `interval_ms` is in each message: use the box's own cadence when judging gaps.
- `storage.pools[].state` is the ZFS pool health (`ONLINE`, `DEGRADED`, ...).
  Report it as the pool reports it; do not map it to "fine" yourself.

## When something looks wrong

1. `rhlab bus status` — is the box `online`, what is `age`?
2. Is the group present but old? Broker up, agent wedged.
3. Group absent? Old agent version or a config without that group.
4. Nothing for the box at all? Broker unreachable or the client authenticated
   with the wrong identity — a refused connection is silent at QoS0, so check by
   subscribing to a topic you know exists.
5. `rhlab bus selftest --live --expect <box>` gives a single PASS/FAIL per box.

Do not "fix" a stale reading by SSHing in and restarting the agent unless the
owner asked: a wedged agent and a dead network look identical from here, and
only one of them is fixed by a restart.