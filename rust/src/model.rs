//! Pure state machines and line parsers.
//!
//! Every line-oriented tool output is walked field by field through an explicit
//! enum state; a short or malformed line terminates in a *named* state instead
//! of a silent partial parse. No allocation per line: the parser borrows the
//! captured output and fills caller-owned slots.

use crate::json::J;

// ---------------------------------------------------------------- tokenizer

#[inline]
fn is_ws(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c)
}

/// Whitespace tokenizer with a `rest()` for "everything from here on",
/// position-tracked so no Vec<&str> is allocated per line.
pub struct Fields<'a> {
    s: &'a str,
    b: &'a [u8],
    i: usize,
}

impl<'a> Fields<'a> {
    pub fn new(s: &'a str) -> Fields<'a> {
        Fields { s, b: s.as_bytes(), i: 0 }
    }
    fn skip_ws(&mut self) {
        while self.i < self.b.len() && is_ws(self.b[self.i]) {
            self.i += 1;
        }
    }
    pub fn next(&mut self) -> Option<&'a str> {
        self.skip_ws();
        if self.i >= self.b.len() {
            return None;
        }
        let start = self.i;
        while self.i < self.b.len() && !is_ws(self.b[self.i]) {
            self.i += 1;
        }
        Some(&self.s[start..self.i])
    }
    /// Remainder of the line from the next token on (leading ws skipped).
    pub fn rest(&mut self) -> &'a str {
        self.skip_ws();
        &self.s[self.i..]
    }
}

/// Python's `" ".join(fields[i:])`: the token just consumed plus what follows.
#[inline]
fn join_tail(first: &str, rest: &str) -> String {
    let head = first.trim_end();
    let tail = rest.trim();
    if tail.is_empty() {
        head.to_string()
    } else {
        format!("{} {}", head, tail)
    }
}

// ---------------------------------------------------------------- ss -tlnp

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SsField {
    State,
    RecvQ,
    SendQ,
    Local,
    PeerAddrs,
    Process,
}

fn ss_advance(p: SsField) -> Option<SsField> {
    match p {
        SsField::State => Some(SsField::RecvQ),
        SsField::RecvQ => Some(SsField::SendQ),
        SsField::SendQ => Some(SsField::Local),
        SsField::Local => Some(SsField::PeerAddrs),
        SsField::PeerAddrs => Some(SsField::Process),
        SsField::Process => None,
    }
}

#[derive(Debug)]
pub enum SsOwner<'a> {
    Attributed { process: &'a str, pid: i64 },
    Hidden,
}

#[derive(Debug)]
pub enum SsSkip {
    Blank,
    NotListening,
    Truncated(SsField),
    LocalWithoutPort,
    PortNotNumeric,
}

#[derive(Debug)]
pub enum SsLine<'a> {
    Listener {
        port: i64,
        owner: SsOwner<'a>,
        bind: String,
    },
    Skip(SsSkip),
}

/// `users:(("name",pid=123` — the only attribution ss gives without root.
fn ss_owner(tail: &str) -> SsOwner<'_> {
    let idx = match tail.find("users:((") {
        Some(i) => i + 8,
        None => return SsOwner::Hidden,
    };
    let rest = match tail[idx..].strip_prefix('"') {
        Some(r) => r,
        None => return SsOwner::Hidden, // no opening quote: no attribution
    };
    let q = match rest.find('"') {
        Some(q) if q > 0 => q, // [^"]+ needs at least one char
        _ => return SsOwner::Hidden,
    };
    let process = &rest[..q];
    let after = &rest[q + 1..];
    let pid_part = match after.strip_prefix(",pid=") {
        Some(p) => p,
        None => return SsOwner::Hidden,
    };
    let digits = pid_part
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(pid_part.len());
    if digits == 0 {
        return SsOwner::Hidden;
    }
    match pid_part[..digits].parse::<i64>() {
        Ok(pid) => SsOwner::Attributed { process, pid },
        Err(_) => SsOwner::Hidden,
    }
}

