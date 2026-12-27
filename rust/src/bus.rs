//! rhlab bus — MQTT 3.1.1 telemetry channel, dependency-free.
//!
//! Phase 1 is read-only: the agent publishes retained presence + telemetry and
//! subscribes to nothing. There is no command path here at all, so a fresh
//! install has no write surface to defend.
//!
//! Everything host-specific is discovered at run time: hwmon sensors by their
//! `name` file (amdgpu/nouveau/i915/xe/nvidia/radeon, k10temp/coretemp), VRAM
//! via whichever `card*/device` node exposes it, services from the config.
//! `hlab bus init` writes a config with sane defaults; nothing in this module
//! knows any box name.
//!
//! Message shape (v1, additive only):
//!   telemetry -> `hlab/<box>/telemetry/<group>` retained JSON
//!                {"v":1,"ts":<epoch>,"box":"<box>","interval_ms":N,<metrics>}
//!   presence  -> `hlab/<box>/state` retained JSON
//!                online:  {"v":1,"ts":..,"state":"online","boot":<epoch>,
//!                          "agent":"rhlab","agent_version":"x.y"}
//!                offline: last-will, fixed at connect, so it carries no ts;
//!                          consumers date it by receipt/mid.
//!
//! Degradation: on a broker drop the agent keeps the last published values in
//! a local state file (`$XDG_STATE_HOME/rhlab/<box>.json`, default
//! ~/.local/state/rhlab/<box>.json) and reconnects with capped backoff. Local
//! policy (fan/power) never reverts on broker loss.

use std::fs;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::json::{compact, dumps, J};

const AGENT_VERSION: &str = env!("CARGO_PKG_VERSION");

// ------------------------------------------------------------------ config

/// One flat `key = value` config. Deliberately not TOML: no dependencies.
struct Config {
    broker: String,
    boxname: String,
    interval_ms: u64,
    heartbeat: u64,
    services_interval: u64,
    // "auto" publishes a `storage` group when ZFS pools exist; "off" disables.
    storage: String,
    user: String,
    password_file: String,
    services: Vec<String>,
    // phase 2: write path is off unless both of these say yes.
    allow_writes: bool,
    actions: Vec<String>,
    power_cap_min_w: Option<i64>,
    power_cap_max_w: Option<i64>,
    audit_max_bytes: u64,
    audit_keep: u32,
    request_max_age_s: u64,
    state_dir: String,
    path: PathBuf,
}

fn default_config_path() -> PathBuf {
    match std::env::var("HLA_CONFIG") {
        Ok(p) if !p.is_empty() => PathBuf::from(p),
        _ => PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| ".".into()))
            .join(".config/hlab/agent.conf"),
    }
}

/// Client subcommands (status/watch/cmd/pub) fall back to the reader config
/// that deploy-phase2/3 writes, so `rhlab bus status` needs no flag on a box
/// that only reads the bus.
fn client_config_path() -> PathBuf {
    if std::env::var("HLA_CONFIG").map(|v| !v.is_empty()).unwrap_or(false) {
        return default_config_path();
    }
    let reader = PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| ".".into()))
        .join(".config/hlab/reader.conf");
    if reader.exists() {
        return reader;
    }
    default_config_path()
}

fn default_config_text() -> String {
    "# rhlab agent config (v1) — generic; host facts are discovered at run time.\n\
     #\n\
     # broker host:port reachable from this box (tailnet or LAN only).\n\
     broker = 127.0.0.1:1883\n\
     # box = short name for MQTT topics; defaults to the hostname.\n\
     box =\n\
     # telemetry cadence; 2000 ms where junction/fan detail matters.\n\
     interval_ms = 10000\n\
     # publish every group at least this often even when unchanged.\n\
     heartbeat = 6\n\
     # services list is polled this many telemetry ticks (systemctl is slow).\n\
     services_interval = 5\n\
     # storage = auto publishes a `storage` group (ZFS pool health/capacity)\n\
     # when /proc/spl/kstat/zfs lists pools; off disables the group entirely.\n\
     storage = auto\n\
     # broker credentials: env HLA_BUS_USER / HLA_BUS_PASS win; else\n\
     # password_file (mode 0600, first line is the password).\n\
     user =\n\
     password_file =\n\
     # systemd units reported in the `services` group (empty = none).\n\
     services =\n\
     #\n\
     # phase 2 — writes are OFF unless allow_writes = true AND the action is\n\
     # named in `actions`. There is no shell: each action takes typed args.\n\
     allow_writes = false\n\
     # comma list, from: power-cap, fan-mode\n\
     actions =\n\
     # Required before power-cap can run. Set both from the card and the\n\
     # owner's safety limit; there is no compiled-in watt range.\n\
     power_cap_min_w =\n\
     power_cap_max_w =\n\
     # audit log ceiling: audit_max_bytes * audit_keep, oldest file dropped.\n\
     audit_max_bytes = 262144\n\
     audit_keep = 2\n\
     # refuse commands whose `ts` is older than this (seconds).\n\
     request_max_age_s = 30\n\
     # state + audit directory (default: $XDG_STATE_HOME/rhlab).\n\
     state_dir =\n"
        .to_string()
}

fn parse_config(path: &Path) -> Result<Config, String> {
    let text = fs::read_to_string(path)
        .map_err(|e| format!("config {}: {}", path.display(), e))?;
    parse_config_text(path, &text)
}

fn parse_config_text(path: &Path, text: &str) -> Result<Config, String> {
    let mut c = Config {
        broker: String::new(),
        boxname: String::new(),
        interval_ms: 10_000,
        heartbeat: 6,
        services_interval: 5,
        storage: "auto".into(),
        user: String::new(),
        password_file: String::new(),
        services: Vec::new(),
        allow_writes: false,
        actions: Vec::new(),
        power_cap_min_w: None,
        power_cap_max_w: None,
        audit_max_bytes: 262_144,
        audit_keep: 2,
        request_max_age_s: 30,
        state_dir: String::new(),
        path: path.to_path_buf(),
    };
    for (n, raw) in text.lines().enumerate() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let (k, v) = match line.split_once('=') {
            Some(kv) => kv,
            None => return Err(format!("config line {}: expected key = value", n + 1)),
        };
        let v = v.trim().to_string();
        match k.trim() {
            "broker" => c.broker = v,
            "box" => c.boxname = v,
            "interval_ms" => c.interval_ms = v.parse().map_err(|_| "interval_ms: bad int".to_string())?,
            "heartbeat" => c.heartbeat = v.parse().map_err(|_| "heartbeat: bad int".to_string())?,
            "services_interval" => {
                c.services_interval = v.parse().map_err(|_| "services_interval: bad int".to_string())?
            }
            "storage" => {
                let lv = v.to_ascii_lowercase();
                if !["auto", "off"].contains(&lv.as_str()) {
                    return Err(format!("config line {}: storage must be auto|off", n + 1));
                }
                c.storage = lv;
            }
            "user" => c.user = v,
            "password_file" => c.password_file = v,
            "services" => {
                c.services = v.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect()
            }
            "allow_writes" => {
                c.allow_writes = match v.to_ascii_lowercase().as_str() {
                    "true" | "yes" | "1" => true,
                    "" | "false" | "no" | "0" => false,
                    _ => return Err(format!("config line {}: allow_writes must be true|false", n + 1)),
                }
            }
            "actions" => {
                c.actions = v.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect()
            }
            "power_cap_min_w" => {
                c.power_cap_min_w = if v.is_empty() {
                    None
                } else {
                    Some(v.parse().map_err(|_| "power_cap_min_w: bad int".to_string())?)
                }
            }
            "power_cap_max_w" => {
                c.power_cap_max_w = if v.is_empty() {
                    None
                } else {
                    Some(v.parse().map_err(|_| "power_cap_max_w: bad int".to_string())?)
                }
            }
            "audit_max_bytes" => {
                c.audit_max_bytes = v.parse().map_err(|_| "audit_max_bytes: bad int".to_string())?;
                if c.audit_max_bytes < 4096 {
                    return Err("config: audit_max_bytes must be >= 4096".into());
                }
            }
            "audit_keep" => {
                c.audit_keep = v.parse().map_err(|_| "audit_keep: bad int".to_string())?;
                if !(1..=8).contains(&c.audit_keep) {
                    return Err("config: audit_keep must be 1..8".into());
                }
            }
            "request_max_age_s" => {
                c.request_max_age_s = v.parse().map_err(|_| "request_max_age_s: bad int".to_string())?;
                if c.request_max_age_s < 5 {
                    return Err("config: request_max_age_s must be >= 5".into());
                }
            }
            "state_dir" => c.state_dir = v,
            other => return Err(format!("config line {}: unknown key '{}'", n + 1, other)),
        }
    }
    if c.broker.is_empty() {
        return Err("config: broker is required".into());
    }
    if c.interval_ms < 250 {
        return Err("config: interval_ms must be >= 250".into());
    }
    match (c.power_cap_min_w, c.power_cap_max_w) {
        (None, None) => {}
        (Some(min), Some(max)) => {
            if min < 1 {
                return Err("config: power_cap_min_w must be >= 1".into());
            }
            if max < min {
                return Err("config: power_cap_max_w must be >= power_cap_min_w".into());
            }
        }
        _ => {
            return Err(
                "config: power_cap_min_w and power_cap_max_w must be set together".into(),
            );
        }
    }
    if c.allow_writes
        && c.actions.iter().any(|a| a == "power-cap")
        && c.power_cap_min_w.is_none()
    {
        return Err(
            "config: power-cap requires power_cap_min_w and power_cap_max_w".into(),
        );
    }
    if c.boxname.is_empty() {
        c.boxname = hostname();
    }
    c.boxname = sanitize(&c.boxname);
    if c.user.is_empty() {
        c.user = std::env::var("HLA_BUS_USER").unwrap_or_default();
    }
    Ok(c)
}

