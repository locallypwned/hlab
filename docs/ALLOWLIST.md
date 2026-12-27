# Allowlist — phase 2

Two write actions exist on a GPU box: `power-cap` and `fan-mode`. Everything
else refuses with a named error. The boundary is reviewed here and enforced in
`rust/src/bus.rs` (validators + `require_action`), not in any client.

## Rules

- An action is a **named string with typed args**, never a free-form command or
  a shell string. There is no `exec`, no `run`, no template that becomes argv.
- Bounds are validated **in the daemon** before sysfs is touched, so a bad
  request from any client — including a confused LLM — cannot brick a card.
  `watts` must be a JSON integer; a float or string is `bad-args`, not coerced.
- The configured `power_cap_min_w..power_cap_max_w` range is intersected with
  the hardware range read from `power1_cap_min`/`power1_cap_max`. There is no
  built-in watt range. A value inside the configured range but below the
  card's minimum is `out-of-range`, not an opaque driver `EINVAL`.
- Writes are off unless the config says `allow_writes = true` **and** names the
  action in `actions`. Either alone refuses.
- Every attempt, allowed or refused, appends one line to
  `$state_dir/audit.jsonl`: `{ts, box, id, caller, action, args, ok, error,
  detail, took_ms, duplicate}`.
- Refusals are named errors: `not-allowed`, `bad-args`, `out-of-range`,
  `stale-request`, `unsupported`, `io-error`. No generic failure.
- After a write the agent reads the attribute back and reports both values. A
  readback mismatch is `io-error`, never `ok`.

## Implemented actions

| action | args | bounds | applies to |
|---|---|---|---|
| `power-cap` | `watts` int | configured min/max ∩ hardware min/max | GPU box (amdgpu hwmon) |
| `fan-mode` | `mode` enum | `auto` \| `manual` | GPU box (amdgpu hwmon) |

`fan-mode` writes only `pwm1_enable` (amdgpu: 1 manual, 2 automatic). It does
**not** touch `pwm1`, so switching to manual leaves the duty cycle where the
firmware left it — phase 2 cannot pin fans at an unwatched value. `fan-duty`,
`render-arm`, `service-restart` and `endpoint-health` remain designed, not
implemented; each lands with its own test.

## Config

```ini
allow_writes = true
actions = power-cap, fan-mode
power_cap_min_w = <your-card-safe-minimum>
power_cap_max_w = <your-card-safe-maximum>
audit_max_bytes = 262144
audit_keep = 2
request_max_age_s = 30
state_dir = /var/lib/rhlab
```

Both power-cap bounds must be set together, the minimum must be at least 1,
and the maximum must be at least the minimum. Enabling `power-cap` without
valid bounds makes agent config parsing fail. The validator also refuses with
`not-allowed` if bounds are absent.

Audit ceiling is `audit_max_bytes * audit_keep` (512 KiB with the defaults).
Rotation drops the oldest file; the log cannot grow without a bound.

## Privilege

The agent runs as a dedicated system user `rhlab`, never the owner's login and
never root. A udev rule grants group `rhlab` write on exactly two amdgpu
attributes — `power1_cap`, `pwm1_enable` — mode 0664 so reads stay public.
`pwm1` is read-only to the agent and stays at the stock 0644. No sudo, no
setuid helper, no broader capability.

The agent installer installs that rule conditionally: it copies
`install/99-hlab.rules` to `/etc/udev/rules.d/99-hlab.rules` only when the
effective agent config enables writes, or when
`HLA_INSTALL_UDEV_RULES=1` forces it. With writes disabled and no override,
it skips the grant. If writes are enabled by editing the config later, rerun
the agent installer; it reloads udev and triggers a hwmon `change` event.

The rule and this allowlist use kernel names only: the `amdgpu` driver name
and the `power1_cap`, `pwm1_enable`, and `pwm1` attribute names. They contain
no hostname, PCI address, card number, hwmon index, card model, or configured
filesystem path. A host without an amdgpu hwmon device gets no write grant;
NVIDIA telemetry does not receive a write grant from this rule.

## What is deliberately absent

- `gpu-set` (arbitrary attribute/value), `pwm-raw`, any register access.
- Anything that takes a path, a command line, or a unit name that is not in
  `units`.
- Any write action that is not idempotent or not reversible by a single
  following action (`fan-mode auto`, `power-cap <previous>`).

## Implemented actions, final for this release

`power-cap` and `fan-mode` only. `fan-duty`, `render-arm`, `service-restart` and
`endpoint-health` are in the design brief and **not implemented**: each refuses
with `not-allowed` and `detail: unknown action '<name>'`. Do not advertise them,
and do not add an SSH path around them.