pub fn parse_ss_line(line: &str) -> SsLine<'_> {
    let mut f = Fields::new(line);
    let mut state_tok: &str = "";
    let mut local: &str = "";
    let mut tail: Option<&str> = None;
    let mut pos = SsField::State;
    loop {
        // one field per step; the field's meaning is the state it is read in
        match pos {
            SsField::State => match f.next() {
                Some(t) => state_tok = t,
                None => return SsLine::Skip(SsSkip::Blank),
            },
            SsField::RecvQ | SsField::SendQ | SsField::PeerAddrs => {
                if f.next().is_none() {
                    return SsLine::Skip(SsSkip::Truncated(pos));
                }
            }
            SsField::Local => match f.next() {
                Some(t) => local = t,
                None => return SsLine::Skip(SsSkip::Truncated(pos)),
            },
            SsField::Process => {
                // everything from here on is the `users:((...))` tail
                tail = Some(f.rest());
                break;
            }
        }
        pos = match ss_advance(pos) {
            Some(next) => next,
            None => break,
        };
    }
    if state_tok != "LISTEN" {
        return SsLine::Skip(SsSkip::NotListening);
    }
    let (addr, port_s) = match local.rsplit_once(':') {
        Some(p) => p,
        None => return SsLine::Skip(SsSkip::LocalWithoutPort),
    };
    let port = match port_s.parse::<i64>() {
        Ok(p) => p,
        Err(_) => return SsLine::Skip(SsSkip::PortNotNumeric),
    };
    SsLine::Listener {
        port,
        owner: ss_owner(tail.unwrap_or("")),
        bind: addr.replace("%tailscale0", "@tailscale0"),
    }
}

// ---------------------------------------------------------------- journalctl

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LogField {
    Timestamp,
    Hostname,
    Ident,
    Message,
}

#[derive(Debug)]
pub enum LogLine<'a> {
    Entry {
        ts: &'a str,
        ident: &'a str,
        pid: Option<i64>,
        msg: &'a str,
    },
    Blank,
    Truncated(LogField),
    NoIdentTerminator,
}

#[inline]
fn ident_byte(c: u8) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, b'_' | b'.' | b'@' | b'-')
}

/// `^(\S+)\s+\S+\s+([\w.@-]+?)(?:\[(\d+)\])?:\s?(.*)$` as an explicit walk:
/// timestamp -> hostname -> ident (+ optional [pid]) -> `:` -> message.
pub fn parse_log_line(line: &str) -> LogLine<'_> {
    if line.is_empty() {
        return LogLine::Blank;
    }
    let b = line.as_bytes();
    // timestamp: first run of non-whitespace
    let mut i = 0usize;
    while i < b.len() && !is_ws(b[i]) {
        i += 1;
    }
    if i == 0 {
        return LogLine::Truncated(LogField::Timestamp);
    }
    let ts = &line[..i];
    // separator
    let sep = i;
    while i < b.len() && is_ws(b[i]) {
        i += 1;
    }
    if i == sep {
        return LogLine::Truncated(LogField::Hostname);
    }
    // hostname: one non-whitespace run
    let host_start = i;
    while i < b.len() && !is_ws(b[i]) {
        i += 1;
    }
    if i == host_start {
        return LogLine::Truncated(LogField::Hostname);
    }
    let sep2 = i;
    while i < b.len() && is_ws(b[i]) {
        i += 1;
    }
    if i == sep2 {
        return LogLine::Truncated(LogField::Ident);
    }
    // ident: shortest [\w.@-]+ such that `\[digits\]` or `:` follows
    let ident_start = i;
    let mut end = i;
    while end < b.len() && ident_byte(b[end]) {
        end += 1;
        if end < b.len() && b[end] == b'[' {
            // try the optional [pid] group
            let mut q = end + 1;
            while q < b.len() && b[q].is_ascii_digit() {
                q += 1;
            }
            if q > end + 1 && q < b.len() && b[q] == b']' && q + 1 < b.len() && b[q + 1] == b':' {
                let pid = line[end + 1..q].parse::<i64>().ok();
                return finish_log(line, ts, &line[ident_start..end], pid, q + 2);
            }
        }
        if end < b.len() && b[end] == b':' {
            return finish_log(line, ts, &line[ident_start..end], None, end + 1);
        }
    }
    LogLine::NoIdentTerminator
}

fn finish_log<'a>(line: &'a str, ts: &'a str, ident: &'a str, pid: Option<i64>, after_colon: usize) -> LogLine<'a> {
    let b = line.as_bytes();
    let mut m = after_colon;
    if m < b.len() && is_ws(b[m]) {
        m += 1; // `\s?`
    }
    LogLine::Entry {
        ts,
        ident,
        pid,
        msg: &line[m.min(line.len())..],
    }
}

// ---------------------------------------------------------------- ps rows

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PsField {
    Pid,
    Pcpu,
    Rss,
    Etime,
    Comm,
}