fn sanitize(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' { c.to_ascii_lowercase() } else { '-' })
        .collect::<String>()
        .trim_matches('-')
        .to_string()
}

fn hostname() -> String {
    fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| "box".into())
}

fn password(c: &Config) -> String {
    if let Ok(p) = std::env::var("HLA_BUS_PASS") {
        if !p.is_empty() {
            return p;
        }
    }
    if !c.password_file.is_empty() {
        if let Ok(t) = fs::read_to_string(&c.password_file) {
            return t.lines().next().unwrap_or("").trim().to_string();
        }
    }
    String::new()
}

fn epoch() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn num(v: f64) -> J {
    if v.fract() == 0.0 {
        J::Int(v as i64)
    } else {
        J::Float((v * 10.0).round() / 10.0)
    }
}

// ------------------------------------------------------------------ mqtt

/// Minimal MQTT 3.1.1 client: CONNECT, PUBLISH QoS0 (retain flag), SUBSCRIBE
/// QoS0, PINGREQ. That is exactly what a retained-telemetry channel needs and
/// nothing that a command path would need.
struct Mqtt {
    s: TcpStream,
    pid: u16,
}

fn enc_str(out: &mut Vec<u8>, s: &str) {
    let b = s.as_bytes();
    out.extend_from_slice(&(b.len().min(65535) as u16).to_be_bytes());
    out.extend_from_slice(&b[..b.len().min(65535)]);
}

fn varint(out: &mut Vec<u8>, mut n: usize) {
    loop {
        let mut b = (n % 128) as u8;
        n /= 128;
        if n > 0 {
            b |= 0x80;
        }
        out.push(b);
        if n == 0 {
            break;
        }
    }
}

impl Mqtt {
    fn open(hostport: &str) -> Result<Mqtt, String> {
        let addrs: Vec<_> = hostport
            .to_socket_addrs()
            .map_err(|e| format!("broker {}: {}", hostport, e))?
            .collect();
        for a in addrs {
            if let Ok(s) = TcpStream::connect_timeout(&a, Duration::from_secs(5)) {
                let _ = s.set_nodelay(true);
                let _ = s.set_read_timeout(Some(Duration::from_millis(500)));
                return Ok(Mqtt { s, pid: 1 });
            }
        }
        Err(format!("broker {}: unreachable", hostport))
    }

    fn send(&mut self, typ: u8, flags: u8, body: &[u8]) -> Result<(), String> {
        let mut pkt = Vec::with_capacity(body.len() + 5);
        pkt.push((typ << 4) | flags);
        varint(&mut pkt, body.len());
        pkt.extend_from_slice(body);
        self.s.write_all(&pkt).map_err(|e| format!("write: {}", e))
    }

    fn connect(
        &mut self,
        client_id: &str,
        user: &str,
        pass: &str,
        will: Option<(&str, &str)>,
        keepalive_s: u16,
    ) -> Result<(), String> {
        let mut b = Vec::new();
        enc_str(&mut b, "MQTT");
        b.push(4); // 3.1.1
        let mut flags = 0x02; // clean session
        if will.is_some() {
            flags |= 0x04 | 0x20; // will flag, will retain
        }
        if !user.is_empty() {
            flags |= 0x80;
            if !pass.is_empty() {
                flags |= 0x40;
            }
        }
        b.push(flags);
        b.extend_from_slice(&keepalive_s.to_be_bytes()); // keepalive s
        enc_str(&mut b, client_id);
        if let Some((t, m)) = will {
            enc_str(&mut b, t);
            enc_str(&mut b, m);
        }
        if !user.is_empty() {
            enc_str(&mut b, user);
            if !pass.is_empty() {
                enc_str(&mut b, pass);
            }
        }
        self.send(1, 0, &b)?;
        let (typ, body) = match self.read()? {
            Some(p) => p,
            None => return Err("connect: CONNACK timed out".into()),
        };
        if typ >> 4 != 2 {
            return Err(format!("connect: unexpected packet type {}", typ >> 4));
        }
        match body.get(1) {
            Some(0) => Ok(()),
            Some(rc) => Err(format!("connect refused, code {}", rc)),
            None => Err("connect: short CONNACK".into()),
        }
    }

    fn publish(&mut self, topic: &str, payload: &str, retain: bool) -> Result<(), String> {
        let mut b = Vec::with_capacity(topic.len() + payload.len() + 4);
        enc_str(&mut b, topic);
        b.extend_from_slice(payload.as_bytes());
        self.send(3, if retain { 0x01 } else { 0 }, &b)
    }

    /// Fills `buf`, retrying through socket read timeouts. `Ok(false)` means
    /// the timeout expired before the first byte (an idle socket); a timeout
    /// mid-packet is only fatal after 10 s, so a packet split across a 500 ms
    /// read timeout is not mistaken for a dead connection.
    fn fill(&mut self, buf: &mut [u8]) -> Result<bool, String> {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let mut got = 0;
        while got < buf.len() {
            match self.s.read(&mut buf[got..]) {
                Ok(0) => return Err("read: connection closed".into()),
                Ok(n) => got += n,
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock
                        || e.kind() == std::io::ErrorKind::TimedOut =>
                {
                    if got == 0 {
                        return Ok(false);
                    }
                    if std::time::Instant::now() > deadline {
                        return Err("read: partial packet timed out".into());
                    }
                }
                Err(e) => return Err(format!("read: {}", e)),
            }
        }
        Ok(true)
    }

    /// Reads one packet. `Ok(None)` is the idle read timeout, `Err` means the
    /// socket is unusable (reconnect).
    fn read(&mut self) -> Result<Option<(u8, Vec<u8>)>, String> {
        const MAX_BODY: usize = 1 << 20; // broker never sends us anything larger
        let mut h = [0u8; 1];
        if !self.fill(&mut h)? {
            return Ok(None);
        }
        let mut len = 0usize;
        let mut mul = 1usize;
        let mut i = 0;
        loop {
            let mut b = [0u8; 1];
            if !self.fill(&mut b)? {
                return Err("read: truncated length".into());
            }
            len += ((b[0] & 0x7f) as usize) * mul;
            if len > MAX_BODY {
                return Err(format!("read: packet of {} bytes exceeds cap", len));
            }
            mul *= 128;
            i += 1;
            if b[0] & 0x80 == 0 || i >= 4 {
                break;
            }
        }
        let mut body = vec![0u8; len];
        if !self.fill(&mut body)? {
            return Err("read: truncated body".into());
        }
        Ok(Some((h[0], body)))
    }

    fn subscribe(&mut self, filter: &str) -> Result<(), String> {
        let pid = self.pid;
        self.pid = self.pid.wrapping_add(1).max(1);
        let mut b = Vec::new();
        b.extend_from_slice(&pid.to_be_bytes());
        enc_str(&mut b, filter);
        b.push(0); // QoS0
        self.send(8, 0x02, &b)
    }

    fn ping(&mut self) -> Result<(), String> {
        self.send(12, 0, &[])
    }
}

// ------------------------------------------------------------------ probes

fn read_trim(p: &Path) -> Option<String> {
    fs::read_to_string(p).ok().map(|s| s.trim().to_string())
}

fn read_f(p: &Path) -> Option<f64> {
    read_trim(p).and_then(|s| s.parse::<f64>().ok())
}

struct Hwmon {
    dir: PathBuf,
    name: String,
}

fn hwmons() -> Vec<Hwmon> {
    let mut v = Vec::new();
    let root = Path::new("/sys/class/hwmon");
    let rd = match fs::read_dir(root) {
        Ok(r) => r,
        Err(_) => return v,
    };
    for e in rd.flatten() {
        let dir = e.path();
        let name = read_trim(&dir.join("name")).unwrap_or_default();
        v.push(Hwmon { dir, name });
    }
    // stable order so publish diffs are stable across runs
    v.sort_by(|a, b| a.dir.cmp(&b.dir));
    v
}

fn find_hwmon(kind: &[&str]) -> Option<Hwmon> {
    let all = hwmons();
    all.into_iter().find(|h| kind.iter().any(|k| h.name.eq_ignore_ascii_case(k)))
}

fn temps(h: &Hwmon) -> Vec<(String, f64)> {
    let mut out = Vec::new();
    for i in 1..=8 {
        let inp = h.dir.join(format!("temp{}_input", i));
        let v = match read_f(&inp) {
            Some(v) => v / 1000.0,
            None => continue,
        };
        if v < -50.0 || v > 200.0 {
            continue;
        }
        let label = read_trim(&h.dir.join(format!("temp{}_label", i)))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("temp{}", i));
        out.push((label, v));
    }
    out
}

fn pick_t<'a>(t: &'a [(String, f64)], names: &[&str]) -> Option<f64> {
    t.iter()
        .find(|(l, _)| names.iter().any(|n| l.to_ascii_lowercase().contains(n)))
        .map(|(_, v)| *v)
}

