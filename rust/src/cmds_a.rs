//! status, services, gpu, disks, docker, models, web, net
//!
//! I/O at the edges: each collector shells out / reads /proc, then hands the
//! captured text to the pure parsers in `model`, and builds its JSON from the
//! resulting states. Aggregates (`all_up`, `all_active`) are derived from the
//! same per-item states that are printed, never recomputed separately.

use std::cmp::Ordering;

use crate::http::{self, Health};
use crate::json::{obj, J};
use crate::model::{self, GpuRow, LsblkRow, Peer};
use crate::util::{self, fmt_dur, need, py_round, run, Fail, R};


#[derive(Clone, Copy)]
enum Payload {
    /// health document must say status UP
    StatusUp,
    /// endpoint must return a JSON array
    JsonList,
    /// credential-free public info carries name + version
    PublicInfo,
    RootPage,
}

fn payload_for(kind: &str) -> Payload {
    match kind {
        "status-up" => Payload::StatusUp,
        "json-list" => Payload::JsonList,
        "public-info" => Payload::PublicInfo,
        _ => Payload::RootPage,
    }
}

pub fn str_of(v: Option<&J>) -> String {
    match v {
        Some(J::Str(s)) => s.clone(),
        Some(J::Int(i)) => i.to_string(),
        Some(J::Float(f)) => crate::json::fmt_f64(*f),
        Some(J::Bool(b)) => (if *b { "True" } else { "False" }).to_string(),
        Some(J::Arr(_)) | Some(J::Obj(_)) => "None".to_string(),
        Some(J::Null) | None => "None".to_string(),
    }
}

// Collapse a value from a collected doc the way the reference's renderers do
// (int()/float() of a missing or non-numeric field is 0). Spelled out over
// every J variant so a new one cannot be absorbed silently.
fn int_of(v: Option<&J>) -> i64 {
    match v {
        Some(J::Int(i)) => *i,
        Some(J::Float(f)) => *f as i64,
        Some(J::Null) | Some(J::Bool(_)) | Some(J::Str(_)) | Some(J::Arr(_)) | Some(J::Obj(_)) | None => 0,
    }
}

fn float_of(v: Option<&J>) -> f64 {
    match v {
        Some(J::Float(f)) => *f,
        Some(J::Int(i)) => *i as f64,
        Some(J::Null) | Some(J::Bool(_)) | Some(J::Str(_)) | Some(J::Arr(_)) | Some(J::Obj(_)) | None => 0.0,
    }
}

// ---------------------------------------------------------------- status

fn read_meminfo() -> Vec<(String, i64)> {
    let mut v = Vec::with_capacity(64);
    if let Ok(txt) = std::fs::read_to_string("/proc/meminfo") {
        for line in txt.lines() {
            let (k, rest) = match line.split_once(':') {
                Some(p) => p,
                None => continue,
            };
            let first = rest.split_whitespace().next().unwrap_or("0");
            let n: i64 = first.parse().unwrap_or(0);
            v.push((k.to_string(), n * 1024)); // kB -> bytes
        }
    }
    v
}

fn mem_get(mem: &[(String, i64)], key: &str) -> Option<i64> {
    mem.iter().find(|(k, _)| k == key).map(|(_, v)| *v)
}

fn read_loadavg() -> (f64, f64, f64) {
    let txt = std::fs::read_to_string("/proc/loadavg").unwrap_or_default();
    let mut it = txt.split_whitespace();
    let a = it.next().and_then(|x| x.parse::<f64>().ok()).unwrap_or(0.0);
    let b = it.next().and_then(|x| x.parse::<f64>().ok()).unwrap_or(0.0);
    let c = it.next().and_then(|x| x.parse::<f64>().ok()).unwrap_or(0.0);
    (a, b, c)
}

/// gpu state -> JSON, or the failure the Python's Fail would carry.
pub fn gpu_data() -> R<J> {
    if !util::which("nvidia-smi") {
        return Err(Fail("nvidia-smi not found".to_string()));
    }
    let out = need(
        &[
            "nvidia-smi",
            "--query-gpu=name,memory.used,memory.total,utilization.gpu,temperature.gpu",
            "--format=csv,noheader,nounits",
        ],
        5.0,
    )?;
    let trimmed = out.trim();
    let line = if trimmed.is_empty() { "" } else { trimmed.lines().next().unwrap_or("") };
    match model::parse_gpu_line(line) {
        GpuRow::Sample(g) => Ok(obj(vec![
            ("name", J::from(g.name.as_str())),
            ("vram_used_mib", J::from(g.vram_used_mib)),
            ("vram_total_mib", J::from(g.vram_total_mib)),
            ("util_pct", J::from(g.util_pct)),
            ("temp_c", J::from(g.temp_c)),
        ])),
        GpuRow::Empty => Err(Fail(format!("unexpected nvidia-smi output: '{}'", line))),
        GpuRow::Truncated(_) => Err(Fail(format!("unexpected nvidia-smi output: '{}'", line))),
        GpuRow::BadNumber(_) => Err(Fail(format!("unexpected nvidia-smi output: '{}'", line))),
    }
}