#[derive(Debug)]
pub struct PsProc {
    pub pid: i64,
    pub pcpu: f64,
    pub rss_bytes: i64,
    pub etime: String,
    pub comm: String,
}

#[derive(Debug)]
pub enum PsRow {
    Proc(PsProc),
    Header,
    Truncated(PsField),
    BadPid,
    BadPcpu,
    BadRss,
}

pub fn parse_ps_line(line: &str) -> PsRow {
    let mut f = Fields::new(line);
    let pid_s = match f.next() {
        Some(t) => t,
        None => return PsRow::Truncated(PsField::Pid),
    };
    let pcpu_s = match f.next() {
        Some(t) => t,
        None => return PsRow::Truncated(PsField::Pcpu),
    };
    let rss_s = match f.next() {
        Some(t) => t,
        None => return PsRow::Truncated(PsField::Rss),
    };
    let etime = match f.next() {
        Some(t) => t,
        None => return PsRow::Truncated(PsField::Etime),
    };
    let comm = match f.next() {
        Some(first) => join_tail(first, f.rest()),
        None => return PsRow::Truncated(PsField::Comm),
    };
    let pid = match pid_s.parse::<i64>() {
        Ok(v) => v,
        Err(_) => return PsRow::BadPid,
    };
    let pcpu = match pcpu_s.parse::<f64>() {
        Ok(v) => v,
        Err(_) => return PsRow::BadPcpu,
    };
    let rss = match rss_s.parse::<i64>() {
        Ok(v) => v,
        Err(_) => return PsRow::BadRss,
    };
    PsRow::Proc(PsProc {
        pid,
        pcpu,
        rss_bytes: rss * 1024,
        etime: etime.to_string(),
        comm: comm.to_string(),
    })
}

// ---------------------------------------------------------------- nvidia-smi

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum GpuField {
    Name,
    Used,
    Total,
    Util,
    Temp,
}

#[derive(Debug)]
pub struct GpuSample {
    pub name: String,
    pub vram_used_mib: i64,
    pub vram_total_mib: i64,
    pub util_pct: i64,
    pub temp_c: i64,
}

#[derive(Debug)]
pub enum GpuRow {
    Sample(GpuSample),
    Empty,
    Truncated(GpuField),
    BadNumber(GpuField),
}

pub fn parse_gpu_line(line: &str) -> GpuRow {
    let t = line.trim();
    if t.is_empty() {
        return GpuRow::Empty;
    }
    let mut it = t.split(',').map(|p| p.trim());
    let name = match it.next() {
        Some(v) => v,
        None => return GpuRow::Truncated(GpuField::Name),
    };
    let used = match it.next() {
        Some(v) => v,
        None => return GpuRow::Truncated(GpuField::Used),
    };
    let total = match it.next() {
        Some(v) => v,
        None => return GpuRow::Truncated(GpuField::Total),
    };
    let util = match it.next() {
        Some(v) => v,
        None => return GpuRow::Truncated(GpuField::Util),
    };
    let temp = match it.next() {
        Some(v) => v,
        None => return GpuRow::Truncated(GpuField::Temp),
    };
    let n_used = match used.parse::<i64>() {
        Ok(v) => v,
        Err(_) => return GpuRow::BadNumber(GpuField::Used),
    };
    let n_total = match total.parse::<i64>() {
        Ok(v) => v,
        Err(_) => return GpuRow::BadNumber(GpuField::Total),
    };
    let n_util = match util.parse::<i64>() {
        Ok(v) => v,
        Err(_) => return GpuRow::BadNumber(GpuField::Util),
    };
    let n_temp = match temp.parse::<i64>() {
        Ok(v) => v,
        Err(_) => return GpuRow::BadNumber(GpuField::Temp),
    };
    GpuRow::Sample(GpuSample {
        name: name.to_string(),
        vram_used_mib: n_used,
        vram_total_mib: n_total,
        util_pct: n_util,
        temp_c: n_temp,
    })
}

// ---------------------------------------------------------------- df

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DfField {
    Device,
    Size,
    Used,
    Avail,
    UsePct,
    Mount,
}

#[derive(Debug)]
pub struct MountRow {
    pub device: String,
    pub size: String,
    pub used: String,
    pub avail: String,
    pub use_pct: String,
    pub mount: String,
}

#[derive(Debug)]
pub enum DfRow {
    Mount(MountRow),
    Header,
    Truncated(DfField),
}