/// GPU block: vendor-agnostic. hwmon first (AMD/Intel/ nouveau), then
/// nvidia-smi when no hwmon node exists.
fn gpu_json() -> Option<J> {
    let mut m: Vec<(String, J)> = Vec::new();
    if let Some(h) = find_hwmon(&["amdgpu", "radeon", "nouveau", "i915", "xe", "nvidia"]) {
        let vendor = match h.name.as_str() {
            "amdgpu" | "radeon" => "amd",
            "nouveau" => "nvidia",
            "i915" | "xe" => "intel",
            _ => "nvidia",
        };
        m.push(("vendor".into(), J::Str(vendor.into())));
        let t = temps(&h);
        if let Some(v) = pick_t(&t, &["edge", "gpu core"]) {
            m.push(("edge_c".into(), num(v)));
        }
        if let Some(v) = pick_t(&t, &["junction", "hotspot", "gpu hotspot"]) {
            m.push(("junction_c".into(), num(v)));
        }
        if let Some(v) = pick_t(&t, &["mem", "vram"]) {
            m.push(("mem_temp_c".into(), num(v)));
        }
        if !m.iter().any(|(k, _)| k == "edge_c") && !t.is_empty() {
            m.push(("edge_c".into(), num(t[0].1)));
        }
        if let Some(v) = read_f(&h.dir.join("fan1_input")) {
            m.push(("fan_rpm".into(), num(v)));
        }
        if let Some(v) = read_f(&h.dir.join("pwm1")) {
            m.push(("fan_pct".into(), num(v / 255.0 * 100.0)));
        }
        if let Some(v) = read_f(&h.dir.join("power1_average")).or_else(|| read_f(&h.dir.join("power1_input"))) {
            m.push(("power_w".into(), num(v / 1_000_000.0)));
        }
    }
    // card*/device nodes: VRAM + busy, whichever card has them
    if let Ok(rd) = fs::read_dir("/sys/class/drm") {
        for e in rd.flatten() {
            let dev = e.path().join("device");
            if let (Some(used), Some(total)) = (
                read_f(&dev.join("mem_info_vram_used")),
                read_f(&dev.join("mem_info_vram_total")),
            ) {
                if total > 0.0 {
                    m.push(("vram_used_mb".into(), num(used / 1_048_576.0)));
                    m.push(("vram_total_mb".into(), num(total / 1_048_576.0)));
                    if let Some(u) = read_f(&dev.join("gpu_busy_percent")) {
                        m.push(("busy_pct".into(), num(u)));
                    }
                    break;
                }
            }
        }
    }
    if m.is_empty() {
        if let Ok(o) = std::process::Command::new("nvidia-smi")
            .args(["--query-gpu=temperature.gpu,fan.speed,power.draw,memory.used,memory.total,utilization.gpu",
                   "--format=csv,noheader,nounits"])
            .output()
        {
            if o.status.success() {
                let s = String::from_utf8_lossy(&o.stdout);
                let f: Vec<&str> = s.trim().split(',').map(|x| x.trim()).collect();
                let g = |i: usize| f.get(i).and_then(|x| x.parse::<f64>().ok());
                m.push(("vendor".into(), J::Str("nvidia".into())));
                for (k, i) in [("edge_c", 0), ("fan_pct", 1), ("power_w", 2), ("vram_used_mb", 3), ("vram_total_mb", 4), ("busy_pct", 5)] {
                    if let Some(v) = g(i) {
                        m.push((k.into(), num(v)));
                    }
                }
            }
        }
    }
    if m.is_empty() {
        return None;
    }
    Some(J::Obj(m))
}

fn cpu_json() -> J {
    let mut m: Vec<(String, J)> = Vec::new();
    let mut tctl = None;
    for h in hwmons() {
        if h.name == "k10temp" || h.name == "zenpower" || h.name == "coretemp" {
            let t = temps(&h);
            tctl = pick_t(&t, &["tctl", "package", "tdie"]).or_else(|| t.first().map(|x| x.1));
            if tctl.is_some() {
                m.push(("sensor".into(), J::Str(h.name.clone())));
                break;
            }
        }
    }
    if tctl.is_none() {
        if let Ok(rd) = fs::read_dir("/sys/class/thermal") {
            for e in rd.flatten() {
                let typ = read_trim(&e.path().join("type")).unwrap_or_default();
                if typ.contains("x86_pkg") || typ.contains("cpu") {
                    tctl = read_f(&e.path().join("temp")).map(|v| v / 1000.0);
                    break;
                }
            }
        }
    }
    if let Some(v) = tctl {
        m.push(("tctl_c".into(), num(v)));
    }
    if let Some(s) = read_trim(Path::new("/proc/loadavg")) {
        let f: Vec<&str> = s.split_whitespace().collect();
        if let Some(l) = f.first().and_then(|x| x.parse::<f64>().ok()) {
            m.push(("load1".into(), num(l)));
        }
    }
    if let Some(v) = cpu_freq_mhz() {
        m.push(("freq_mhz".into(), num(v)));
    }
    J::Obj(m)
}

fn cpu_freq_mhz() -> Option<f64> {
    let s = read_trim(Path::new("/proc/cpuinfo"))?;
    for line in s.lines() {
        if line.starts_with("cpu MHz") {
            if let Some((_, v)) = line.split_once(':') {
                return v.trim().parse().ok();
            }
        }
    }
    None
}

fn mem_json() -> J {
    let mut m: Vec<(String, J)> = Vec::new();
    let mut total = 0.0;
    let mut avail = 0.0;
    if let Ok(s) = fs::read_to_string("/proc/meminfo") {
        for l in s.lines() {
            let f: Vec<&str> = l.split_whitespace().collect();
            if f.len() >= 2 {
                let kb: f64 = f[1].parse().unwrap_or(0.0);
                match f[0] {
                    "MemTotal:" => total = kb / 1024.0,
                    "MemAvailable:" => avail = kb / 1024.0,
                    _ => {}
                }
            }
        }
    }
    if total > 0.0 {
        m.push(("total_mb".into(), num(total)));
        m.push(("avail_mb".into(), num(avail)));
        m.push(("used_pct".into(), num((total - avail) / total * 100.0)));
    }
    J::Obj(m)
}

fn zfs_json() -> Option<J> {
    // Pool health from /proc/spl/kstat/zfs/<pool>/state is world-readable and
    // costs one read per pool, so this needs no privileges and no exec. Capacity
    // needs `zpool list` (usually root); when that is unavailable the field is
    // simply absent — missing is not zero.
    let dir = Path::new("/proc/spl/kstat/zfs");
    let rd = fs::read_dir(dir).ok()?;
    let mut names: Vec<String> = Vec::new();
    for e in rd.flatten() {
        if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            names.push(e.file_name().to_string_lossy().to_string());
        }
    }
    if names.is_empty() {
        return None;
    }
    names.sort();
    let mut caps: Vec<(String, f64)> = Vec::new();
    if let Ok(out) = std::process::Command::new("zpool")
        .args(["list", "-H", "-p", "-o", "name,capacity"])
        .output()
    {
        if out.status.success() {
            for l in String::from_utf8_lossy(&out.stdout).lines() {
                let f: Vec<&str> = l.split('\t').collect();
                if f.len() >= 2 {
                    if let Ok(p) = f[1].trim().trim_end_matches('%').parse::<f64>() {
                        caps.push((f[0].to_string(), p));
                    }
                }
            }
        }
    }
    let mut pools: Vec<J> = Vec::new();
    for n in names {
        let state = fs::read_to_string(dir.join(&n).join("state"))
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|_| "unknown".into());
        let mut o = vec![
            ("pool".to_string(), J::Str(n.clone())),
            ("state".to_string(), J::Str(state)),
        ];
        if let Some((_, p)) = caps.iter().find(|(c, _)| c == &n) {
            o.push(("used_pct".into(), num(*p)));
        }
        pools.push(J::Obj(o));
    }
    Some(J::Obj(vec![("pools".into(), J::Arr(pools))]))
}

fn services_json(list: &[String]) -> J {
    let mut arr = Vec::new();
    for s in list {
        let active = std::process::Command::new("systemctl")
            .args(["is-active", "--quiet", s])
            .status()
            .map(|st| st.success())
            .unwrap_or(false);
        arr.push(J::Obj(vec![
            ("unit".into(), J::Str(s.clone())),
            ("active".into(), J::Bool(active)),
        ]));
    }
    J::Obj(vec![("units".into(), J::Arr(arr))])
}

fn boot_epoch() -> u64 {
    if let Ok(s) = fs::read_to_string("/proc/stat") {
        for l in s.lines() {
            if let Some(v) = l.strip_prefix("btime ") {
                return v.trim().parse().unwrap_or(0);
            }
        }
    }
    0
}

// ------------------------------------------------------------------ audit
//
// One bounded log for every command attempt, allowed or refused. The file is
// rotated when it would exceed `audit_max_bytes`; at most `audit_keep` files
// exist, so the on-disk ceiling is audit_max_bytes * audit_keep and the oldest
// file is dropped first. Nothing here grows without a bound.

struct Audit {
    dir: PathBuf,
    max_bytes: u64,
    keep: u32,
}

impl Audit {
    fn new(dir: PathBuf, max_bytes: u64, keep: u32) -> Audit {
        Audit { dir, max_bytes: max_bytes.max(4096), keep: keep.clamp(1, 8) }
    }

    fn from_config(c: &Config) -> Audit {
        Audit::new(state_dir(c), c.audit_max_bytes, c.audit_keep)
    }

    fn ceiling(&self) -> u64 {
        self.max_bytes.saturating_mul(self.keep as u64)
    }

    fn append(&self, line: &str) {
        let _ = fs::create_dir_all(&self.dir);
        let cur = self.dir.join("audit.jsonl");
        // Hard clamp: a single line can never exceed the per-file cap, even if
        // a future caller forgets to bound a field.
        let line: std::borrow::Cow<str> = if line.len() as u64 + 1 > self.max_bytes {
            std::borrow::Cow::Owned(line.chars().take(self.max_bytes as usize - 1).collect())
        } else {
            std::borrow::Cow::Borrowed(line)
        };
        let add = line.len() as u64 + 1;
        let sz = fs::metadata(&cur).map(|m| m.len()).unwrap_or(0);
        if sz + add > self.max_bytes {
            // drop the oldest rotated file, shift the rest, start a new current
            let _ = fs::remove_file(self.dir.join(format!("audit.jsonl.{}", self.keep - 1)));
            for i in (1..self.keep - 1).rev() {
                let from = self.dir.join(format!("audit.jsonl.{}", i));
                let to = self.dir.join(format!("audit.jsonl.{}", i + 1));
                let _ = fs::rename(&from, &to);
            }
            if self.keep >= 2 {
                let _ = fs::rename(&cur, self.dir.join("audit.jsonl.1"));
            } else {
                let _ = fs::remove_file(&cur);
            }
        }
        if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(&cur) {
            let _ = f.write_all(line.as_bytes());
            let _ = f.write_all(b"\n");
        }
    }
}

