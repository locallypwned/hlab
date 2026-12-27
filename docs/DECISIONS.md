# Decisions and why

Each entry: the choice, the alternative that lost, and what would change the
answer.

## 1. MQTT 3.1.1, hand-rolled, no crates

**Chosen:** `std::net` client implementing CONNECT, PUBLISH QoS0 + retain,
SUBSCRIBE QoS0, PINGREQ/PINGRESP, DISCONNECT (~200 lines).
**Rejected:** `rumqttc`/`paho` (crate tree, async runtime or C lib), MQTT 5
(no feature here needs it), raw TCP with a bespoke framing (one more protocol
to get wrong when interop is free with MQTT).
**Why:** the agent must be one static binary with no dependency surface, and the
protocol subset that retained telemetry needs is small enough to read in a
sitting. Interop is kept by using a real broker: `mosquitto_sub` decodes our
messages and `rhlab` decodes `mosquitto_pub` ones, in both directions.
**Would change it:** TLS or WebSocket requirement, or QoS1 with broker-side
dedupe — both argue for a real client library.

## 2. Retained state + presence, not a message stream

**Chosen:** telemetry and presence retained; publish on change plus heartbeat.
**Rejected:** firehose with consumer-side aggregation, request/response polling.
**Why:** the stated failure is "polling is too slow and the connect is the slow
part". Retain inverts it: one connect delivers current state; the consumer's
freshness question is answered by `ts`, not by its own loop period. It also
makes a restarted consumer instant, and a quiet box cheap.
**Cost:** the broker holds one message per group per box — bounded and small.
**Would change it:** high-rate sampling for waveform capture, which belongs on a
separate topic with an explicit "stream" marker.

## 3. Change-detection compares the body, not the envelope

Learned while testing: comparing the whole payload meant `ts` differed every
tick, so every group published every tick and the "on change" rule was a no-op.
The comparison now uses the metric body only; heartbeat governs the quiet case.
The 76 s capture shows the consequence honestly: a 2 s grid with one 4 s gap
where two consecutive bodies were identical.

## 4. Presence via last-will, `offline` without `ts`

**Chosen:** retained `hlab/<box>/state`, `online` republished on every connect,
last-will = `{"v":1,"state":"offline",...}`.
**Rejected:** client-side timeout detection on the consumer, agent-side goodbye
publish on SIGTERM.
**Why:** the last-will is broker-generated, so it survives SIGKILL, OOM, and
network partition — the cases where a polite goodbye never runs. It cannot carry
a meaningful `ts` (fixed at connect time), so consumers date it by receipt; that
is documented rather than papered over with a stale timestamp that would look
authoritative.

## 5. Shared broker identity in phase 1, per-box later

**Chosen:** one `hlab` identity, password in a 0600 env file, broker bound to a
single private address.
**Why:** on a tailnet, the network already identifies the peer; the password is
anti-accident, not anti-adversary. Per-box identities (ACL per topic) are a
broker-side change with no wire impact, so they do not block phase 2.
**Would change it:** any box that is not exclusively the owner's, or a listener
reachable by more than the tailnet.

## 6. systemd system agent, dedicated user, `ProtectSystem=strict`

**Chosen:** a system unit running as the dedicated `rhlab` system user (the
privilege split itself is 9), with `NoNewPrivileges`, `ProtectSystem=strict`,
`ProtectHome=yes`, `PrivateTmp=yes`, `MemoryMax=64M`, `TasksMax=16`. The
installer generates this unit; `install/hlab-agent.system.service` tracks the
same shape.
**Why:** the agent reads sysfs and writes one state directory; a system unit
under a dedicated account gives it exactly that and nothing else, and it runs
from boot with no user session to depend on.
**History:** phase 1 ran a systemd --user unit with read-only home. The first
write action in phase 2 moved the agent to this system shape, where the grant
could be scoped to exactly the files that action touches (9). The old user
template is gone; nothing installs it.

## 7. Generic discovery instead of per-box code

**Chosen:** hwmon by `name`, temps by `*_label`, GPU memory by whichever
`card*/device` node answers, `nvidia-smi` as fallback, services from config.
**Rejected:** a `--box node-a` branch or a Box A defaults table.
**Why:** the package has to be installable by a stranger. The cost is extra
probes (a handful of `read_to_string` calls every 2 s) and accepting that
unusual hardware may publish fewer fields rather than fail.

## 8. One line per message, compact JSON on the wire

`json::compact` is the wire form; `json::dumps` stays the pretty form for human
documents and the last-good state file. A consumer parses a line, not a document.

## 9. Dedicated system user + udev grant, not root or sudo