pub fn parse_df_line(line: &str) -> DfRow {
    let mut f = Fields::new(line);
    let device = match f.next() {
        Some(t) => t,
        None => return DfRow::Truncated(DfField::Device),
    };
    let size = match f.next() {
        Some(t) => t,
        None => return DfRow::Truncated(DfField::Size),
    };
    let used = match f.next() {
        Some(t) => t,
        None => return DfRow::Truncated(DfField::Used),
    };
    let avail = match f.next() {
        Some(t) => t,
        None => return DfRow::Truncated(DfField::Avail),
    };
    let use_pct = match f.next() {
        Some(t) => t,
        None => return DfRow::Truncated(DfField::UsePct),
    };
    let mount = match f.next() {
        Some(first) => join_tail(first, f.rest()),
        None => return DfRow::Truncated(DfField::Mount),
    };
    DfRow::Mount(MountRow {
        device: device.to_string(),
        size: size.to_string(),
        used: used.to_string(),
        avail: avail.to_string(),
        use_pct: use_pct.to_string(),
        mount: mount.to_string(),
    })
}

// ---------------------------------------------------------------- lsblk

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LsblkKey {
    Name,
    Size,
    Type,
    Mountpoint,
    Other,
}

pub fn lsblk_key(k: &str) -> LsblkKey {
    match k {
        "NAME" => LsblkKey::Name,
        "SIZE" => LsblkKey::Size,
        "TYPE" => LsblkKey::Type,
        "MOUNTPOINT" => LsblkKey::Mountpoint,
        _ => LsblkKey::Other,
    }
}

#[derive(Debug)]
pub struct BlkDev {
    pub name: String,
    pub size: String,
    pub kind: String,
    pub mount: String,
}

#[derive(Debug)]
pub enum LsblkRow {
    Dev(BlkDev),
    NoFields,
}

/// `lsblk -P` prints `KEY="value"` tokens separated by single spaces.
pub fn parse_lsblk_line(line: &str) -> LsblkRow {
    let mut name = String::new();
    let mut size = String::new();
    let mut kind = String::new();
    let mut mount = String::new();
    let mut any = false;
    for tok in line.split(' ') {
        let (k, v) = match tok.split_once('=') {
            Some(kv) => kv,
            None => continue,
        };
        any = true;
        let val = v.trim_matches('"');
        match lsblk_key(k) {
            LsblkKey::Name => {
                name.clear();
                name.push_str(val);
            }
            LsblkKey::Size => {
                size.clear();
                size.push_str(val);
            }
            LsblkKey::Type => {
                kind.clear();
                kind.push_str(val);
            }
            LsblkKey::Mountpoint => {
                mount.clear();
                mount.push_str(val);
            }
            LsblkKey::Other => {}
        }
    }
    if !any {
        return LsblkRow::NoFields;
    }
    LsblkRow::Dev(BlkDev { name, size, kind, mount })
}

// ---------------------------------------------------------------- tailscale

#[derive(Debug)]
pub enum Peer {
    Named {
        name: String,
        online: bool,
        os: String,
        ip: String,
    },
    /// inline ingress / service nodes carry no DNSName: `tailscale status`
    /// hides them too, so they are a distinct state rather than a peer.
    InlineIngress,
}

pub fn parse_peer(p: &J) -> Peer {
    let dns = match p.get("DNSName").and_then(|v| v.as_str()) {
        Some(s) if !s.is_empty() => s,
        _ => return Peer::InlineIngress,
    };
    let name = dns.split('.').next().unwrap_or("").to_string();
    let online = p.get("Online").map(|v| v.truthy()).unwrap_or(false);
    let os = match p.get("OS").and_then(|v| v.as_str()) {
        Some(s) if !s.is_empty() => s.to_string(),
        _ => "-".to_string(),
    };
    let mut ip = "-".to_string();
    if let Some(J::Arr(ips)) = p.get("TailscaleIPs") {
        for cand in ips {
            if let Some(s) = cand.as_str() {
                if !s.contains(':') {
                    ip = s.to_string();
                    break;
                }
            }
        }
    }
    Peer::Named { name, online, os, ip }
}

// ---------------------------------------------------------------- units

/// systemd's active state as a closed set; anything else is carried verbatim.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum UnitState {
    Active,
    Inactive,
    Failed,
    Activating,
    Deactivating,
    Reloading,
    Maintenance,
    Other(String),
}