// ------------------------------------------------------------------ actions
//
// The security boundary. Every action is a named string with typed args, and
// every bound is checked here, in the daemon, before sysfs is touched. No
// action takes a path, a command, or a free-form string that becomes argv.

struct CmdErr {
    code: &'static str,
    detail: String,
}

fn cerr(code: &'static str, detail: impl Into<String>) -> CmdErr {
    CmdErr { code, detail: detail.into() }
}

/// Watts must be a JSON integer inside the owner's configured bounds. There
/// is no compiled-in range. A float or a string is bad-args, not coerced.
fn v_power_cap(c: &Config, args: &J) -> Result<i64, CmdErr> {
    let (min_w, max_w) = match (c.power_cap_min_w, c.power_cap_max_w) {
        (Some(min), Some(max)) => (min, max),
        _ => {
            return Err(cerr(
                "not-allowed",
                "power-cap bounds are not configured (set power_cap_min_w and power_cap_max_w)",
            ));
        }
    };
    let w = match args.get("watts") {
        Some(J::Int(i)) => *i,
        Some(_) => return Err(cerr("bad-args", "watts: integer required")),
        None => return Err(cerr("bad-args", "watts: missing")),
    };
    if w < min_w || w > max_w {
        return Err(cerr(
            "out-of-range",
            format!("watts must be {}..{}", min_w, max_w),
        ));
    }
    Ok(w)
}

/// mode is the enum auto|manual. amdgpu pwm1_enable: 1 = manual, 2 = automatic.
fn v_fan_mode(args: &J) -> Result<(&'static str, &'static str), CmdErr> {
    let m = match args.get("mode") {
        Some(J::Str(s)) => s.as_str(),
        Some(_) => return Err(cerr("bad-args", "mode: string required")),
        None => return Err(cerr("bad-args", "mode: missing")),
    };
    match m {
        "auto" => Ok(("auto", "2")),
        "manual" => Ok(("manual", "1")),
        _ => Err(cerr("bad-args", "mode must be auto|manual")),
    }
}

fn require_action(c: &Config, name: &str) -> Result<(), CmdErr> {
    if !c.allow_writes {
        return Err(cerr("not-allowed", "writes disabled (allow_writes = false)"));
    }
    if !c.actions.iter().any(|a| a == name) {
        return Err(cerr("not-allowed", format!("action '{}' is not in actions", name)));
    }
    Ok(())
}

fn amdgpu_hwmon() -> Result<Hwmon, CmdErr> {
    find_hwmon(&["amdgpu"]).ok_or_else(|| cerr("unsupported", "no amdgpu hwmon node"))
}

fn opt_int(v: Option<f64>) -> J {
    match v {
        Some(x) => J::Int((x / 1_000_000.0).round() as i64),
        None => J::Null,
    }
}

fn act_power_cap(c: &Config, args: &J) -> Result<J, CmdErr> {
    require_action(c, "power-cap")?;
    let w = v_power_cap(c, args)?;
    let h = amdgpu_hwmon()?;
    let cap = h.dir.join("power1_cap");
    let uw = w.saturating_mul(1_000_000);
    let hw_min = read_f(&h.dir.join("power1_cap_min"));
    let hw_max = read_f(&h.dir.join("power1_cap_max"));
    // Intersect the owner's configured range with the hardware range. Refuse
    // rather than write a value the driver will reject with an opaque EINVAL.
    if let Some(mn) = hw_min {
        if (uw as f64) < mn {
            return Err(cerr("out-of-range", format!("hardware minimum is {} W", (mn / 1e6).round() as i64)));
        }
    }
    if let Some(mx) = hw_max {
        if uw as f64 > mx {
            return Err(cerr("out-of-range", format!("hardware maximum is {} W", (mx / 1e6).round() as i64)));
        }
    }
    let prev = read_f(&cap);
    fs::write(&cap, format!("{}\n", uw))
        .map_err(|e| cerr("io-error", format!("{}: {}", cap.display(), e)))?;
    let readback = read_f(&cap);
    let got = readback.map(|v| (v / 1e6).round() as i64);
    if got != Some(w) {
        return Err(cerr(
            "io-error",
            format!("readback {:?} W after writing {} W", got, w),
        ));
    }
    Ok(J::Obj(vec![
        ("applied_watts".into(), J::Int(w)),
        ("readback_watts".into(), J::Int(w)),
        ("previous_watts".into(), opt_int(prev)),
        ("cap_min_w".into(), opt_int(hw_min)),
        ("cap_max_w".into(), opt_int(hw_max)),
        ("config_min_w".into(), J::Int(c.power_cap_min_w.unwrap_or(0))),
        ("config_max_w".into(), J::Int(c.power_cap_max_w.unwrap_or(0))),
    ]))
}

fn act_fan_mode(c: &Config, args: &J) -> Result<J, CmdErr> {
    require_action(c, "fan-mode")?;
    let (mode, enable) = v_fan_mode(args)?;
    let h = amdgpu_hwmon()?;
    let p = h.dir.join("pwm1_enable");
    let prev = read_trim(&p);
    fs::write(&p, format!("{}\n", enable))
        .map_err(|e| cerr("io-error", format!("{}: {}", p.display(), e)))?;
    let readback = read_trim(&p);
    if readback.as_deref() != Some(enable) {
        return Err(cerr(
            "io-error",
            format!("pwm1_enable readback {:?} after writing {}", readback, enable),
        ));
    }
    // Report the duty the driver is holding, not a value we set: phase 2 does
    // not touch pwm1, so switching to manual cannot pin a new duty cycle.
    let pwm_pct = read_f(&h.dir.join("pwm1")).map(|v| (v / 255.0 * 1000.0).round() / 10.0);
    let rpm = read_f(&h.dir.join("fan1_input"));
    Ok(J::Obj(vec![
        ("mode".into(), J::Str(mode.into())),
        ("pwm1_enable".into(), J::Int(enable.parse().unwrap_or(0))),
        ("previous_enable".into(), prev.map(J::Str).unwrap_or(J::Null)),
        ("pwm_pct".into(), pwm_pct.map(|v| num(v)).unwrap_or(J::Null)),
        ("fan_rpm".into(), rpm.map(|v| num(v)).unwrap_or(J::Null)),
    ]))
}

fn dispatch(c: &Config, action: &str, args: &J) -> Result<J, CmdErr> {
    match action {
        "power-cap" => act_power_cap(c, args),
        "fan-mode" => act_fan_mode(c, args),
        other => Err(cerr("not-allowed", format!("unknown action '{}'", other))),
    }
}

// ------------------------------------------------------------------ request

struct CmdReq {
    id: String,
    action: String,
    args: J,
    caller: String,
    ts: u64,
}

fn valid_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.chars().all(|c| c.is_ascii_alphanumeric() || "._:-".contains(c))
}

fn parse_cmd(payload: &str) -> Result<CmdReq, String> {
    let v = crate::json::parse(payload).map_err(|e| format!("json: {}", e))?;
    let id = v.get("id").and_then(|x| x.as_str()).unwrap_or("").to_string();
    if !valid_id(&id) {
        return Err("id: 1..128 chars of [A-Za-z0-9._:-] required".into());
    }
    let action = v.get("action").and_then(|x| x.as_str()).unwrap_or("").to_string();
    if action.is_empty() || action.len() > 64 {
        return Err("action: 1..64 chars required".into());
    }
    let args = v.get("args").cloned().unwrap_or(J::Obj(Vec::new()));
    if args.as_obj().is_none() {
        return Err("args: object required".into());
    }
    let caller: String = v
        .get("caller")
        .and_then(|x| x.as_str())
        .unwrap_or("unknown")
        .chars()
        .take(64)
        .collect();
    let ts = v.get("ts").and_then(|x| x.as_i64()).ok_or("ts: epoch seconds required")?;
    if ts < 0 {
        return Err("ts: must be positive".into());
    }
    Ok(CmdReq { id, action, args, caller, ts: ts as u64 })
}

fn cap_args(a: &J, max: usize) -> J {
    if compact(a).len() <= max {
        a.clone()
    } else {
        J::Obj(vec![("truncated".into(), J::Bool(true))])
    }
}

#[allow(clippy::too_many_arguments)]
fn audit_line(
    c: &Config,
    ts: u64,
    id: &str,
    caller: &str,
    action: &str,
    args: &J,
    ok: bool,
    code: Option<&str>,
    detail: Option<&str>,
    took_ms: u64,
    duplicate: bool,
) -> String {
    let detail_s: String = detail.unwrap_or("").chars().take(200).collect();
    compact(&J::Obj(vec![
        ("ts".into(), J::Int(ts as i64)),
        ("box".into(), J::Str(c.boxname.clone())),
        ("id".into(), J::Str(id.chars().take(128).collect())),
        ("caller".into(), J::Str(caller.chars().take(64).collect())),
        ("action".into(), J::Str(action.chars().take(64).collect())),
        ("args".into(), cap_args(args, 512)),
        ("ok".into(), J::Bool(ok)),
        ("error".into(), code.map(|x| J::Str(x.into())).unwrap_or(J::Null)),
        ("detail".into(), if detail.is_some() { J::Str(detail_s) } else { J::Null }),
        ("took_ms".into(), J::Int(took_ms as i64)),
        ("duplicate".into(), J::Bool(duplicate)),
    ]))
}

// ------------------------------------------------------------------ state

fn state_dir(c: &Config) -> PathBuf {
    if !c.state_dir.is_empty() {
        return PathBuf::from(&c.state_dir);
    }
    if let Ok(p) = std::env::var("STATE_DIRECTORY") {
        if !p.is_empty() {
            // systemd may pass a colon-separated list; the first entry is ours.
            return PathBuf::from(p.split(':').next().unwrap_or(&p));
        }
    }
    let base = match std::env::var("XDG_STATE_HOME") {
        Ok(p) if !p.is_empty() => PathBuf::from(p),
        _ => PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| ".".into())).join(".local/state"),
    };
    base.join("rhlab")
}