pub fn cmd_status() -> R<J> {
    let up_raw = std::fs::read_to_string("/proc/uptime").map_err(|e| Fail(e.to_string()))?;
    let up_s: f64 = up_raw
        .split_whitespace()
        .next()
        .and_then(|x| x.parse::<f64>().ok())
        .unwrap_or(0.0);
    let load = read_loadavg();
    let mem = read_meminfo();

    let host = std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let sysname = std::fs::read_to_string("/proc/sys/kernel/ostype")
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| "Linux".to_string());
    let release = std::fs::read_to_string("/proc/sys/kernel/osrelease")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();

    let mem_total = mem_get(&mem, "MemTotal").unwrap_or(0);
    let mem_avail = mem_get(&mem, "MemAvailable").unwrap_or(0);
    let swap_total = mem_get(&mem, "SwapTotal").unwrap_or(0);
    let swap_free = mem_get(&mem, "SwapFree").unwrap_or(0);

    Ok(obj(vec![
        ("host", J::from(host.as_str())),
        ("kernel", J::from(format!("{} {}", sysname, release).as_str())),
        ("uptime_s", J::from(up_s as i64)),
        ("uptime", J::from(fmt_dur(up_s).as_str())),
        (
            "load",
            J::Arr(vec![
                J::Float(py_round(load.0, 2)),
                J::Float(py_round(load.1, 2)),
                J::Float(py_round(load.2, 2)),
            ]),
        ),
        (
            "mem",
            obj(vec![
                ("total_bytes", J::from(mem_total)),
                ("used_bytes", J::from(mem_total - mem_avail)),
                ("available_bytes", J::from(mem_avail)),
            ]),
        ),
        (
            "swap",
            obj(vec![
                ("total_bytes", J::from(swap_total)),
                ("used_bytes", J::from(swap_total - swap_free)),
            ]),
        ),
        ("gpu", match gpu_data() {
            Ok(g) => g,
            Err(Fail(msg)) => obj(vec![
                ("available", J::Bool(false)),
                ("error", J::from(msg.as_str())),
                ("skip_reason", J::from(msg.as_str())),
            ]),
        }),
    ]))
}

pub fn render_status(d: &J) -> Vec<String> {
    let mut lines = Vec::with_capacity(7);
    lines.push(format!("host: {}", str_of(d.get("host"))));
    lines.push(format!("kernel: {}", str_of(d.get("kernel"))));
    lines.push(format!("uptime: {}", str_of(d.get("uptime"))));
    let load = d.get("load").and_then(|v| v.as_arr());
    let lv = |i: usize| load.and_then(|a| a.get(i)).map(|v| float_of(Some(v))).unwrap_or(0.0);
    lines.push(format!("load: {:.2} {:.2} {:.2}", lv(0), lv(1), lv(2)));
    let mem = d.get("mem");
    let m = |k: &str| mem.and_then(|x| x.get(k)).map(|v| int_of(Some(v))).unwrap_or(0);
    lines.push(format!(
        "mem: {:.1} GiB used, {:.1} GiB avail, {:.1} GiB total",
        util::gib(m("used_bytes")),
        util::gib(m("available_bytes")),
        util::gib(m("total_bytes"))
    ));
    let swap = d.get("swap");
    let sw = |k: &str| swap.and_then(|x| x.get(k)).map(|v| int_of(Some(v))).unwrap_or(0);
    lines.push(format!(
        "swap: {:.1} GiB used / {:.1} GiB",
        util::gib(sw("used_bytes")),
        util::gib(sw("total_bytes"))
    ));
    let g = d.get("gpu");
    if g.and_then(|x| x.get("available")).and_then(|v| v.as_bool()) == Some(false) {
        lines.push(format!(
            "gpu: unavailable ({})",
            g.and_then(|x| x.get("error")).map(|v| str_of(Some(v))).unwrap_or_default()
        ));
    } else {
        lines.push(format!(
            "gpu: {} {}/{} MiB, util {}%, {}C",
            g.and_then(|x| x.get("name")).map(|v| str_of(Some(v))).unwrap_or_default(),
            g.and_then(|x| x.get("vram_used_mib")).map(|v| int_of(Some(v))).unwrap_or(0),
            g.and_then(|x| x.get("vram_total_mib")).map(|v| int_of(Some(v))).unwrap_or(0),
            g.and_then(|x| x.get("util_pct")).map(|v| int_of(Some(v))).unwrap_or(0),
            g.and_then(|x| x.get("temp_c")).map(|v| int_of(Some(v))).unwrap_or(0)
        ));
    }
    lines
}