**Chosen:** `User=rhlab`, group write on exactly `power1_cap` and
`pwm1_enable`, set by a udev rule. The agent installer copies the rule into
`/etc/udev/rules.d/` only when the effective config enables writes, unless
`HLA_INSTALL_UDEV_RULES` overrides that choice; a telemetry-only install does
not receive the write grant. `pwm1` is read by the agent for reporting and
stays 0644.
**Rejected:** root agent (too wide), sudoers helper (a second Quoting surface
and a shell-out), `CAP_DAC_OVERRIDE` (effectively root for DAC).
**Why:** the grant is three files wide, auditable in one rule, and survives a
driver reload. The agent binary has no elevation path at all; a bug in the
command parser still cannot write outside those attributes.
**Cost:** a host-side udev rule and a system user, both removed by uninstalling
the two files and the account. mode 0664 keeps the attributes readable by the
owner's tools — 0660 silently broke local `hlab` reads during testing.

## 10. Ack + final reply, dedupe ring of 64

**Chosen:** publish `ack:true` on receipt, then the final `ok` reply; cache the
last 64 final replies by id and replay on duplicate.
**Rejected:** single reply only (a caller cannot distinguish "received, working"
from "message lost"), unbounded id history (grows forever).
**Why:** the charter break is a write; the caller must know it landed before it
waits for a result, and a QoS0 duplicate must not re-run a power cap. 64 matches
the 2 s cadence × the 30 s staleness window with margin.
**Cost:** a duplicate after 64 newer commands is treated as new; the audit line
still records it, and a re-sent write is idempotent by nature.

## 11. Two-file audit rotation, ceiling in config

**Chosen:** `audit.jsonl` + `audit.jsonl.1`, rotate when the current file would
exceed `audit_max_bytes`, drop the oldest. Ceiling named as
`audit_max_bytes * audit_keep`.
**Rejected:** single capped file rewritten from the top (loses the newest on
failure), unbounded append (the exact bug the ephemeral rule forbids),
syslog-only audit (no caller/args structure).
**Why:** bounded, crash-tolerant between writes, and the size is predictable on
a boot drive. `bus selftest` drives 400 lines through a 4 KiB cap and asserts
the directory stays under the ceiling.
**Would change it:** a compliance requirement to keep N days, which argues for
an external collector, not a bigger local file.

## 12. fan-mode changes control, never duty

**Chosen:** `fan-mode` writes only `pwm1_enable`; `pwm1` is untouched and the
reply reports the duty the driver is actually holding.
**Rejected:** setting manual mode plus a duty in the same action (pins fans at a
value nobody is watching — the failure the allowlist doc warns about).
**Why:** phase 2 can hand fan control to the firmware or to the existing pwm
value, and is reversible with one command. `fan-duty` arrives later with its own
watchdog and test.

## 13. GPU evidence: runtime-tested paths, no invented soak claim

The GPU paths do not all carry the same evidence, so I state them separately:

- **Runtime-tested in my lab:** the Rust agent's generic hwmon discovery and
  read path, and its `nvidia-smi` fallback when no GPU hwmon node is present.
  The local inspector's `nvidia-smi` query path is also runtime-tested. This
  is evidence that those paths run against real drivers and sysfs nodes; it
  is not a claim that every card, driver version, or sensor layout works.
- **Targeted-tested, not soak-tested:** the amdgpu hwmon write path used by
  `power-cap` and `fan-mode`. Decision 9 records a read problem found during
  testing of the file permissions. That is targeted functional testing of the
  grant and readback path, not a sustained GPU-load soak.
- **Source-only in this release:** `tools/gpu-load.hip`. It is a HIP load
  generator intended to create render-class load for telemetry tests. The
  public release record does not include a `hipcc` build result or a device
  run for it, so I do not describe it as compile-checked, run-tested, or
  soak-tested here.
- **No ROCm runtime path in the agent:** AMD telemetry comes from the kernel
  hwmon sysfs interface. The separate HIP tool does not make the agent depend
  on ROCm, and compile-checking that tool would not prove the agent's sysfs
  telemetry path.

## Phase 4 decisions

- **`storage` is a discovered group, not a configured one.** It appears where
  `/proc/spl/kstat/zfs` lists a pool; `storage = off` removes it on a host that
  has pools and should not publish them. A non-ZFS box needs no config line.
- **Pool health from proc, capacity from `zpool` only if readable.** Widening the
  agent's privileges for a percentage is the wrong trade; the field degrades to
  absent (unknown), never 0.
- **Commands drain across the tick.** A reply must not wait for the telemetry
  cadence; the agent uses its 500 ms idle read timeout as the sleep granularity
  and answers within ~0.5 s regardless of `interval_ms`.
- **`chlab` implements the client only.** The agent has no C++ need; two agents
  would be two things to keep honest. Parity is proven by `tools/parity-bus.sh`
  and a shared topic/JSON contract, not shared code.
- **Three install roles.** broker / agent / reader is the real decision a stranger
  makes; each role does only its own steps, and the broker role fails closed on
  `0.0.0.0` rather than trusting the operator to notice.