fn state_path(c: &Config, name: &str) -> PathBuf {
    state_dir(c).join(format!("{}.json", name))
}

fn write_state(c: &Config, name: &str, doc: &J) {
    let p = state_path(c, name);
    if let Some(d) = p.parent() {
        let _ = fs::create_dir_all(d);
    }
    let tmp = p.with_extension("json.tmp");
    if fs::write(&tmp, format!("{}\n", dumps(doc))).is_ok() {
        let _ = fs::rename(&tmp, &p);
    }
}

// ------------------------------------------------------------------ agent

struct Agent {
    cfg: Config,
    mqtt: Option<Mqtt>,
    last: Vec<(String, String)>, // group -> last payload (change detection)
    state: Vec<(String, J)>,     // group -> latest value, for last-good file
    tick: u64,
    audit: Audit,
    recent: Vec<(String, String)>, // id -> final reply, fixed ring for dedupe
}

impl Agent {
    fn envelope(&self, group: &str, body: J) -> String {
        let mut m = vec![
            ("v".to_string(), J::Int(1)),
            ("ts".to_string(), J::Int(epoch() as i64)),
            ("box".to_string(), J::Str(self.cfg.boxname.clone())),
            ("group".to_string(), J::Str(group.to_string())),
            ("interval_ms".to_string(), J::Int(self.cfg.interval_ms as i64)),
            ("boot".to_string(), J::Int(boot_epoch() as i64)),
        ];
        if let J::Obj(b) = body {
            m.extend(b);
        }
        compact(&J::Obj(m))
    }

    fn presence(&self) -> String {
        dumps(&J::Obj(vec![
            ("v".to_string(), J::Int(1)),
            ("ts".to_string(), J::Int(epoch() as i64)),
            ("state".to_string(), J::Str("online".into())),
            ("box".to_string(), J::Str(self.cfg.boxname.clone())),
            ("agent".to_string(), J::Str("rhlab".into())),
            ("agent_version".to_string(), J::Str(AGENT_VERSION.into())),
            ("boot".to_string(), J::Int(boot_epoch() as i64)),
            ("interval_ms".to_string(), J::Int(self.cfg.interval_ms as i64)),
        ]))
    }

    fn connect(&mut self) -> Result<(), String> {
        let user = self.cfg.user.clone();
        let pass = password(&self.cfg);
        let mut m = Mqtt::open(&self.cfg.broker)?;
        let cid = format!("rhlab-{}-{}", self.cfg.boxname, std::process::id());
        let state_topic = format!("hlab/{}/state", self.cfg.boxname);
        let will = compact(&J::Obj(vec![
            ("v".to_string(), J::Int(1)),
            ("state".to_string(), J::Str("offline".into())),
            ("box".to_string(), J::Str(self.cfg.boxname.clone())),
            ("agent".to_string(), J::Str("rhlab".into())),
        ]));
        let ka = ((self.cfg.interval_ms / 1000) as u16 * 2).clamp(30, 300);
        m.connect(&cid, &user, &pass, Some((&state_topic, &will)), ka)?;
        m.publish(&state_topic, &self.presence(), true)?;
        // Subscribe after CONNECT so a reconnect always re-arms the command
        // path. QoS0: the ack (and the reply) is on the wire, not in MQTT.
        m.subscribe(&format!("hlab/{}/cmd", self.cfg.boxname))?;
        eprintln!(
            "rhlab bus agent: {} -> {} every {} ms (box {})",
            hostname(),
            self.cfg.broker,
            self.cfg.interval_ms,
            self.cfg.boxname
        );
        self.mqtt = Some(m);
        // force a full republish after every (re)connect
        self.last.clear();
        Ok(())
    }

    fn groups(&self) -> Vec<(String, J)> {
        let mut g = vec![
            ("cpu".to_string(), cpu_json()),
            ("mem".to_string(), mem_json()),
        ];
        if let Some(j) = gpu_json() {
            g.push(("gpu".to_string(), j));
        }
        if !self.cfg.services.is_empty() && self.tick % self.cfg.services_interval.max(1) == 0 {
            g.push(("services".to_string(), services_json(&self.cfg.services)));
        }
        if self.cfg.storage != "off" && self.tick % self.cfg.services_interval.max(1) == 0 {
            if let Some(j) = zfs_json() {
                g.push(("storage".to_string(), j));
            }
        }
        g
    }

    fn publish_tick(&mut self) -> Result<(), String> {
        let groups = self.groups();
        let hb = self.cfg.heartbeat.max(1);
        let heartbeat = self.tick % hb == 0 || self.tick == 1;
        let mut all = Vec::new();
        for (name, body) in groups {
            let body_txt = compact(&body);
            let payload = self.envelope(&name, body.clone());
            let topic = format!("hlab/{}/telemetry/{}", self.cfg.boxname, name);
            // compare metrics only: the envelope's `ts` changes every tick
            let changed = self
                .last
                .iter()
                .find(|(g, _)| g == &name)
                .map(|(_, p)| p != &body_txt)
                .unwrap_or(true);
            if changed || heartbeat {
                match &mut self.mqtt {
                    Some(m) => m.publish(&topic, &payload, true)?,
                    None => return Err("not connected".into()),
                }
                match self.last.iter_mut().find(|(g, _)| g == &name) {
                    Some(slot) => slot.1 = body_txt.clone(),
                    None => self.last.push((name.clone(), body_txt.clone())),
                }
            }
            if let J::Obj(b) = body {
                all.extend(b);
            }
        }
        // Refresh presence on the heartbeat too: otherwise `state.ts` freezes at
        // connect time and a healthy box reads as "online age=600s", which is
        // indistinguishable from a wedged agent.
        if heartbeat {
            let t = format!("hlab/{}/state", self.cfg.boxname);
            let p = self.presence();
            match &mut self.mqtt {
                Some(m) => m.publish(&t, &p, true)?,
                None => return Err("not connected".into()),
            }
        }
        let snap = J::Obj(vec![
            ("v".to_string(), J::Int(1)),
            ("ts".to_string(), J::Int(epoch() as i64)),
            ("box".to_string(), J::Str(self.cfg.boxname.clone())),
            ("agent".to_string(), J::Str("rhlab".into())),
            ("telemetry".to_string(), J::Obj(all)),
        ]);
        write_state(&self.cfg, &self.cfg.boxname, &snap);
        Ok(())
    }

    fn publish_reply(&mut self, topic: &str, payload: &str) {
        if let Some(m) = &mut self.mqtt {
            if let Err(e) = m.publish(topic, payload, false) {
                // A reply that cannot be published is an error, not a tick.
                eprintln!("rhlab bus agent: reply publish failed: {}", e);
                self.mqtt = None;
            }
        }
    }

    fn remember(&mut self, id: &str, reply: String) {
        self.recent.push((id.to_string(), reply));
        if self.recent.len() > 64 {
            self.recent.remove(0);
        }
    }