// ---------------------------------------------------------------- services

pub fn cmd_services() -> R<J> {
    let user_units = crate::config::user_units()?;
    let system_units = crate::config::system_units()?;
    let configured = !user_units.is_empty() || !system_units.is_empty();
    let mut units: Vec<(String, J)> = Vec::new();
    let mut available = true;
    let mut skip_reason: Option<String> = None;

    if configured && !util::which("systemctl") {
        available = false;
        skip_reason = Some("systemctl not found".to_string());
        for unit in user_units.iter().chain(system_units.iter()) {
            units.push((unit.clone(), J::Str("unknown".to_string())));
        }
    } else {
        if !user_units.is_empty() {
            let mut cmd: Vec<&str> = vec!["systemctl", "--user", "is-active"];
            cmd.extend(user_units.iter().map(|u| u.as_str()));
            let (_rc, out, err) = run(&cmd, 5.0);
            let states: Vec<&str> = out.trim().lines().map(|l| l.trim()).collect();
            if states.len() != user_units.len() {
                available = false;
                skip_reason = Some(format!(
                    "systemctl --user is-active returned {} lines: '{}'",
                    states.len(),
                    format!("{}{}", out, err).trim().chars().take(200).collect::<String>()
                ));
                for unit in &user_units {
                    units.push((unit.clone(), J::Str("unknown".to_string())));
                }
            } else {
                for (name, state) in user_units.iter().zip(states.iter()) {
                    units.push((name.clone(), J::Str(model::unit_state(state).as_str().to_string())));
                }
            }
        }
        for unit in &system_units {
            let (_rc, out, err) = run(&["systemctl", "is-active", unit], 5.0);
            let raw = out.trim();
            if raw.is_empty() {
                available = false;
                if skip_reason.is_none() {
                    skip_reason = Some(format!(
                        "could not read state of system unit '{}': '{}'",
                        unit,
                        err.trim().chars().take(160).collect::<String>()
                    ));
                }
                units.push((unit.clone(), J::Str("unknown".to_string())));
            } else {
                units.push((unit.clone(), J::Str(raw.to_string())));
            }
        }
    }

    let all_active = configured
        && available
        && units
            .iter()
            .all(|(_, v)| matches!(v, J::Str(s) if model::unit_state(s).is_active()));
    Ok(obj(vec![
        ("units", J::Obj(units)),
        (
            "scope",
            obj(vec![
                ("user", J::Arr(user_units.iter().map(|u| J::from(u.as_str())).collect())),
                (
                    "system",
                    J::Arr(system_units.iter().map(|u| J::from(u.as_str())).collect()),
                ),
            ]),
        ),
        ("configured", J::Bool(configured)),
        ("available", J::Bool(available)),
        ("skip_reason", J::from(skip_reason)),
        ("all_active", J::Bool(all_active)),
    ]))
}

pub fn render_services(d: &J) -> Vec<String> {
    let mut lines = Vec::new();
    if d.get("configured").and_then(|v| v.as_bool()) == Some(false) {
        lines.push("units: not configured".to_string());
    }
    if let Some(u) = d.get("units").and_then(|v| v.as_obj()) {
        for (k, v) in u {
            lines.push(format!("unit {}: {}", k, str_of(Some(v))));
        }
    }
    if d.get("available").and_then(|v| v.as_bool()) == Some(false) {
        lines.push(format!(
            "available: no ({})",
            str_of(d.get("skip_reason"))
        ));
    }
    let aa = d.get("all_active").and_then(|v| v.as_bool()).unwrap_or(false);
    lines.push(format!("all_active: {}", if aa { "yes" } else { "no" }));
    lines
}

// ---------------------------------------------------------------- gpu

pub fn cmd_gpu() -> R<J> {
    match gpu_data() {
        Ok(mut d) => {
            if let J::Obj(m) = &mut d {
                m.push(("available".to_string(), J::Bool(true)));
                m.push(("error".to_string(), J::Null));
                m.push(("skip_reason".to_string(), J::Null));
            }
            Ok(d)
        }
        Err(Fail(msg)) => Ok(obj(vec![
            ("name", J::Null),
            ("vram_used_mib", J::Null),
            ("vram_total_mib", J::Null),
            ("util_pct", J::Null),
            ("temp_c", J::Null),
            ("available", J::Bool(false)),
            ("error", J::from(msg.as_str())),
            ("skip_reason", J::from(msg.as_str())),
        ])),
    }
}

