# hlab bus

**I built this so a language model can read my homelab instead of SSHing into it.**

Every box in my lab runs one read-only agent. The agent keeps a single MQTT
connection to a broker on an always-on machine and publishes *retained* state:
CPU, memory, GPU edge/junction/fan/power, service status, ZFS pool health,
presence with a last-will. A consumer subscribes once and the current value of
everything is already waiting. No handshake, no poll loop, no quoting, no
40-second SSH timeout under GPU load.

That shape is what makes it usable by a model. Every topic is one line of JSON
with a `v` version and a `ts` timestamp, so an agent can tell *what* the box is
doing and *how old the answer is* without trusting a poll interval. The
staleness rules a consumer must follow are in `skills/hlab-bus/SKILL.md`. I ship
the skill as part of the product, not as documentation about it.

```
$ rhlab bus status
box-d     online age=4s  groups=cpu,mem,services,storage
box-c      online age=19s groups=cpu,mem
box-b    online age=9s  groups=cpu,gpu,mem
box-a  online age=20s groups=cpu,gpu,mem
```

## Quickstart check

Build first, install second, check last. The installer copies the built Rust
binary, so this order matters.

1. Build both clients from source:

```sh
cargo build --release --manifest-path rust/Cargo.toml
make -C cpp
```

2. Install one broker, one agent per box, and one reader, using the three
   role commands in "Install, per box" below.

3. Prove both clients agree against the live bus:

```sh
BOX=yourboxname CHLAB="$PWD/cpp/chlab" RHLAB="$PWD/rust/target/release/rhlab" EXPECT=box-a bash ./tools/parity-bus.sh
```

Run the check from a host with a reader config. Set `BOX` to the name the
local box publishes under when that differs from its hostname, and replace
`box-a` in `EXPECT` with the box names you expect to see.

## Honest limits, up front

- This is an early public cut. The bus agent and client are the part I trust.
  The local inspector commands ship with empty, generic defaults and need your
  environment config before they say anything useful.
- Prebuilt x86_64 binaries (`rhlab` and `chlab`) are attached to the
  v0.1.0 release on GitHub. Building from source works too; the tested
  target is x86_64.
- The MQTT hop has no TLS and QoS0 only. I run it over a private transport
  (Tailscale or a trusted LAN) and nowhere else. TLS and QoS1 are future work
  with a written reason, not defaults I forgot.
- The one write path, power-cap, can set a GPU power limit. I gate it behind
  config bounds I have to set myself, and I wrote the allowlist rules so a bad
  write cannot brick a card. Read `docs/ALLOWLIST.md` before you enable it.
- The C++ build is a parity client, not a second agent. It exists so I can
  prove both implementations print the same thing.

## Threat model

I designed this bus for a trusted LAN or a Tailscale tailnet, not for a shared
or public network.

- The broker binds to one private address, refuses anonymous clients, and
  uses one shared `hlab` identity in this release. The same password is held
  by every agent and every reader. The shipped Mosquitto config has no
  per-client topic ACLs, so broker authentication alone cannot tell which
  machine or person published a message.
- Anyone who can reach the broker and obtain that one password can read all
  telemetry and publish command requests to any box. On every machine where
  writes are enabled, those requests still face that machine's allowlist and
  bounds, but the password holder is able to ask for every allowed write.
- The same holder can publish retained fake state or telemetry under another
  box's name: a dead box can be made to look freshly `online`, and load,
  temperature, service, or other reported values can be invented. Treat bus
  payloads as trusted only while every password holder and connected machine
  is trusted. This matters for automated and AI readers too: hostile topic
  text is input they may read and be steered by, not proof of what a machine
  reported.
- `HLA_PASS` is that shared deployment password. Pass it to `install.sh`
  with `HLA_PASS=-` or `HLA_PASS_FILE` instead of putting it in a command
  line, and keep the installed password and config files at the permissions
  set by the installer. Treat the password as a deployment secret, not as a
  per-person or per-box identity.