    /// One command, one ack, one final reply, one audit line. Every refusal
    /// is named; a malformed request that cannot be correlated is logged and
    /// dropped (there is nowhere safe to reply without a valid id).
    fn on_command(&mut self, payload: &str) {
        let now = epoch();
        let req = match parse_cmd(payload) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("rhlab bus agent: rejected command: {}", e);
                self.audit
                    .append(&audit_line(&self.cfg, now, "", "", "", &J::Obj(Vec::new()), false, Some("bad-args"), Some(&e), 0, false));
                return;
            }
        };
        let topic = format!("hlab/{}/reply/{}", self.cfg.boxname, req.id);

        // Duplicate delivery of the same id returns the cached final reply and
        // does not re-run the write.
        if let Some((_, cached)) = self.recent.iter().find(|(i, _)| i == &req.id) {
            let cached = cached.clone();
            self.publish_reply(&topic, &cached);
            self.audit.append(&audit_line(
                &self.cfg, now, &req.id, &req.caller, &req.action, &req.args,
                true, None, Some("duplicate request id; reply replayed"), 0, true,
            ));
            return;
        }

        let t0 = std::time::Instant::now();
        if now.abs_diff(req.ts) > self.cfg.request_max_age_s {
            let took = t0.elapsed().as_millis() as u64;
            let detail = format!("request ts {} is {}s old (max {})", req.ts, now.abs_diff(req.ts), self.cfg.request_max_age_s);
            let reply = compact(&J::Obj(vec![
                ("v".into(), J::Int(1)),
                ("ts".into(), J::Int(now as i64)),
                ("id".into(), J::Str(req.id.clone())),
                ("ok".into(), J::Bool(false)),
                ("error".into(), J::Str("stale-request".into())),
                ("detail".into(), J::Str(detail.clone())),
                ("took_ms".into(), J::Int(took as i64)),
            ]));
            self.publish_reply(&topic, &reply);
            self.audit.append(&audit_line(
                &self.cfg, now, &req.id, &req.caller, &req.action, &req.args,
                false, Some("stale-request"), Some(&detail), took, false,
            ));
            self.remember(&req.id, reply);
            return;
        }

        // Immediate ack: a write is never fire-and-forget.
        let ack = compact(&J::Obj(vec![
            ("v".into(), J::Int(1)),
            ("ts".into(), J::Int(now as i64)),
            ("id".into(), J::Str(req.id.clone())),
            ("action".into(), J::Str(req.action.clone())),
            ("ack".into(), J::Bool(true)),
        ]));
        self.publish_reply(&topic, &ack);
        if self.mqtt.is_none() {
            // The write is never fire-and-forget: if the ack could not reach
            // the broker, do not touch hardware. The caller gets no ack and
            // can safely retry with the same id.
            let detail = "ack could not be published; write not attempted";
            self.audit.append(&audit_line(
                &self.cfg, now, &req.id, &req.caller, &req.action, &req.args,
                false, Some("io-error"), Some(detail), 0, false,
            ));
            return;
        }

        let outcome = dispatch(&self.cfg, &req.action, &req.args);
        let took = t0.elapsed().as_millis() as u64;
        let reply = match &outcome {
            Ok(result) => compact(&J::Obj(vec![
                ("v".into(), J::Int(1)),
                ("ts".into(), J::Int(epoch() as i64)),
                ("id".into(), J::Str(req.id.clone())),
                ("ok".into(), J::Bool(true)),
                ("took_ms".into(), J::Int(took as i64)),
                ("result".into(), result.clone()),
            ])),
            Err(e) => compact(&J::Obj(vec![
                ("v".into(), J::Int(1)),
                ("ts".into(), J::Int(epoch() as i64)),
                ("id".into(), J::Str(req.id.clone())),
                ("ok".into(), J::Bool(false)),
                ("error".into(), J::Str(e.code.into())),
                ("detail".into(), J::Str(e.detail.clone())),
                ("took_ms".into(), J::Int(took as i64)),
            ])),
        };
        self.publish_reply(&topic, &reply);
        let (ok, code, detail) = match &outcome {
            Ok(_) => (true, None, None),
            Err(e) => (false, Some(e.code), Some(e.detail.as_str())),
        };
        self.audit.append(&audit_line(
            &self.cfg, now, &req.id, &req.caller, &req.action, &req.args,
            ok, code, detail, took, false,
        ));
        self.remember(&req.id, reply);
    }

    fn run(&mut self) -> i32 {
        let mut backoff = 1u64;
        if let Err(e) = self.connect() {
            eprintln!("rhlab bus agent: {} (retrying)", e);
        }
        let interval = Duration::from_millis(self.cfg.interval_ms);
        let mut last_ping = std::time::Instant::now();
        loop {
            if self.mqtt.is_none() {
                std::thread::sleep(Duration::from_secs(backoff));
                match self.connect() {
                    Ok(()) => {
                        backoff = 1;
                        eprintln!("rhlab bus agent: reconnected");
                    }
                    Err(e) => {
                        eprintln!("rhlab bus agent: {} (retrying in {}s)", e, backoff);
                        backoff = (backoff * 2).min(30);
                        continue;
                    }
                }
            }
            let t0 = std::time::Instant::now();
            let res = self.publish_tick();
            if let Err(e) = res {
                eprintln!("rhlab bus agent: publish failed: {}", e);
                self.mqtt = None;
                continue;
            }
            self.tick = self.tick.wrapping_add(1);
            if last_ping.elapsed() > Duration::from_secs(20) {
                if let Some(m) = &mut self.mqtt {
                    if let Err(e) = m.ping() {
                        eprintln!("rhlab bus agent: ping failed: {}", e);
                        self.mqtt = None;
                    }
                }
                last_ping = std::time::Instant::now();
            }
            // Drain inbound packets until this tick's time is up: commands are
            // answered as they arrive, not on the next tick. Handled on the same
            // thread as telemetry, so a write can never race the probe reads.
            // Ok(None) is the idle read timeout (500 ms), which is also the
            // sleep granularity, so a command's worst-case wait is ~0.5 s
            // instead of a full interval_ms.
            while t0.elapsed() < interval {
                let mut inbound: Vec<(u8, Vec<u8>)> = Vec::new();
                if let Some(m) = &mut self.mqtt {
                    // Bounded per pass: a flood cannot grow this vec without
                    // limit; anything beyond 32 packets stays in the socket.
                    for _ in 0..32 {
                        match m.read() {
                            Ok(Some((typ, body))) => {
                                if typ >> 4 == 3 {
                                    inbound.push((typ, body));
                                }
                            }
                            Ok(None) => break,
                            Err(e) => {
                                eprintln!("rhlab bus agent: {}", e);
                                self.mqtt = None;
                                break;
                            }
                        }
                    }
                }
                for (typ, body) in inbound {
                    if let Some((topic, payload)) = pretty(typ, &body) {
                        if topic == format!("hlab/{}/cmd", self.cfg.boxname) {
                            self.on_command(&payload);
                        }
                    }
                }
                if self.mqtt.is_none() {
                    break;
                }
                if last_ping.elapsed() > Duration::from_secs(20) {
                    if let Some(m) = &mut self.mqtt {
                        if let Err(e) = m.ping() {
                            eprintln!("rhlab bus agent: ping failed: {}", e);
                            self.mqtt = None;
                        }
                    }
                    last_ping = std::time::Instant::now();
                }
            }
        }
    }
}

// ------------------------------------------------------------------ reader

fn reader(cfg: &Config, filter: &str) -> Result<Mqtt, String> {
    let mut m = Mqtt::open(&cfg.broker)?;
    let cid = format!("rhlab-reader-{}", std::process::id());
    let ka = ((cfg.interval_ms / 1000) as u16 * 2).clamp(30, 300);
    m.connect(&cid, &cfg.user, &password(cfg), None, ka)?;
    m.subscribe(filter)?;
    Ok(m)
}

fn pretty(typ: u8, body: &[u8]) -> Option<(String, String)> {
    if typ >> 4 != 3 {
        return None;
    }
    let qos = (typ >> 1) & 0x03;
    let mut i = 0;
    if body.len() < 2 {
        return None;
    }
    let tl = ((body[0] as usize) << 8) | body[1] as usize;
    i += 2;
    let topic = String::from_utf8_lossy(body.get(i..i + tl)?).to_string();
    i += tl;
    if qos > 0 {
        i += 2;
    }
    Some((topic, String::from_utf8_lossy(body.get(i..)?).to_string()))
}

fn cmd_watch(args: &[String]) -> i32 {
    let mut cfg_path = client_config_path();
    let mut duration = 0u64; // 0 = forever
    let mut filter = String::from("hlab/+/+");
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--config" | "-c" => {
                i += 1;
                if let Some(p) = args.get(i) {
                    cfg_path = PathBuf::from(p);
                }
            }
            "--duration" | "-d" => {
                i += 1;
                duration = args.get(i).and_then(|s| s.parse().ok()).unwrap_or(0);
            }
            other if !other.starts_with('-') => filter = other.to_string(),
            other => {
                eprintln!("rhlab bus watch: unknown flag {}", other);
                return 2;
            }
        }
        i += 1;
    }
    let cfg = match parse_config(&cfg_path) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("rhlab bus watch: {}", e);
            return 1;
        }
    };
    let mut m = match reader(&cfg, &filter) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("rhlab bus watch: {}", e);
            return 1;
        }
    };
    let t0 = epoch();
    let mut last_ping = std::time::Instant::now();
    loop {
        if duration > 0 && epoch() - t0 >= duration {
            return 0;
        }
        match m.read() {
            Ok(Some((typ, body))) => {
                if let Some((topic, payload)) = pretty(typ, &body) {
                    let ts = extract_ts(&payload).unwrap_or(0);
                    let age = if ts > 0 { epoch().saturating_sub(ts) as i64 } else { -1 };
                    println!("{} age={}s {}", topic, age, payload);
                    let _ = std::io::stdout().flush();
                }
            }
            Ok(None) => {
                if last_ping.elapsed() > Duration::from_secs(20) {
                    if m.ping().is_err() {
                        eprintln!("rhlab bus watch: broker connection lost");
                        return 1;
                    }
                    last_ping = std::time::Instant::now();
                }
                continue;
            }
            Err(e) => {
                eprintln!("rhlab bus watch: {}", e);
                return 1;
            }
        }
    }
}

fn extract_ts(payload: &str) -> Option<u64> {
    // {...,"ts":123,...} — cheap scan, no full parse needed for display
    let i = payload.find("\"ts\":")? + 5;
    let rest = &payload[i..];
    let rest = rest.trim_start();
    let end = rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len());
    rest[..end].parse().ok()
}

fn cmd_status(args: &[String]) -> i32 {
    let mut cfg_path = client_config_path();
    let mut wait = 700u64;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--config" | "-c" => {
                i += 1;
                if let Some(p) = args.get(i) {
                    cfg_path = PathBuf::from(p);
                }
            }
            "--wait" => {
                i += 1;
                wait = args.get(i).and_then(|s| s.parse().ok()).unwrap_or(700);
            }
            other => {
                eprintln!("rhlab bus status: unknown argument {}", other);
                return 2;
            }
        }
        i += 1;
    }
    let cfg = match parse_config(&cfg_path) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("rhlab bus status: {}", e);
            return 1;
        }
    };
    let mut m = match reader(&cfg, "hlab/+/state") {
        Ok(m) => m,
        Err(e) => {
            eprintln!("rhlab bus status: {}", e);
            return 1;
        }
    };
    let _ = m.subscribe("hlab/+/telemetry/+");
    let deadline = std::time::Instant::now() + Duration::from_millis(wait);
    let mut boxes: Vec<(String, String, u64, Vec<String>)> = Vec::new();
    while std::time::Instant::now() < deadline {
        if let Ok(Some((typ, body))) = m.read() {
            if let Some((topic, payload)) = pretty(typ, &body) {
                let parts: Vec<&str> = topic.split('/').collect();
                if parts.len() >= 3 && parts[0] == "hlab" {
                    let b = parts[1].to_string();
                    let slot = match boxes.iter_mut().find(|(n, _, _, _)| n == &b) {
                        Some(s) => s,
                        None => {
                            boxes.push((b.clone(), String::new(), 0, Vec::new()));
                            boxes.last_mut().unwrap()
                        }
                    };
                    if parts[2] == "state" {
                        slot.1 = if payload.contains("\"online\"") { "online".into() } else { "offline".into() };
                        slot.2 = extract_ts(&payload).unwrap_or(0);
                    } else if parts.len() == 4 && !slot.3.contains(&parts[3].to_string()) {
                        slot.3.push(parts[3].to_string());
                    }
                }
            }
        }
    }
    if boxes.is_empty() {
        println!("no boxes on {}/+ (broker {}, filter hlab/+/state)", "hlab", cfg.broker);
        return 1;
    }
    boxes.sort_by(|a, b| a.0.cmp(&b.0));
    for (name, state, ts, mut groups) in boxes {
        groups.sort();
        let age = if ts > 0 {
            format!("{}s", epoch().saturating_sub(ts))
        } else {
            "unknown".to_string()
        };
        println!(
            "{} {} age={} groups={}",
            name,
            if state.is_empty() { "unknown" } else { &state },
            age,
            groups.join(",")
        );
    }
    0
}