pub fn render_gpu(d: &J) -> Vec<String> {
    if d.get("available").and_then(|v| v.as_bool()) == Some(false) {
        return vec![format!("gpu: unavailable ({})", str_of(d.get("error")))];
    }
    vec![
        format!("name: {}", str_of(d.get("name"))),
        format!(
            "vram: {} / {} MiB",
            int_of(d.get("vram_used_mib")),
            int_of(d.get("vram_total_mib"))
        ),
        format!("util: {}%", int_of(d.get("util_pct"))),
        format!("temp: {}C", int_of(d.get("temp_c"))),
    ]
}

// ---------------------------------------------------------------- disks

pub fn is_mount(p: &str) -> bool {
    use std::os::unix::fs::MetadataExt;
    let s1 = std::fs::symlink_metadata(p);
    if let Ok(md) = &s1 {
        if md.file_type().is_symlink() {
            return false;
        }
    }
    let parent = std::path::Path::new(p).join("..");
    let s2 = match std::fs::symlink_metadata(&parent) {
        Ok(m) => m,
        Err(_) => return false,
    };
    match s1 {
        Ok(m) => m.dev() != s2.dev() || m.ino() == s2.ino(),
        Err(_) => false,
    }
}

pub fn cmd_disks() -> R<J> {
    let configured_mounts = crate::config::mounts()?;
    let mut present: Vec<String> = Vec::new();
    let mut missing: Vec<String> = Vec::new();
    for mount in &configured_mounts {
        if is_mount(mount) {
            present.push(mount.clone());
        } else {
            missing.push(mount.clone());
        }
    }

    let mut mounts: Vec<J> = Vec::new();
    let mut available = true;
    let mut skip_reason: Option<String> = None;
    if !present.is_empty() {
        if !util::which("df") {
            available = false;
            skip_reason = Some("df not found".to_string());
        } else {
            let mut cmd: Vec<&str> = vec!["df", "-h"];
            cmd.extend(present.iter().map(|m| m.as_str()));
            match need(&cmd, 5.0) {
                Ok(out) => {
                    for (i, line) in out.trim().lines().enumerate() {
                        if i == 0 {
                            continue;
                        }
                        if let model::DfRow::Mount(r) = model::parse_df_line(line) {
                            mounts.push(obj(vec![
                                ("device", J::from(r.device.as_str())),
                                ("size", J::from(r.size.as_str())),
                                ("used", J::from(r.used.as_str())),
                                ("avail", J::from(r.avail.as_str())),
                                ("use_pct", J::from(r.use_pct.as_str())),
                                ("mount", J::from(r.mount.as_str())),
                            ]));
                        }
                    }
                    if mounts.is_empty() {
                        available = false;
                        skip_reason = Some("df produced no rows".to_string());
                    }
                }
                Err(Fail(msg)) => {
                    available = false;
                    skip_reason = Some(msg);
                }
            }
        }
    }

    let mut blk: Vec<J> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    if !util::which("lsblk") {
        warnings.push("lsblk not found".to_string());
    } else {
        match need(&["lsblk", "-P", "-o", "NAME,SIZE,TYPE,MOUNTPOINT"], 5.0) {
            Ok(out) => {
                for line in out.trim().lines() {
                    if let LsblkRow::Dev(b) = model::parse_lsblk_line(line) {
                        blk.push(obj(vec![
                            ("name", J::from(b.name.as_str())),
                            ("size", J::from(b.size.as_str())),
                            ("type", J::from(b.kind.as_str())),
                            (
                                "mount",
                                J::from(if b.mount.is_empty() { "-".to_string() } else { b.mount }),
                            ),
                        ]));
                    }
                }
            }
            Err(Fail(msg)) => warnings.push(msg),
        }
    }

    Ok(obj(vec![
        ("mounts", J::Arr(mounts)),
        ("block_devices", J::Arr(blk)),
        ("missing_mounts", J::Arr(missing.iter().map(|m| J::from(m.as_str())).collect())),
        ("configured_mounts", J::Arr(configured_mounts.iter().map(|m| J::from(m.as_str())).collect())),
        ("available", J::Bool(available)),
        ("skip_reason", J::from(skip_reason)),
        ("warnings", J::Arr(warnings.iter().map(|w| J::from(w.as_str())).collect())),
    ]))
}

