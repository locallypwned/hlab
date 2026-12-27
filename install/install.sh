#!/usr/bin/env bash
# install.sh — one command per box for the hlab bus.
#
#   sudo HLA_BROKER=<host>:1883 ./install.sh broker   # the always-on box
#   sudo HLA_BROKER=<host>:1883 ./install.sh agent    # any telemetry box
#        HLA_BROKER=<host>:1883 ./install.sh reader   # a box that only reads
#
# What it does, by role:
#   broker  mosquitto, bound to ONE private address (tailscale ip, else the LAN
#           address on the default route, else loopback). Never 0.0.0.0.
#           One shared identity, a password file, persistence capped.
#   agent   the rhlab binary, a system user `rhlab`, /etc/hlab/agent.conf from
#           `rhlab bus init` (which auto-discovers installed homelab units), the
#           hardened systemd unit, and a reader config for the invoking user.
#           Read-only: allow_writes = false. The udev write grant is installed
#           only when the effective agent config enables writes, unless
#           HLA_INSTALL_UDEV_RULES overrides that choice.
#   reader  nothing but the binary and ~/.config/hlab/reader.conf (0600), so
#           `rhlab bus status|watch|cmd` works on that box.
#
# Credentials: HLA_PASS (or `HLA_PASS_FILE`, or the password on stdin via
# HLA_PASS=- ) are never passed on a command line. Re-running is safe: config
# files are only written when absent, the unit is reloaded and restarted.
#
# Env:
#   HLA_BROKER    host:port of the broker (required for agent|reader)
#   HLA_BIND      listener address for role=broker (default: auto-detect)
#   HLA_BOX       box name for the agent (default: hostname, lowercased)
#   HLA_INTERVAL  telemetry interval in ms (default 10000; 2000 for a GPU box)
#   HLA_SERVICES  comma list of systemd units to publish in `services`
#   HLA_USER      broker username (default hlab)
#   HLA_PASS      broker password, "-" to read one line from stdin
#   HLA_PASS_FILE file holding the password (first line)
#   HLA_INSTALL_UDEV_RULES
#                 agent only: 1 installs the amdgpu write grant, 0 never does;
#                 unset installs it only if the effective agent config has
#                 allow_writes = true
#   BIN           rhlab binary to install (default: ../rust/target/release/rhlab)
set -euo pipefail

ROLE=${1:-}
HERE=$(cd "$(dirname "$0")" && pwd)
BIN=${BIN:-$HERE/../rust/target/release/rhlab}
HLA_USER=${HLA_USER:-hlab}
HLA_SERVICES=${HLA_SERVICES:-}
HLA_INTERVAL=${HLA_INTERVAL:-10000}
HLA_INSTALL_UDEV_RULES=${HLA_INSTALL_UDEV_RULES:-}
HLA_BOX=${HLA_BOX:-$(hostname | tr 'A-Z' 'a-z' | tr -c 'a-z0-9\n' '-')}
HLA_BOX=${HLA_BOX%-}
PASS_FILE=/root/hlab-bus.pass

die() { echo "install.sh: $*" >&2; exit 1; }
need() { command -v "$1" >/dev/null || die "missing dependency: $1"; }

# --- password, never through argv -------------------------------------------
read_pass() {
  if [ -n "${HLA_PASS:-}" ] && [ "$HLA_PASS" != "-" ]; then
    printf '%s' "$HLA_PASS"
  elif [ "${HLA_PASS:-}" = "-" ]; then
    IFS= read -r p; printf '%s' "$p"
  elif [ -n "${HLA_PASS_FILE:-}" ]; then
    head -n1 "$HLA_PASS_FILE"
  elif [ -s "$PASS_FILE" ]; then
    head -n1 "$PASS_FILE"
  else
    die "no broker password: set HLA_PASS, HLA_PASS_FILE, or pipe it with HLA_PASS=-"
  fi
}

# --- broker ------------------------------------------------------------------
private_addr() {
  if command -v tailscale >/dev/null && tailscale ip -4 >/dev/null 2>&1; then
    tailscale ip -4 | head -1
    return
  fi
  # LAN address of the default route (no external traffic is generated)
  ip -4 route get 1.1.1.1 2>/dev/null | sed -n 's/.* src \([0-9.]*\).*/\1/p' | head -1
}