fn cmd_pub(args: &[String]) -> i32 {
    if args.len() < 2 {
        eprintln!("usage: rhlab bus pub <topic> <payload>");
        return 2;
    }
    let cfg = match parse_config(&client_config_path()) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("rhlab bus pub: {}", e);
            return 1;
        }
    };
    let mut m = match Mqtt::open(&cfg.broker) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("rhlab bus pub: {}", e);
            return 1;
        }
    };
    let cid = format!("rhlab-pub-{}", std::process::id());
    if let Err(e) = m
        .connect(&cid, &cfg.user, &password(&cfg), None, 30)
        .and_then(|_| m.publish(&args[0], &args[1], false))
    {
        eprintln!("rhlab bus pub: {}", e);
        return 1;
    }
    0
}

fn cmd_init(args: &[String]) -> i32 {
    let path = args.first().map(PathBuf::from).unwrap_or_else(default_config_path);
    if path.exists() {
        println!("exists: {} (not overwritten)", path.display());
        return 0;
    }
    if let Some(d) = path.parent() {
        let _ = fs::create_dir_all(d);
    }
    // Generic auto-discovery, not host facts: generic infrastructure units
    // plus placeholder names for the common homelab roles. If a candidate is
    // installed on this box, the services group starts with it. Rename the
    // placeholders to your real unit names in the generated config; nothing
    // here knows a particular machine or a particular stack.
    let candidates = [
        "mosquitto", "docker", "containerd", "podman",
        "media-server", "file-sync", "photo-library", "home-automation",
    ];
    let found: Vec<&str> = candidates
        .iter()
        .copied()
        .filter(|u| {
            std::process::Command::new("systemctl")
                .args(["cat", &format!("{}.service", u)])
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false)
        })
        .collect();
    let text = if found.is_empty() {
        default_config_text()
    } else {
        default_config_text().replace("services =\n", &format!("services = {}\n", found.join(",")))
    };
    match fs::write(&path, text) {
        Ok(_) => {
            if !found.is_empty() {
                println!("discovered units: {}", found.join(","));
            }
            println!("wrote {}", path.display());
            println!("edit `broker` then: rhlab bus agent --config {}", path.display());
            0
        }
        Err(e) => {
            eprintln!("rhlab bus init: {}: {}", path.display(), e);
            1
        }
    }
}

fn cmd_agent(args: &[String]) -> i32 {
    let mut cfg_path = default_config_path();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--config" | "-c" => {
                i += 1;
                if let Some(p) = args.get(i) {
                    cfg_path = PathBuf::from(p);
                }
            }
            other => {
                eprintln!("rhlab bus agent: unknown argument {}", other);
                return 2;
            }
        }
        i += 1;
    }
    let cfg = match parse_config(&cfg_path) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("rhlab bus agent: {}", e);
            return 1;
        }
    };
    let mut a = Agent {
        cfg,
        mqtt: None,
        last: Vec::new(),
        state: Vec::new(),
        tick: 0,
        audit: Audit::new(PathBuf::new(), 4096, 1),
        recent: Vec::new(),
    };
    a.audit = Audit::from_config(&a.cfg);
    a.run()
}

fn infer_j(v: &str) -> J {
    if let Ok(i) = v.parse::<i64>() {
        return J::Int(i);
    }
    match v {
        "true" => J::Bool(true),
        "false" => J::Bool(false),
        _ => J::Str(v.to_string()),
    }
}

fn cmd_cmd(args: &[String]) -> i32 {
    let mut cfg_path = client_config_path();
    let mut caller = String::from("cli");
    let mut timeout = 10u64;
    let mut show_ack = false;
    let mut forced_id: Option<String> = None;
    let mut forced_ts: Option<i64> = None;
    let mut pos: Vec<String> = Vec::new();
    let mut kv: Vec<(String, J)> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--config" | "-c" => {
                i += 1;
                if let Some(p) = args.get(i) {
                    cfg_path = PathBuf::from(p);
                }
            }
            "--caller" => {
                i += 1;
                if let Some(c) = args.get(i) {
                    caller = c.clone();
                }
            }
            "--timeout" => {
                i += 1;
                timeout = args.get(i).and_then(|s| s.parse().ok()).unwrap_or(10);
            }
            "--show-ack" => show_ack = true,
            "--id" => {
                i += 1;
                forced_id = args.get(i).cloned();
            }
            "--ts" => {
                i += 1;
                forced_ts = args.get(i).and_then(|s| s.parse().ok());
            }
            s if s.starts_with("--") => {
                let k = s.trim_start_matches('-').to_string();
                i += 1;
                match args.get(i) {
                    Some(v) => kv.push((k, infer_j(v))),
                    None => {
                        eprintln!("rhlab bus cmd: --{} needs a value", k);
                        return 2;
                    }
                }
            }
            s => pos.push(s.to_string()),
        }
        i += 1;
    }
    if pos.len() < 2 {
        eprintln!("usage: rhlab bus cmd <box> <action> [--arg value ...] [--caller NAME] [--timeout S]");
        return 2;
    }
    let boxname = &pos[0];
    let action = &pos[1];
    let cfg = match parse_config(&cfg_path) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("rhlab bus cmd: {}", e);
            return 1;
        }
    };
    let id = forced_id.unwrap_or_else(|| format!("{}-{}", epoch(), std::process::id()));
    let reply_topic = format!("hlab/{}/reply/{}", boxname, id);
    let cmd_topic = format!("hlab/{}/cmd", boxname);
    let req = compact(&J::Obj(vec![
        ("v".into(), J::Int(1)),
        ("ts".into(), J::Int(forced_ts.unwrap_or(epoch() as i64))),
        ("id".into(), J::Str(id.clone())),
        ("action".into(), J::Str(action.clone())),
        ("args".into(), J::Obj(kv)),
        ("caller".into(), J::Str(caller)),
        ("reply_to".into(), J::Str(reply_topic.clone())),
    ]));
    let mut m = match Mqtt::open(&cfg.broker) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("rhlab bus cmd: {}", e);
            return 1;
        }
    };
    let cid = format!("rhlab-cmd-{}", std::process::id());
    if let Err(e) = m
        .connect(&cid, &cfg.user, &password(&cfg), None, 30)
        .and_then(|_| m.subscribe(&reply_topic))
        .and_then(|_| m.publish(&cmd_topic, &req, false))
    {
        eprintln!("rhlab bus cmd: {}", e);
        return 1;
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(timeout);
    let mut last_ping = std::time::Instant::now();
    loop {
        if std::time::Instant::now() > deadline {
            eprintln!("rhlab bus cmd: timeout after {}s waiting for reply on {}", timeout, reply_topic);
            return 1;
        }
        match m.read() {
            Ok(Some((typ, body))) => {
                if let Some((topic, payload)) = pretty(typ, &body) {
                    if topic != reply_topic {
                        continue;
                    }
                    let is_ack = crate::json::parse(&payload)
                        .ok()
                        .and_then(|v| v.get("ack").and_then(|x| x.as_bool()))
                        .unwrap_or(false);
                    if is_ack {
                        if show_ack {
                            eprintln!("ack {}", payload);
                        }
                        continue; // correlation ack; the final reply follows
                    }
                    println!("{}", payload);
                    let ok = crate::json::parse(&payload)
                        .ok()
                        .and_then(|v| v.get("ok").and_then(|x| x.as_bool()))
                        .unwrap_or(false);
                    return if ok { 0 } else { 1 };
                }
            }
            Ok(None) => {
                if last_ping.elapsed() > Duration::from_secs(20) {
                    if m.ping().is_err() {
                        eprintln!("rhlab bus cmd: broker connection lost");
                        return 1;
                    }
                    last_ping = std::time::Instant::now();
                }
            }
            Err(e) => {
                eprintln!("rhlab bus cmd: {}", e);
                return 1;
            }
        }
    }
}

