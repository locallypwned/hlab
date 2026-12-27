# hlab bus — topic map and field table

All topics are under `hlab/`. `<box>` is the config's `box` value (default: the
hostname, lowercased, non-alphanumerics replaced with `-`).

```
hlab/<box>/state                        retained, presence
hlab/<box>/telemetry/cpu                retained
hlab/<box>/telemetry/gpu                retained
hlab/<box>/telemetry/mem                retained
hlab/<box>/telemetry/services           retained
hlab/<box>/cmd                          command request (not retained)
hlab/<box>/reply/<id>                   ack + final reply (not retained)
```

## Field table

Envelope (all telemetry): `v`, `ts`, `box`, `group`, `interval_ms`, `boot`.

### telemetry/cpu

| field | unit | source |
|---|---|---|
| `tctl_c` | °C | hwmon `k10temp`/`zenpower`/`coretemp` (label match `tctl`/`package`/`tdie`), else `/sys/class/thermal` type `x86_pkg*`/`*cpu*` |
| `sensor` | string | which hwmon `name` was used |
| `load1` | load avg | `/proc/loadavg` |
| `freq_mhz` | MHz | first `cpu MHz` in `/proc/cpuinfo` |

### telemetry/gpu

| field | unit | source |
|---|---|---|
| `vendor` | string | hwmon `name` (`amd`, `nvidia`, `intel`) |
| `edge_c` | °C | hwmon label `edge`, or `gpu core`, else first temp |
| `junction_c` | °C | hwmon label `junction`/`hotspot` |
| `mem_temp_c` | °C | hwmon label `mem`/`vram` |
| `fan_rpm` | rpm | `fan1_input` |
| `fan_pct` | % | `pwm1` / 255 |
| `power_w` | W | `power1_average` else `power1_input` (µW) |
| `vram_used_mb`, `vram_total_mb` | MiB | `/sys/class/drm/card*/device/mem_info_vram_*` |
| `busy_pct` | % | `gpu_busy_percent` |

No hwmon GPU node (NVIDIA proprietary): one `nvidia-smi --query-gpu` call fills
`edge_c`, `fan_pct`, `power_w`, `vram_*`, `busy_pct`.

Missing fields are absent, never 0.

### telemetry/mem

`total_mb`, `avail_mb`, `used_pct` from `/proc/meminfo`.

### telemetry/services

`units: [{unit, active}]` — exactly the units listed in the agent config,
polled every `services_interval` ticks (systemctl is slow relative to 2 s).

### state

`state` (`online` | `offline`), `agent`, `agent_version`, `boot`, `interval_ms`.
`online` is republished every heartbeat (6 ticks), so its `ts` is a liveness
clock; `offline` is the last-will and carries no `ts`.
`offline` is the last-will: no `ts`, date it by receipt.

## Cadence

| box role | `interval_ms` | why |
|---|---|---|
| thermal-sensitive / GPU box | 2000 | junction moves ~2 °C/s under load; 2 s catches the ramp within one sample |
| everything else | 10000 | load/RAM/services move slowly |

Heartbeat (`heartbeat = 6`): a group's body is republished unchanged every 6
ticks, so `ts` advances at 12 s (2 s config) even when nothing moves.

## Command topics (phase 2)

`hlab/<box>/cmd` — request, not retained:
`{v, ts, id, action, args, caller, reply_to}`.
`hlab/<box>/reply/<id>` — two messages per accepted request:
an `ack` (`{v, ts, id, action, ack:true}`) on receipt, then the final
`{v, ts, id, ok, took_ms, result|error, detail}`.
The agent computes the reply topic from `id`; a mismatched `reply_to` is not
followed. Replies are not retained: a caller must be subscribed before it
publishes. `rhlab bus cmd` does exactly that and prints the final reply.


## `storage` group (phase 4)

Published on boxes that have ZFS pools, at `services_interval` cadence
(`storage = off` in the config removes it). Payload:

```json
{"v":1,"ts":1700000000,"box":"<box>","group":"storage","interval_ms":10000,
 "boot":1700000000,"pools":[{"pool":"data","state":"ONLINE","used_pct":30}]}
```

- `state` comes from `/proc/spl/kstat/zfs/<pool>/state` (world-readable, one
  read per pool, no privileges, no exec).
- `used_pct` comes from `zpool list -H -p -o name,capacity`. Where that is not
  readable by the agent user the field is **absent** — unknown capacity, not 0 %.
- `pools` is sorted by name so two boxes' payloads diff cleanly.