install_broker() {
  [ "$(id -u)" = 0 ] || die "broker role needs root"
  need systemctl
  local bind=${HLA_BIND:-$(private_addr)}
  [ -n "$bind" ] && [ "$bind" != 127.0.0.1 ] || [ -n "${HLA_BIND:-}" ] || true
  [ -n "$bind" ] || die "could not find a private address; set HLA_BIND"
  [ "$bind" != "0.0.0.0" ] || die "refusing to bind 0.0.0.0 — the bus is private-only"

  if ! command -v mosquitto >/dev/null; then
    if command -v apt-get >/dev/null; then DEBIAN_FRONTEND=noninteractive apt-get install -y -qq mosquitto mosquitto-clients
    elif command -v dnf >/dev/null; then dnf install -y mosquitto
    elif command -v pacman >/dev/null; then pacman -Sy --noconfirm mosquitto
    else die "install mosquitto manually"; fi
  fi

  if [ ! -s /etc/mosquitto/hlab.passwd ]; then
    install -d -m 0755 /etc/mosquitto/conf.d
    local pw; pw=$(read_pass)
    [ -n "$pw" ] || die "empty password"
    umask 077
    # No -b: batch mode puts the password in argv, where any `ps` reader can
    # see it. Without -b, mosquitto_passwd prompts on stdin (enter + confirm),
    # so the password crosses on a pipe instead. Verified on mosquitto 2.0.22:
    # prompts only on stdout, password in no output stream, hash in the file.
    printf '%s\n%s\n' "$pw" "$pw" | mosquitto_passwd -c /etc/mosquitto/hlab.passwd "$HLA_USER" >/dev/null
    printf '%s\n' "$pw" > "$PASS_FILE"
    chmod 0600 "$PASS_FILE"
    echo "wrote $PASS_FILE (0600) — copy this password to every agent"
  fi
  chown mosquitto:mosquitto /etc/mosquitto/hlab.passwd
  chmod 0640 /etc/mosquitto/hlab.passwd

  sed "s/@BIND@/$bind/" "$HERE/mosquitto-hlab.conf" > /etc/mosquitto/conf.d/hlab.conf
  # A distro default listener on 1883 would collide and defeat the bind.
  [ -f /etc/mosquitto/conf.d/default.conf ] && mv /etc/mosquitto/conf.d/default.conf /etc/mosquitto/conf.d/default.conf.disabled || true
  systemctl enable --now mosquitto >/dev/null
  systemctl restart mosquitto
  sleep 1
  ss -lntp 2>/dev/null | grep -q "1883" || die "no listener on 1883"
  if ss -lnt 2>/dev/null | grep -qE "0\.0\.0\.0:1883|\[::\]:1883"; then
    die "mosquitto is listening on all interfaces — fix /etc/mosquitto/conf.d/*.conf"
  fi
  echo "broker up on $bind:1883 (user $HLA_USER)"
}

# --- binary ------------------------------------------------------------------
install_bin() {
  [ -x "$BIN" ] || die "no rhlab binary at $BIN (build rust/ with: cargo build --release)"
  if [ "$(id -u)" = 0 ]; then install -Dm0755 "$BIN" /usr/local/bin/rhlab
  else
    install -d -m 0755 "$HOME/.local/bin"; install -m 0755 "$BIN" "$HOME/.local/bin/rhlab"
    case ":$PATH:" in *":$HOME/.local/bin:"*) ;; *) echo "note: add ~/.local/bin to PATH" ;; esac
  fi
}

write_reader() {
  local cfg=$1 pw=$2
  install -d -m 0700 "$(dirname "$cfg")"
  umask 077
  printf '%s\n' "$pw" > "$(dirname "$cfg")/broker.pass"
  chmod 0600 "$(dirname "$cfg")/broker.pass"
  if [ ! -f "$cfg" ]; then
    printf 'broker = %s\nbox = reader\nuser = %s\npassword_file = %s/broker.pass\n' \
      "$HLA_BROKER" "$HLA_USER" "$(dirname "$cfg")" > "$cfg"
    chmod 0600 "$cfg"
  else
    echo "kept existing $cfg"
  fi
}