/// Deterministic, broker-free checks: the validators that guard sysfs, and the
/// audit rotation ceiling. No hardware, no broker, no state outside TMPDIR.
fn cmd_selftest(args: &[String]) -> i32 {
    let mut live = false;
    let mut expect: Vec<String> = Vec::new();
    let mut max_age = 60u64;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--live" => live = true,
            "--expect" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    expect = v.split(',').map(|s| s.trim().to_lowercase()).filter(|s| !s.is_empty()).collect();
                }
            }
            "--max-age" => {
                i += 1;
                max_age = args.get(i).and_then(|s| s.parse().ok()).unwrap_or(60);
            }
            other => {
                eprintln!("rhlab bus selftest: unknown argument {}", other);
                return 2;
            }
        }
        i += 1;
    }
    let mut results: Vec<(String, bool, String)> = Vec::new();
    let mut tc = Config {
        broker: String::new(),
        boxname: "selftest".into(),
        interval_ms: 2000,
        heartbeat: 6,
        services_interval: 5,
        storage: "auto".into(),
        user: String::new(),
        password_file: String::new(),
        services: Vec::new(),
        allow_writes: false,
        actions: Vec::new(),
        power_cap_min_w: None,
        power_cap_max_w: None,
        audit_max_bytes: 4096,
        audit_keep: 2,
        request_max_age_s: 30,
        state_dir: String::new(),
        path: PathBuf::new(),
    };
    let p_unconfigured = |v: J| {
        v_power_cap(
            &tc,
            &J::Obj(vec![("watts".into(), v)]),
        )
    };
    results.push((
        "power-cap without configured bounds refused".into(),
        matches!(&p_unconfigured(J::Int(150)), Err(e) if e.code == "not-allowed"),
        String::new(),
    ));
    tc.power_cap_min_w = Some(120);
    tc.power_cap_max_w = Some(240);
    let p = |v: J| {
        v_power_cap(
            &tc,
            &J::Obj(vec![("watts".into(), v)]),
        )
    };
    results.push(("power-cap configured minimum accepted".into(), p(J::Int(120)).is_ok(), String::new()));
    results.push(("power-cap configured middle accepted".into(), p(J::Int(180)).is_ok(), String::new()));
    results.push(("power-cap configured maximum accepted".into(), p(J::Int(240)).is_ok(), String::new()));
    for (name, v) in [("119", J::Int(119)), ("241", J::Int(241))] {
        let e = p(v);
        results.push((format!("power-cap {} refused", name), matches!(&e, Err(e) if e.code == "out-of-range"), String::new()));
    }
    for (name, v) in [("string", J::Str("180".into())), ("float", J::Float(180.5))] {
        let e = p(v);
        results.push((format!("power-cap {} arg refused", name), matches!(&e, Err(e) if e.code == "bad-args"), String::new()));
    }
    let fan = |v: J| v_fan_mode(&J::Obj(vec![("mode".into(), v)]));
    results.push(("fan-mode auto accepted".into(), matches!(fan(J::Str("auto".into())), Ok(("auto", _))), String::new()));
    results.push(("fan-mode manual accepted".into(), matches!(fan(J::Str("manual".into())), Ok(("manual", _))), String::new()));
    results.push(("fan-mode turbo refused".into(), matches!(fan(J::Str("turbo".into())), Err(e) if e.code == "bad-args"), String::new()));
    results.push(("fan-mode int refused".into(), matches!(fan(J::Int(1)), Err(e) if e.code == "bad-args"), String::new()));
    results.push(("id rejects slash".into(), !valid_id("a/b"), String::new()));
    results.push(("id accepts uuid".into(), valid_id("3f2a-1b_2:0"), String::new()));

    // Config parser edge cases for the write bounds.
    let cfg_path = Path::new("selftest.conf");
    let base = "broker = 127.0.0.1:1883\n";
    results.push((
        "config accepts explicit power bounds".into(),
        parse_config_text(
            cfg_path,
            &format!("{}power_cap_min_w = 120\npower_cap_max_w = 240\n", base),
        )
        .is_ok(),
        String::new(),
    ));
    results.push((
        "config rejects one-sided power bounds".into(),
        parse_config_text(cfg_path, &format!("{}power_cap_min_w = 120\n", base)).is_err(),
        String::new(),
    ));
    results.push((
        "config rejects inverted power bounds".into(),
        parse_config_text(
            cfg_path,
            &format!("{}power_cap_min_w = 240\npower_cap_max_w = 120\n", base),
        )
        .is_err(),
        String::new(),
    ));
    results.push((
        "config rejects power-cap without bounds".into(),
        parse_config_text(
            cfg_path,
            &format!("{}allow_writes = true\nactions = power-cap\n", base),
        )
        .is_err(),
        String::new(),
    ));

    // The charter switch: writes need allow_writes AND the named action.
    results.push((
        "writes off refuses".into(),
        matches!(require_action(&tc, "power-cap"), Err(e) if e.code == "not-allowed"),
        String::new(),
    ));
    tc.allow_writes = true;
    tc.actions = vec!["power-cap".into()];
    results.push(("listed action allowed".into(), require_action(&tc, "power-cap").is_ok(), String::new()));
    results.push((
        "unlisted action refuses".into(),
        matches!(require_action(&tc, "fan-mode"), Err(e) if e.code == "not-allowed"),
        String::new(),
    ));

    // Rotation: force many lines through a 4 KiB cap, then assert the whole
    // directory is under the ceiling and the oldest generation exists.
    let base = std::env::var("TMPDIR").unwrap_or_else(|_| "/tmp".into());
    let dir = PathBuf::from(base).join(format!("rhlab-selftest-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let a = Audit::new(dir.clone(), 4096, 2);
    for i in 0..400 {
        a.append(&format!(
            "{{\"ts\":{},\"id\":\"selftest-{}\",\"action\":\"power-cap\",\"args\":{{\"watts\":174}},\"ok\":false,\"error\":\"not-allowed\",\"pad\":\"{}\"}}",
            epoch(),
            i,
            "x".repeat(40)
        ));
    }
    let mut total = 0u64;
    let mut files = 0;
    if let Ok(rd) = fs::read_dir(&dir) {
        for e in rd.flatten() {
            if e.file_name().to_string_lossy().starts_with("audit.jsonl") {
                files += 1;
                total += e.metadata().map(|m| m.len()).unwrap_or(0);
            }
        }
    }
    results.push((
        "audit rotation within ceiling".into(),
        total <= a.ceiling() && files == 2 && dir.join("audit.jsonl.1").exists(),
        format!("{} bytes over {} files (ceiling {})", total, files, a.ceiling()),
    ));
    let _ = fs::remove_dir_all(&dir);

    // --live: one broker round trip. Every expected box must have a retained
    // `online` state fresher than --max-age. Nothing is written; no telemetry
    // is stored beyond this stack frame.
    if live {
        let cfg = match parse_config(&client_config_path()) {
            Ok(c) => c,
            Err(e) => {
                println!("FAIL  live: config {}", e);
                return 1;
            }
        };
        let mut seen: Vec<(String, String, u64)> = Vec::new();
        match reader(&cfg, "hlab/+/state") {
            Err(e) => eprintln!("rhlab bus selftest: live: {}", e),
            Ok(mut m) => {
                let deadline = std::time::Instant::now() + Duration::from_millis(2500);
                while std::time::Instant::now() < deadline {
                    if let Ok(Some((typ, body))) = m.read() {
                        if let Some((topic, payload)) = pretty(typ, &body) {
                            let parts: Vec<&str> = topic.split('/').collect();
                            if parts.len() == 3 && parts[0] == "hlab" && parts[2] == "state" {
                                let b = parts[1].to_string();
                                if !seen.iter().any(|(n, _, _)| n == &b) {
                                    let st = if payload.contains("\"online\"") { "online" } else { "offline" };
                                    seen.push((b, st.to_string(), extract_ts(&payload).unwrap_or(0)));
                                }
                            }
                        }
                    }
                }
            }
        }
        if expect.is_empty() {
            if seen.is_empty() {
                results.push(("live: any box on the bus".into(), false, "no retained state".into()));
            }
            for (b, st, ts) in &seen {
                let age = epoch().saturating_sub(*ts);
                results.push((
                    format!("live: {} online", b),
                    st == "online" && *ts > 0 && age <= max_age,
                    format!("state={} age={}s", st, age),
                ));
            }
        } else {
            for b in &expect {
                let hit = seen.iter().find(|(n, _, _)| n == b);
                let (ok, detail) = match hit {
                    Some((_, st, ts)) => {
                        let age = epoch().saturating_sub(*ts);
                        (st == "online" && *ts > 0 && age <= max_age, format!("state={} age={}s", st, age))
                    }
                    None => (false, "absent".to_string()),
                };
                results.push((format!("live: {} online", b), ok, detail));
            }
        }
    }

    let mut fails = 0;
    for (name, ok, detail) in results {
        if ok {
            println!("PASS  {}", name);
        } else {
            fails += 1;
            println!("FAIL  {} {}", name, detail);
        }
    }
    println!("{} checks, {} failed", if fails == 0 { "all" } else { "some" }, fails);
    if fails == 0 {
        0
    } else {
        1
    }
}

// ------------------------------------------------------------------ entry

pub fn run(args: &[String]) -> i32 {
    if args.is_empty() {
        println!("{}", DOC);
        return 0;
    }
    match args[0].as_str() {
        "init" => cmd_init(&args[1..]),
        "agent" => cmd_agent(&args[1..]),
        "watch" => cmd_watch(&args[1..]),
        "status" => cmd_status(&args[1..]),
        "cmd" => cmd_cmd(&args[1..]),
        "selftest" => cmd_selftest(&args[1..]),
        "pub" => cmd_pub(&args[1..]),
        "-h" | "--help" | "help" => {
            println!("{}", DOC);
            0
        }
        other => {
            eprintln!("rhlab bus: unknown action '{}' (init|agent|watch|status|cmd|selftest|pub)", other);
            2
        }
    }
}

const DOC: &str = "hlab bus — MQTT telemetry channel and bounded command path.

  rhlab bus init [path]        write a generic agent config (never overwrites)
  rhlab bus agent [--config P] publish retained telemetry + presence; serve
                               allowlisted commands if allow_writes = true
  rhlab bus watch [--config P] [--duration S] [filter]
                               print every published message (default hlab/+/+)
  rhlab bus status [--config P] [--wait MS]
                               one line per box seen: state, age, groups
  rhlab bus cmd <box> <action> [--arg value ...] [--caller NAME] [--timeout S]
                               send one command, print the correlated reply
  rhlab bus selftest [--live [--expect a,b] [--max-age S]]
                               validator + audit-ceiling checks; --live adds a
                               broker round trip: each named box must be online
  rhlab bus pub <topic> <msg>  raw debug publish (not retained)

Config keys: broker, box, interval_ms, heartbeat, services_interval, storage, user,
password_file, services, allow_writes, actions, power_cap_min_w,
power_cap_max_w, audit_max_bytes, audit_keep, request_max_age_s, state_dir.
Credentials: env HLA_BUS_USER / HLA_BUS_PASS, else password_file (0600).
Topics: hlab/<box>/state, hlab/<box>/telemetry/<group>, hlab/<box>/cmd,
hlab/<box>/reply/<id>. Actions: power-cap (integer watts inside the configured
power_cap_min_w..power_cap_max_w range and the hardware range), fan-mode
(mode auto|manual). Off-list refuses with a named error.";