pub fn render_disks(d: &J) -> Vec<String> {
    let mut lines = Vec::new();
    if let Some(ms) = d.get("mounts").and_then(|v| v.as_arr()) {
        for m in ms {
            lines.push(format!(
                "{}: {} used / {}, {} avail, {} ({})",
                str_of(m.get("mount")),
                str_of(m.get("used")),
                str_of(m.get("size")),
                str_of(m.get("avail")),
                str_of(m.get("use_pct")),
                str_of(m.get("device"))
            ));
        }
    }
    if lines.is_empty() {
        lines.push("mounts: none present".to_string());
    }
    if let Some(bs) = d.get("block_devices").and_then(|v| v.as_arr()) {
        for b in bs {
            lines.push(format!(
                "blk {}: {} {} {}",
                str_of(b.get("name")),
                str_of(b.get("size")),
                str_of(b.get("type")),
                str_of(b.get("mount"))
            ));
        }
    }
    if let Some(miss) = d.get("missing_mounts").and_then(|v| v.as_arr()) {
        if !miss.is_empty() {
            let joined: Vec<String> = miss.iter().map(|m| str_of(Some(m))).collect();
            lines.push(format!("missing: {}", joined.join(" ")));
        }
    }
    if d.get("available").and_then(|v| v.as_bool()) == Some(false) {
        lines.push(format!("available: no ({})", str_of(d.get("skip_reason"))));
    }
    lines
}

// ---------------------------------------------------------------- docker

pub fn cmd_docker() -> R<J> {
    if !util::which("docker") {
        return Ok(obj(vec![
            ("count", J::from(0)),
            ("containers", J::Arr(Vec::new())),
            ("available", J::Bool(false)),
            ("error", J::from("docker not found")),
            ("skip_reason", J::from("docker not found")),
        ]));
    }
    let out = match need(
        &["docker", "ps", "--format", "{{.Names}}\t{{.Status}}\t{{.Image}}"],
        15.0,
    ) {
        Ok(out) => out,
        Err(Fail(msg)) => {
            return Ok(obj(vec![
                ("count", J::from(0)),
                ("containers", J::Arr(Vec::new())),
                ("available", J::Bool(false)),
                ("error", J::from(msg.as_str())),
                ("skip_reason", J::from(msg.as_str())),
            ]));
        }
    };
    let mut rows: Vec<J> = Vec::new();
    for line in out.trim().lines() {
        if line.trim().is_empty() {
            continue;
        }
        let mut f = line.split('\t');
        let (Some(name), Some(status), Some(image)) = (f.next(), f.next(), f.next()) else {
            continue;
        };
        rows.push(obj(vec![
            ("name", J::from(name)),
            ("status", J::from(status)),
            ("image", J::from(image)),
        ]));
    }
    let n = rows.len();
    Ok(obj(vec![
        ("count", J::from(n)),
        ("containers", J::Arr(rows)),
        ("available", J::Bool(true)),
        ("error", J::Null),
        ("skip_reason", J::Null),
    ]))
}

pub fn render_docker(d: &J) -> Vec<String> {
    if d.get("available").and_then(|v| v.as_bool()) == Some(false) {
        return vec![format!("docker: unavailable ({})", str_of(d.get("error")))];
    }
    match d.get("containers").and_then(|v| v.as_arr()) {
        Some(cs) if !cs.is_empty() => {
            let mut lines = Vec::with_capacity(cs.len() + 1);
            lines.push(format!("count: {}", int_of(d.get("count"))));
            for c in cs {
                lines.push(format!(
                    "{}: {} | {}",
                    str_of(c.get("name")),
                    str_of(c.get("status")),
                    str_of(c.get("image"))
                ));
            }
            lines
        }
        Some(_) | None => vec!["containers: 0".to_string()],
    }
}

// ---------------------------------------------------------------- models

pub fn cmd_models() -> R<J> {
    let endpoints = crate::config::model_endpoints()?;
    let mut eps: Vec<J> = Vec::with_capacity(endpoints.len());
    let mut states: Vec<Health> = Vec::with_capacity(endpoints.len());
    for endpoint in &endpoints {
        let h = http::probe(endpoint.port, &endpoint.path, 3.0);
        eps.push(obj(vec![
            ("up", J::Bool(h.is_up())),
            ("http_status", J::from(h.http_status())),
            ("latency_ms", J::Float(py_round(h.latency_ms(), 2))),
            ("error", J::from(h.error().map(|e| e.to_string()))),
            ("name", J::from(endpoint.name.as_str())),
            ("url", J::from(endpoint.url.as_str())),
        ]));
        states.push(h);
    }
    let configured = !endpoints.is_empty();
    let all_up = configured && states.iter().all(|h| h.is_up());
    Ok(obj(vec![
        ("endpoints", J::Arr(eps)),
        ("configured", J::Bool(configured)),
        ("all_up", J::Bool(all_up)),
    ]))
}