# The sysfs write grant follows the effective config, not the mere presence
# of the rule in this package. A later duplicate allow_writes key wins, which
# matches the agent config parser.
config_writes_enabled() {
  awk '
    /^[[:space:]]*allow_writes[[:space:]]*=/ {
      v = $0
      sub(/^[^=]*=[[:space:]]*/, "", v)
      sub(/[[:space:]]*#.*$/, "", v)
      gsub(/[[:space:]]/, "", v)
      enabled = (tolower(v) == "true")
    }
    END { exit(enabled ? 0 : 1) }
  ' "$1"
}

install_udev_rules() {
  need udevadm
  install -Dm0644 "$HERE/99-hlab.rules" /etc/udev/rules.d/99-hlab.rules
  udevadm control --reload || die "udevadm control --reload failed"
  if ! udevadm trigger --subsystem-match=hwmon --action=change; then
    echo "note: udev trigger failed; the rule is installed and should apply after a reboot or device re-add" >&2
  fi
  echo "installed /etc/udev/rules.d/99-hlab.rules (amdgpu write grant)"
}

maybe_install_udev_rules() {
  case "$HLA_INSTALL_UDEV_RULES" in
    "")
      if config_writes_enabled /etc/hlab/agent.conf; then
        install_udev_rules
      else
        echo "skipped udev write grant: allow_writes is false (set HLA_INSTALL_UDEV_RULES=1 to install it anyway)"
      fi
      ;;
    1|true|yes)
      install_udev_rules
      ;;
    0|false|no)
      echo "skipped udev write grant: HLA_INSTALL_UDEV_RULES=$HLA_INSTALL_UDEV_RULES"
      ;;
    *)
      die "HLA_INSTALL_UDEV_RULES must be 1, 0, or unset"
      ;;
  esac
}

install_agent() {
  [ -n "${HLA_BROKER:-}" ] || die "set HLA_BROKER=<host>:1883"
  [ "$(id -u)" = 0 ] || die "agent role needs root (it creates a system user)"
  need systemctl
  local pw; pw=$(read_pass)
  [ -n "$pw" ] || die "empty password"

  install_bin
  id -u rhlab >/dev/null 2>&1 || useradd --system --home /var/lib/rhlab --shell /usr/sbin/nologin rhlab
  install -d -m 0750 -o root -g rhlab /etc/hlab
  umask 077
  printf 'HLA_BUS_USER=%s\nHLA_BUS_PASS=%s\n' "$HLA_USER" "$pw" > /etc/hlab/agent.env
  chown root:rhlab /etc/hlab/agent.env; chmod 0640 /etc/hlab/agent.env

  if [ ! -f /etc/hlab/agent.conf ]; then
    /usr/local/bin/rhlab bus init /etc/hlab/agent.conf >/dev/null
    sed -i "s|^broker =.*|broker = $HLA_BROKER|; s|^box =.*|box = $HLA_BOX|; s|^interval_ms =.*|interval_ms = $HLA_INTERVAL|" /etc/hlab/agent.conf
    if [ -n "$HLA_SERVICES" ]; then sed -i "s|^services =.*|services = $HLA_SERVICES|" /etc/hlab/agent.conf; fi
  fi
  chown root:rhlab /etc/hlab/agent.conf; chmod 0640 /etc/hlab/agent.conf
  maybe_install_udev_rules

  if [ ! -f /etc/systemd/system/hlab-agent.service ]; then
    cat > /etc/systemd/system/hlab-agent.service <<'UNIT'
[Unit]
Description=rhlab bus agent (read-only retained telemetry)
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
User=rhlab
Group=rhlab
EnvironmentFile=/etc/hlab/agent.env
ExecStart=/usr/local/bin/rhlab bus agent --config /etc/hlab/agent.conf
Restart=always
RestartSec=5
NoNewPrivileges=yes
ProtectSystem=strict
ProtectHome=yes
PrivateTmp=yes
StateDirectory=rhlab
MemoryMax=64M
TasksMax=16
RestrictAddressFamilies=AF_INET AF_INET6 AF_UNIX

[Install]
WantedBy=multi-user.target
UNIT
  fi
  systemctl daemon-reload
  systemctl enable --now hlab-agent >/dev/null 2>&1 || true
  systemctl restart hlab-agent
  sleep 1
  systemctl is-active hlab-agent

  # the invoking user gets a reader config too, so status/watch/cmd work here
  local sudo_user=${SUDO_USER:-}
  if [ -n "$sudo_user" ]; then
    local home; home=$(getent passwd "$sudo_user" | cut -d: -f6)
    write_reader "$home/.config/hlab/reader.conf" "$pw"
    chown -R "$sudo_user" "$home/.config/hlab" 2>/dev/null || true
  fi
  echo "agent installed as box '$HLA_BOX' -> $HLA_BROKER"
}

install_reader() {
  [ -n "${HLA_BROKER:-}" ] || die "set HLA_BROKER=<host>:1883"
  local pw; pw=$(read_pass)
  [ -n "$pw" ] || die "empty password"
  install_bin
  write_reader "$HOME/.config/hlab/reader.conf" "$pw"
  echo "reader ready: rhlab bus status"
}

case "$ROLE" in
  broker) install_broker ;;
  agent) install_agent ;;
  reader) install_reader ;;
  *) echo "usage: [sudo] HLA_BROKER=<host>:1883 $0 broker|agent|reader" >&2; exit 2 ;;
esac