pub fn unit_state(s: &str) -> UnitState {
    match s {
        "active" => UnitState::Active,
        "inactive" => UnitState::Inactive,
        "failed" => UnitState::Failed,
        "activating" => UnitState::Activating,
        "deactivating" => UnitState::Deactivating,
        "reloading" => UnitState::Reloading,
        "maintenance" => UnitState::Maintenance,
        other => UnitState::Other(other.to_string()),
    }
}

impl UnitState {
    pub fn as_str(&self) -> &str {
        match self {
            UnitState::Active => "active",
            UnitState::Inactive => "inactive",
            UnitState::Failed => "failed",
            UnitState::Activating => "activating",
            UnitState::Deactivating => "deactivating",
            UnitState::Reloading => "reloading",
            UnitState::Maintenance => "maintenance",
            UnitState::Other(s) => s.as_str(),
        }
    }
    pub fn is_active(&self) -> bool {
        match self {
            UnitState::Active => true,
            UnitState::Inactive
            | UnitState::Failed
            | UnitState::Activating
            | UnitState::Deactivating
            | UnitState::Reloading
            | UnitState::Maintenance
            | UnitState::Other(_) => false,
        }
    }
    pub fn is_failed(&self) -> bool {
        match self {
            UnitState::Failed => true,
            UnitState::Active
            | UnitState::Inactive
            | UnitState::Activating
            | UnitState::Deactivating
            | UnitState::Reloading
            | UnitState::Maintenance
            | UnitState::Other(_) => false,
        }
    }
}

/// One `systemctl list-units` row.
#[derive(Debug)]
pub enum UnitRow {
    Service {
        unit: String,
        load: String,
        active: UnitState,
        sub: String,
        description: String,
    },
    Header,
    NotService,
    TooFewFields,
}

pub fn parse_unit_line(line: &str) -> UnitRow {
    // strip() then lstrip("●*") then strip()
    let t = line.trim();
    let t = t.trim_start_matches(|c| c == '●' || c == '*').trim();
    if t.is_empty() {
        return UnitRow::Header;
    }
    if t.starts_with("UNIT ") || t.starts_with("0 loaded") || t.starts_with("Legend:") {
        return UnitRow::Header;
    }
    let mut f = Fields::new(t);
    let unit = match f.next() {
        Some(v) => v,
        None => return UnitRow::TooFewFields,
    };
    let load = match f.next() {
        Some(v) => v,
        None => return UnitRow::TooFewFields,
    };
    let active = match f.next() {
        Some(v) => v,
        None => return UnitRow::TooFewFields,
    };
    let sub = match f.next() {
        Some(v) => v,
        None => return UnitRow::TooFewFields,
    };
    if !unit.ends_with(".service") {
        return UnitRow::NotService;
    }
    let description = match f.next() {
        Some(first) => join_tail(first, f.rest()),
        None => String::new(),
    };
    UnitRow::Service {
        unit: unit.to_string(),
        load: load.to_string(),
        active: unit_state(active),
        sub: sub.to_string(),
        description: description.to_string(),
    }
}

// ---------------------------------------------------------------- tools

/// Last-use evidence: the idle stopper's stamp file wins, the unit's own
/// ActiveEnterTimestamp is the fallback for a running tool, else unknown.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum LastUse {
    Stamp { age_s: i64 },
    UnitStart { age_s: i64 },
    Unknown,
}

impl LastUse {
    pub fn age_s(&self) -> Option<i64> {
        match self {
            LastUse::Stamp { age_s } => Some(*age_s),
            LastUse::UnitStart { age_s } => Some(*age_s),
            LastUse::Unknown => None,
        }
    }
    pub fn source(&self) -> Option<&'static str> {
        match self {
            LastUse::Stamp { .. } => Some("stamp"),
            LastUse::UnitStart { .. } => Some("unit_start"),
            LastUse::Unknown => None,
        }
    }
}

#[derive(Debug)]
pub enum Vram {
    Single { pid: i64, mib: i64 },
    Summed { mib: i64, pids: usize },
    Unattributed { note: String },
}

#[derive(Debug)]
pub enum ToolActivity {
    Active {
        stop_in_s: Option<i64>,
        pids: Vec<i64>,
        vram: Vram,
    },
    Idle,
}

#[derive(Debug)]
pub enum ToolHealth {
    Ok { latency_ms: f64 },
    Down { error: String },
}

impl ToolHealth {
    pub fn is_ok(&self) -> bool {
        match self {
            ToolHealth::Ok { .. } => true,
            ToolHealth::Down { .. } => false,
        }
    }
}