pub fn render_models(d: &J) -> Vec<String> {
    let mut lines = Vec::new();
    if d.get("configured").and_then(|v| v.as_bool()) == Some(false) {
        lines.push("endpoints: not configured".to_string());
    }
    if let Some(eps) = d.get("endpoints").and_then(|v| v.as_arr()) {
        for e in eps {
            let up = e.get("up").and_then(|v| v.as_bool()).unwrap_or(false);
            let extra = if up {
                String::new()
            } else {
                let err = match e.get("error") {
                    Some(J::Str(s)) if !s.is_empty() => s.clone(),
                    _ => format!("http {}", str_of(e.get("http_status"))),
                };
                format!(" ({})", err)
            };
            lines.push(format!(
                "{}: {}, {:.1} ms, http {}{}",
                str_of(e.get("name")),
                if up { "up" } else { "down" },
                float_of(e.get("latency_ms")),
                str_of(e.get("http_status")),
                extra
            ));
        }
    }
    let all_up = d.get("all_up").and_then(|v| v.as_bool()).unwrap_or(false);
    lines.push(format!("all_up: {}", if all_up { "yes" } else { "no" }));
    lines
}

// ---------------------------------------------------------------- web

/// The states a web readiness check can end in.
#[derive(Debug)]
pub enum WebState {
    /// 200 and the payload meant what the service promises
    Serving { latency_ms: f64, detail: String },
    /// 200 but the payload was not the expected shape
    Unexpected { latency_ms: f64, detail: String },
    /// a login page that answered 401/403: reachable, but no session was made
    AuthRequired { latency_ms: f64, http_status: u16 },
    /// transport failure or a non-200 status
    Failed {
        latency_ms: f64,
        http_status: Option<u16>,
        /// None when the status was a non-200 success (no exception in Python)
        error: Option<String>,
    },
}

impl WebState {
    fn is_up(&self) -> bool {
        match self {
            WebState::Serving { .. } => true,
            WebState::Unexpected { .. } => false,
            WebState::AuthRequired { .. } => false,
            WebState::Failed { .. } => false,
        }
    }
    fn latency_ms(&self) -> f64 {
        match self {
            WebState::Serving { latency_ms, .. } => *latency_ms,
            WebState::Unexpected { latency_ms, .. } => *latency_ms,
            WebState::AuthRequired { latency_ms, .. } => *latency_ms,
            WebState::Failed { latency_ms, .. } => *latency_ms,
        }
    }
    fn detail(&self) -> Option<&str> {
        match self {
            WebState::Serving { detail, .. } => Some(detail.as_str()),
            WebState::Unexpected { detail, .. } => Some(detail.as_str()),
            WebState::AuthRequired { .. } => Some("auth required"),
            WebState::Failed { .. } => None,
        }
    }
    fn error(&self) -> Option<String> {
        match self {
            WebState::Serving { .. } => None,
            WebState::Unexpected { .. } => Some("unexpected payload".to_string()),
            WebState::AuthRequired { http_status, .. } => Some(format!("http {}", http_status)),
            WebState::Failed { error, .. } => error.clone(),
        }
    }
    fn http_status(&self) -> Option<u16> {
        match self {
            WebState::Serving { .. } => Some(200u16),
            WebState::Unexpected { .. } => Some(200u16),
            WebState::AuthRequired { http_status, .. } => Some(*http_status),
            WebState::Failed { http_status, .. } => *http_status,
        }
    }
}