- The agent is the second gate for writes: writes are off by default, and an
  enabled write still has to pass the named-action allowlist, typed argument
  checks, configured bounds, and audit logging. That gate does not turn a
  password holder into a separately authorized user.
- The future fix is a separate broker login for each machine, with publish
  ACLs that let an agent publish only its own state, telemetry, and reply
  topics and subscribe only to its own command topic; readers should get a
  subscribe-only identity, and command senders a separate identity. That
  split is not implemented in this release. Until it exists, deploy the
  shared password only among machines and readers with the same trust level,
  and leave writes off where that condition does not hold.
- MQTT is plaintext and QoS0 on this hop. A party already inside the trusted
  transport can read or alter traffic. QoS0 also gives no delivery guarantee;
  retained state and heartbeats repair telemetry gaps, while command
  acknowledgement and final replies expose command delivery failures.

## What it is

- One static binary (`rhlab`, Rust, no crates) carries the agent and the client.
- `chlab` (C++20) carries the same client for parity; both print identical
  output and are checked by `tools/parity-bus.sh`.
- **Read-only by default.** A fresh install publishes telemetry and accepts no
  writes at all. Write actions exist only when I set `allow_writes = true`
  *and* name the action; the daemon revalidates every argument.
- No public listener, no credentials in the repo, telemetry never written to
  disk (the broker's retained state is the only copy).

## Install, per box

I run three roles. Nothing else to remember:

```sh
# 1. the always-on box - broker bound to its tailnet (or LAN) address only
sudo HLA_PASS=- bash ./install/install.sh broker      # reads the password from stdin

# 2. every telemetry box - binary, system user, hardened unit, reader config
sudo HLA_BROKER=<broker>:1883 HLA_PASS=- bash ./install/install.sh agent

# 3. a box that only reads the bus
HLA_BROKER=<broker>:1883 HLA_PASS_FILE=~/.config/hlab/broker.pass bash ./install/install.sh reader
```

`install.sh` is idempotent. The broker role refuses `0.0.0.0`, verifies the
listener is bound to one private address and not a wildcard, and caps broker
queue/persistence. The agent role creates a `rhlab` system user, writes
`/etc/hlab/agent.conf` from `rhlab bus init` (which auto-discovers generic
starter units such as docker and mosquitto, plus placeholder role names like
media-server and file-sync that you rename to your real units), and installs a
unit with `MemoryMax=64M`, `ProtectSystem=strict`, `ProtectHome=yes`,
`NoNewPrivileges=yes`.

The amdgpu udev write grant is conditional. A fresh agent config has
`allow_writes = false`, so the agent installer skips `99-hlab.rules`. If the
effective `/etc/hlab/agent.conf` enables writes, the installer copies that
rule to `/etc/udev/rules.d/99-hlab.rules`, runs `udevadm control --reload`,
and triggers a hwmon `change` event. `HLA_INSTALL_UDEV_RULES=1` forces the
grant to be installed, and `HLA_INSTALL_UDEV_RULES=0` forces it to be
skipped. If you enable writes by editing the config later, rerun the agent
installer so the grant is installed before you use a write action.

Then, from any box with a reader config:

```sh
rhlab bus status                        # one line per box: state, age, groups
rhlab bus watch 'hlab/+/telemetry/#'    # live messages, one line each
rhlab bus selftest --live --expect box1,box2   # every box online and fresh?
rhlab bus cmd <box> power-cap --watts <watts> --caller me   # only if allowlisted
```

You need a broker reachable over a private transport (Tailscale or a trusted
LAN). Mosquitto is the only external dependency, and only on the broker box.

## Topics

```
hlab/<box>/state                retained  presence; last-will = offline
hlab/<box>/telemetry/cpu        retained  tctl_c, load1, freq_mhz, sensor
hlab/<box>/telemetry/gpu        retained  edge/junction/mem C, fan rpm/pct, W, VRAM, busy
hlab/<box>/telemetry/mem        retained  total_mb, avail_mb, used_pct
hlab/<box>/telemetry/services   retained  [{unit, active}] from the config list
hlab/<box>/telemetry/storage    retained  ZFS pools: [{pool, state, used_pct?}]
hlab/<box>/cmd                  request   {id, action, args, caller, reply_to}
hlab/<box>/reply/<id>           response  {ok, result|error, took_ms}
```

`storage` is published only where the host has ZFS pools (`storage = off` to
disable). Capacity is absent when `zpool` cannot be read unprivileged. Missing
is not zero; I treat those as different facts everywhere in this project. Every
payload carries `{"v":1,"ts":<epoch>,"box":...,"group":...}`; full field tables
are in `docs/TOPICS.md`, wire rules in `docs/PROTOCOL.md`.

## Writes are a separate decision

Telemetry needs no permission. Actions do:

```
allow_writes = true
actions = power-cap,fan-mode     # nothing else exists; args are typed and bounded
power_cap_min_w = <your-card-safe-minimum>
power_cap_max_w = <your-card-safe-maximum>
```

`power-cap` takes integer `watts` inside the configured
`power_cap_min_w..power_cap_max_w` range, intersected with the hardware
`power1_cap_min`/`power1_cap_max` range. I ship no built-in watt range. Both
bounds are required before `power-cap` can be enabled; enabling it without
valid bounds makes agent config parsing fail. `fan-mode` takes `auto|manual`.
Off-list actions refuse with a named error (`not-allowed`, `bad-args`,
`out-of-range`, `stale-request`), every action is written to a size-capped
rotating audit log, and replies are correlated. A write is never
fire-and-forget. The daemon runs as an unprivileged system user with a narrow
sysfs grant; see `docs/ALLOWLIST.md` and `install/99-hlab.rules`.

## Local inspector commands

`rhlab` and `chlab` also carry read-only local commands (`status`, `services`,
`gpu`, `disks`, `docker`, `models`, `web`, `net`, `ports`, `server`, `errors`,
`units`, `top`, `tools`, `media`, `selftest`). I configure the host-specific
checks with environment variables shared by both implementations. Empty or
unset means not configured, except `HLAB_MOUNTS`, which defaults to `/` when
unset and disables mount rows when set empty.

```sh
HLAB_USER_UNITS=unit-a.service,unit-b.service
HLAB_SYSTEM_UNITS=docker.service,ssh.service
HLAB_MOUNTS=/,/boot,/mnt/data
HLAB_MEDIA_MOUNT=/mnt/media
HLAB_MEDIA_LIBRARIES='Movies=/mnt/media/Movies;TV Shows=/mnt/media/TV Shows'
HLAB_JELLYFIN_URL=http://127.0.0.1:8096
HLAB_WEB_SERVICES='app=http://127.0.0.1:8080/health|status-up;items=http://127.0.0.1:8081/items|json-list'
HLAB_MODEL_ENDPOINTS='model-a=http://127.0.0.1:8080/health;model-b=http://127.0.0.1:8081'
HLAB_TOOLS='vision=vision.service:8082;audio=audio.service:8083'
HLAB_TOOL_STATE_DIR=/absolute/path/to/tool-state
```

Formats and rules:

- Unit lists are comma-separated and used exactly as written; no `.service`
  suffix is added. Duplicate or invalid unit names are config errors.
- `HLAB_MEDIA_LIBRARIES` is semicolon-separated `Name=/absolute/path`; names
  may contain spaces.
- URLs must be loopback HTTP with an explicit port:
  `http://127.0.0.1:PORT[/path]` or `http://localhost:PORT[/path]`. TLS,
  credentials, query strings, fragments, spaces, and non-loopback hosts are
  rejected. `HLAB_JELLYFIN_URL` defaults its path to `/System/Info/Public`;
  model endpoints default their path to `/health`.
- `HLAB_WEB_SERVICES` entries are `name=url` or `name=url|kind`, where kind is
  `root-page` (default), `status-up`, `json-list`, or `public-info`.
- `HLAB_TOOLS` entries are `name=unit.service:port`. Tool stamp files are
  `<state-dir>/<name>.stamp`; the default state dir is
  `$XDG_STATE_HOME/hlab/tools`, else `~/.local/state/hlab/tools`.
- Invalid configuration is an error naming the variable. I do not silently
  drop bad config.
- Unconfigured optional commands return valid human and JSON output.
  `all_active`/`all_up` are `false` when nothing is configured, so an empty
  setup never reads as healthy.
- Missing optional host tools or services return `available: false` and
  `skip_reason` in JSON. `selftest` reports those checks as `SKIP`, not
  `FAIL`, and exits 0 when `failed` is 0. Selftest JSON includes `passed`,
  `skipped`, `failed`, `ok`, and per-check `status`/`reason`.

See `examples/local.env.example` for a copyable starting point. The values
there are examples only. I assume no host, unit, mount, library, endpoint, or
tool by default.

## Design rules I hold it to

- **Retained state, not a firehose** — publish on change plus a heartbeat, so a
  quiet box is still provably alive.
- **Timestamps on everything** — consumers compare `ts` with their own clock and
  refuse stale data. A dead agent is distinguishable from a silent-good one by
  `state: offline` plus an advancing `age`.
- **Commands answered promptly** — the agent drains its socket across the whole
  tick, so a reply lands in about 0.5 s regardless of `interval_ms` (I measured
  514-546 ms on four boxes; the previous build queued commands to the next tick,
  giving 0-10 s latency and client timeouts).
- **Ephemeral by design** — no telemetry on disk, journald only for
  start/stop/errors, size-capped audit log, fixed-size state file, bounded
  in-memory queues that drop oldest and count the drops.
- **Generic** — hwmon sensors by name, GPU via hwmon sysfs or nvidia-smi,
  pools via /proc/spl/kstat/zfs, services and mounts from config. A box is a
  config file; no hostname, card index or sensor number appears in the code.
- **One static binary** — the MQTT client is a few hundred lines of `std::net`
  MQTT 3.1.1: CONNECT, PUBLISH QoS0 (+retain), SUBSCRIBE QoS0, PINGREQ. No TLS
  dependency, no async runtime.

## Degradation

Broker unreachable: the agent keeps its last values in
`$XDG_STATE_HOME/rhlab/<box>.json`, keeps sampling locally, and reconnects with
capped backoff. Local reads through the CLI keep working. I can see a dead
agent two ways: retained `state offline` from the last-will, and an advancing
`age` in `rhlab bus status`.

## Parity

`rhlab` (Rust) is authoritative. `chlab` (C++20) implements the same client for
`bus status|watch|cmd` and the local inspector commands, and prints identical
output. `tools/parity-bus.sh` runs on each box and asserts: all expected boxes
online and fresh, chlab/rhlab output equal, `watch` delivering, and an off-list
action refused by both.

## Files

```
rust/                 rhlab - agent + client (single static binary)
cpp/                  chlab - C++20 parity implementation of the CLI
skills/hlab-bus/      Hermes skill: topic map, allowlist, staleness rules
install/              install.sh (broker|agent|reader), mosquitto conf, unit, udev rule
tools/                parity-bus.sh, bench.sh, rss-soak.sh, gpu-load.hip
docs/                 PROTOCOL, TOPICS, ALLOWLIST, DECISIONS
```

I ship Rust and C++ only.

## Release status

Early public cut. I support the bus agent and client as the core. The
local-state commands use the environment configuration above and ship with
empty/generic defaults. Power-cap bounds come from agent config; I ship no
built-in watt range. Prebuilt x86_64 binaries are attached to the v0.1.0
release, and the tested target is x86_64.

## Vibecoded disclosure

I am an ideas person, not a coder. I designed this system, I decided the scope,
and I ran the checks. Most of the code I vibe-coded with an LLM agent (Hermes,
driving DeepSeek, with a local Qwen model reviewing) against a written brief. I
approved each write path myself, and I ran the parity and soak checks that gate
a phase. Read the code before you trust it with a fan curve. I kept the design
deliberately boring (one process, one socket, no shell, typed actions, audited
writes) so a reviewer can check the whole security story in an afternoon.

## License

MIT. See `LICENSE`.