fn web_check(port: u16, path: &str, payload: Payload) -> WebState {
    let f = http::fetch(port, path, 3.0, 8192);
    let ms = f.ms;
    match f.outcome {
        http::Outcome::Net(e) => WebState::Failed {
            latency_ms: ms,
            http_status: None,
            error: Some(e.name().to_string()),
        },
        http::Outcome::Client { code } => match payload {
            // a login page that answers 401/403 is reachable, not broken; no
            // session is ever attempted, so this is the honest end state
            Payload::RootPage if code == 401 || code == 403 => WebState::AuthRequired {
                latency_ms: ms,
                http_status: code,
            },
            Payload::StatusUp | Payload::JsonList | Payload::PublicInfo | Payload::RootPage => {
                WebState::Failed {
                    latency_ms: ms,
                    http_status: Some(code),
                    error: Some(format!("http {}", code)),
                }
            }
        },
        http::Outcome::Ok { code, body } => {
            if code != 200 {
                return WebState::Failed {
                    latency_ms: ms,
                    http_status: Some(code),
                    error: None,
                };
            }
            match payload {
                Payload::StatusUp => {
                    let up = match crate::json::parse(&body) {
                        Ok(v @ J::Obj(_)) => {
                            matches!(v.get("status").and_then(|x| x.as_str()), Some("UP"))
                        }
                        Ok(_) | Err(_) => false, // .get() on a non-dict raises AttributeError
                    };
                    if up {
                        WebState::Serving {
                            latency_ms: ms,
                            detail: "health UP".to_string(),
                        }
                    } else {
                        WebState::Unexpected {
                            latency_ms: ms,
                            detail: "health NOT_UP".to_string(),
                        }
                    }
                }
                Payload::JsonList => match crate::json::parse(&body) {
                    Ok(v @ J::Arr(_)) => {
                        let mut joined = String::new();
                        if let J::Arr(items) = &v {
                            for (i, it) in items.iter().enumerate() {
                                if i > 0 {
                                    joined.push(',');
                                }
                                joined.push_str(&str_of(Some(it)));
                            }
                        }
                        WebState::Serving {
                            latency_ms: ms,
                            detail: format!("providers={}", joined),
                        }
                    }
                    Ok(_) | Err(_) => WebState::Unexpected {
                        latency_ms: ms,
                        detail: "unexpected payload".to_string(),
                    },
                },
                Payload::PublicInfo => {
                    // credential-free: the public info names the server
                    let detail = match (
                        crate::media::public_field(&body, "ServerName"),
                        crate::media::public_field(&body, "Version"),
                    ) {
                        (Some(name), Some(version)) => format!("{} {}", name, version),
                        (Some(_), None) | (None, Some(_)) | (None, None) => {
                            "http 200".to_string()
                        }
                    };
                    WebState::Serving {
                        latency_ms: ms,
                        detail,
                    }
                }
                Payload::RootPage => WebState::Serving {
                    latency_ms: ms,
                    detail: "reachable (login page)".to_string(),
                },
            }
        }
    }
}

pub fn cmd_web() -> R<J> {
    let services = crate::config::web_services()?;
    let mut rows: Vec<J> = Vec::with_capacity(services.len());
    let mut states: Vec<WebState> = Vec::with_capacity(services.len());
    for service in &services {
        let endpoint = &service.endpoint;
        let st = web_check(endpoint.port, &endpoint.path, payload_for(&service.kind));
        rows.push(obj(vec![
            ("name", J::from(endpoint.name.as_str())),
            ("port", J::from(endpoint.port.to_string().as_str())),
            ("base", J::from(endpoint.base.as_str())),
            ("health_url", J::from(endpoint.url.as_str())),
            ("kind", J::from(service.kind.as_str())),
            ("up", J::Bool(st.is_up())),
            ("http_status", J::from(st.http_status())),
            ("latency_ms", J::Float(py_round(st.latency_ms(), 2))),
            ("detail", J::from(st.detail().map(|d| d.to_string()))),
            ("error", J::from(st.error())),
        ]));
        states.push(st);
    }
    let configured = !services.is_empty();
    let all_up = configured && states.iter().all(|s| s.is_up());
    Ok(obj(vec![
        ("services", J::Arr(rows)),
        ("configured", J::Bool(configured)),
        ("all_up", J::Bool(all_up)),
    ]))
}

pub fn render_web(d: &J) -> Vec<String> {
    let mut lines = Vec::new();
    if d.get("configured").and_then(|v| v.as_bool()) == Some(false) {
        lines.push("services: not configured".to_string());
    }
    if let Some(ss) = d.get("services").and_then(|v| v.as_arr()) {
        for s in ss {
            let up = s.get("up").and_then(|v| v.as_bool()).unwrap_or(false);
            let mut parts: Vec<String> = Vec::with_capacity(4);
            parts.push(format!(
                "{} :{}",
                if up { "up" } else { "down" },
                str_of(s.get("port"))
            ));
            parts.push(str_of(s.get("base")));
            if let Some(det) = s.get("detail").and_then(|v| v.as_str()) {
                if !det.is_empty() {
                    parts.push(det.to_string());
                }
            }
            if up {
                parts.push(format!("{:.1} ms", float_of(s.get("latency_ms"))));
            } else {
                let e = match s.get("error").and_then(|v| v.as_str()) {
                    Some(x) if !x.is_empty() => x.to_string(),
                    Some(_) | None => format!("http {}", str_of(s.get("http_status"))),
                };
                parts.push(format!("({})", e));
            }
            lines.push(format!("{}: {}", str_of(s.get("name")), parts.join(", ")));
        }
    }
    let all_up = d.get("all_up").and_then(|v| v.as_bool()).unwrap_or(false);
    lines.push(format!("all_up: {}", if all_up { "yes" } else { "no" }));
    lines
}

// ---------------------------------------------------------------- net

fn net_unavailable(reason: String) -> J {
    obj(vec![
        ("node", J::Null),
        ("ip", J::Null),
        ("backend", J::Null),
        ("peers_total", J::from(0)),
        ("peers_online", J::from(0)),
        ("peers", J::Arr(Vec::new())),
        ("available", J::Bool(false)),
        ("error", J::from(reason.as_str())),
        ("skip_reason", J::from(reason.as_str())),
    ])
}

pub fn cmd_net() -> R<J> {
    if !util::which("tailscale") {
        return Ok(net_unavailable("tailscale not found".to_string()));
    }
    let out = match need(&["tailscale", "status", "--json"], 15.0) {
        Ok(out) => out,
        Err(Fail(msg)) => return Ok(net_unavailable(msg)),
    };
    let raw = match crate::json::parse(&out) {
        Ok(v) => v,
        Err(e) => {
            return Ok(net_unavailable(format!(
                "tailscale status --json unparsable: {}",
                e
            )));
        }
    };
    let empty = J::Obj(Vec::new());
    let self_v = match raw.get("Self") {
        Some(v) if v.truthy() => v,
        Some(_) | None => &empty,
    };
    let mut ips: Vec<String> = Vec::new();
    if let Some(J::Arr(list)) = self_v.get("TailscaleIPs") {
        for i in list {
            if let Some(s) = i.as_str() {
                ips.push(s.to_string());
            }
        }
    }
    let mut peers: Vec<Peer> = Vec::new();
    if let Some(J::Obj(map)) = raw.get("Peer") {
        for (_k, p) in map.iter() {
            match model::parse_peer(p) {
                named @ Peer::Named { .. } => peers.push(named),
                Peer::InlineIngress => continue,
            }
        }
    }
    // sort by (not online, name): online first, then alphabetical
    peers.sort_by(|a, b| match (a, b) {
        (
            Peer::Named { name: na, online: oa, .. },
            Peer::Named { name: nb, online: ob, .. },
        ) => (!*oa, na).cmp(&(!*ob, nb)),
        (Peer::InlineIngress, Peer::InlineIngress) => Ordering::Equal,
        (Peer::InlineIngress, Peer::Named { .. }) => Ordering::Less,
        (Peer::Named { .. }, Peer::InlineIngress) => Ordering::Greater,
    });

    let peers_total = peers.len();
    let mut peers_online = 0usize;
    let mut peer_json: Vec<J> = Vec::with_capacity(peers_total);
    for p in peers.iter() {
        match p {
            Peer::Named { name, online, os, ip } => {
                if *online {
                    peers_online += 1;
                }
                peer_json.push(obj(vec![
                    ("name", J::from(name.as_str())),
                    ("online", J::Bool(*online)),
                    ("os", J::from(os.as_str())),
                    ("ip", J::from(ip.as_str())),
                ]));
            }
            Peer::InlineIngress => {}
        }
    }

    let node = match self_v.get("HostName") {
        Some(J::Str(s)) => J::Str(s.clone()),
        Some(_) | None => J::Null,
    };
    let v4 = ips.iter().find(|i| !i.contains(':'));
    let ip = match v4 {
        Some(x) => J::Str(x.clone()),
        None => match ips.first() {
            Some(x) => J::Str(x.clone()),
            None => J::Null,
        },
    };
    let backend = match raw.get("BackendState") {
        Some(J::Str(s)) => J::Str(s.clone()),
        Some(_) | None => J::Null,
    };
    Ok(obj(vec![
        ("node", node),
        ("ip", ip),
        ("backend", backend),
        ("peers_total", J::from(peers_total)),
        ("peers_online", J::from(peers_online)),
        ("peers", J::Arr(peer_json)),
        ("available", J::Bool(true)),
        ("error", J::Null),
        ("skip_reason", J::Null),
    ]))
}

pub fn render_net(d: &J) -> Vec<String> {
    if d.get("available").and_then(|v| v.as_bool()) == Some(false) {
        return vec![format!("net: unavailable ({})", str_of(d.get("error")))];
    }
    let mut lines = vec![
        format!("ip: {}", str_of(d.get("ip"))),
        format!("node: {}", str_of(d.get("node"))),
        format!(
            "peers: {} online / {} total",
            int_of(d.get("peers_online")),
            int_of(d.get("peers_total"))
        ),
    ];
    if let Some(ps) = d.get("peers").and_then(|v| v.as_arr()) {
        for p in ps {
            let online = p.get("online").and_then(|v| v.as_bool()).unwrap_or(false);
            lines.push(format!(
                "{}: {}",
                str_of(p.get("name")),
                if online { "online" } else { "offline" }
            ));
        }
    }
    lines
}
