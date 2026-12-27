//! ports, server, errors, units, top, tools

use crate::http::{self, Health};
use crate::json::{obj, J};
use crate::model::{
    self, LastUse, LogLine, PsRow, SsLine, SsOwner, ToolActivity, ToolHealth, UnitRow, UnitState,
    Vram,
};
use crate::util::{self, fmt_dur, mib_str, need, now_unix, py_round, run, Fail, R};

use crate::cmds_a::str_of;

fn int_of(v: Option<&J>) -> i64 {
    match v {
        Some(J::Int(i)) => *i,
        Some(J::Float(f)) => *f as i64,
        _ => 0,
    }
}

fn float_of(v: Option<&J>) -> f64 {
    match v {
        Some(J::Float(f)) => *f,
        Some(J::Int(i)) => *i as f64,
        _ => 0.0,
    }
}

// ---------------------------------------------------------------- ports

struct Listener {
    port: i64,
    process: Option<String>,
    pid: Option<i64>,
    binds: Vec<String>,
}

/// Bind scope as a closed set of states.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum BindScope {
    All,
    Tailnet,
    Loopback,
    Bound,
}

impl BindScope {
    fn as_str(&self) -> &'static str {
        match self {
            BindScope::All => "all",
            BindScope::Tailnet => "tailnet",
            BindScope::Loopback => "loopback",
            BindScope::Bound => "bound",
        }
    }
}

fn bind_scope(binds: &[String]) -> BindScope {
    let mut all = false;
    let mut tailnet = false;
    let mut loopback = true;
    for b in binds {
        if b == "0.0.0.0" || b == "*" || b == "[::]" {
            all = true;
        }
        if b.contains("@tailscale0") {
            tailnet = true;
        }
        if !(b.starts_with("127.") || b.starts_with("[::1]")) {
            loopback = false;
        }
    }
    if all {
        BindScope::All
    } else if tailnet {
        BindScope::Tailnet
    } else if loopback {
        BindScope::Loopback
    } else {
        BindScope::Bound
    }
}

pub fn cmd_ports() -> R<J> {
    if !util::which("ss") {
        return Ok(obj(vec![
            ("count", J::from(0)),
            ("unattributed", J::from(0)),
            ("listeners", J::Arr(Vec::new())),
            ("available", J::Bool(false)),
            ("error", J::from("ss not found")),
            ("skip_reason", J::from("ss not found")),
        ]));
    }
    let out = match need(&["ss", "-tlnp"], 5.0) {
        Ok(out) => out,
        Err(Fail(msg)) => {
            return Ok(obj(vec![
                ("count", J::from(0)),
                ("unattributed", J::from(0)),
                ("listeners", J::Arr(Vec::new())),
                ("available", J::Bool(false)),
                ("error", J::from(msg.as_str())),
                ("skip_reason", J::from(msg.as_str())),
            ]));
        }
    };
    let mut groups: Vec<Listener> = Vec::new();
    let mut skipped = 0usize;
    for line in out.trim().lines() {
        match model::parse_ss_line(line) {
            SsLine::Listener { port, owner, bind } => {
                let (process, pid) = match owner {
                    SsOwner::Attributed { process, pid } => (Some(process.to_string()), Some(pid)),
                    SsOwner::Hidden => (None, None),
                };
                let idx = groups.iter().position(|g| {
                    g.port == port && g.process == process && g.pid == pid
                });
                match idx {
                    Some(i) => {
                        if !groups[i].binds.iter().any(|b| *b == bind) {
                            groups[i].binds.push(bind);
                        }
                    }
                    None => groups.push(Listener {
                        port,
                        process,
                        pid,
                        binds: vec![bind],
                    }),
                }
            }
            SsLine::Skip(_reason) => skipped += 1,
        }
    }
    // (port, process or "") like the Python's sort key; stable for ties
    groups.sort_by(|a, b| {
        a.port.cmp(&b.port).then_with(|| {
            a.process
                .as_deref()
                .unwrap_or("")
                .cmp(b.process.as_deref().unwrap_or(""))
        })
    });
    let count = groups.len();
    let mut unattributed = 0usize;
    let mut rows: Vec<J> = Vec::with_capacity(count);
    for g in groups.iter() {
        if g.pid.is_none() {
            unattributed += 1;
        }
        rows.push(obj(vec![
            ("port", J::from(g.port)),
            ("process", J::from(g.process.clone())),
            ("pid", J::from(g.pid)),
            (
                "binds",
                J::Arr(g.binds.iter().map(|b| J::from(b.as_str())).collect()),
            ),
        ]));
    }
    let _ = skipped;
    Ok(obj(vec![
        ("count", J::from(count)),
        ("unattributed", J::from(unattributed)),
        ("listeners", J::Arr(rows)),
        ("available", J::Bool(true)),
        ("error", J::Null),
        ("skip_reason", J::Null),
    ]))
}

pub fn render_ports(d: &J) -> Vec<String> {
    if d.get("available").and_then(|v| v.as_bool()) == Some(false) {
        return vec![format!("ports: unavailable ({})", str_of(d.get("error")))];
    }
    let count = int_of(d.get("count"));
    let unattributed = int_of(d.get("unattributed"));
    let head = if unattributed != 0 {
        format!(
            "listeners: {}, {} unattributed (other uid, pid hidden)",
            count, unattributed
        )
    } else {
        format!("listeners: {}", count)
    };
    let mut lines = vec![head];
    if let Some(ls) = d.get("listeners").and_then(|v| v.as_arr()) {
        for r in ls {
            let who = match r.get("pid").and_then(|v| v.as_i64()) {
                Some(pid) if pid != 0 => {
                    format!("{} pid {}", str_of(r.get("process")), pid)
                }
                Some(_) | None => "unknown".to_string(),
            };
            let binds: Vec<String> = match r.get("binds").and_then(|v| v.as_arr()) {
                Some(bs) => bs.iter().map(|b| str_of(Some(b))).collect(),
                None => Vec::new(),
            };
            lines.push(format!(
                "{}: {}, {}, {} bind(s)",
                int_of(r.get("port")),
                who,
                bind_scope(&binds).as_str(),
                binds.len()
            ));
        }
    }
    lines
}

// ---------------------------------------------------------------- server


/// `--flag value` or `--flag=value`, first occurrence in argv order.
fn argv_flag<'a>(argv: &[&'a str], flags: &[&str]) -> Option<&'a str> {
    for (i, tok) in argv.iter().enumerate() {
        for fl in flags {
            if tok == fl && i + 1 < argv.len() {
                return Some(argv[i + 1]);
            }
            if let Some(rest) = tok.strip_prefix(&format!("{}=", fl)) {
                return Some(rest);
            }
        }
    }
    None
}

#[derive(Debug)]
struct LlamaProc {
    pid: i64,
    port: i64,
    model: String,
    ctx: String,
    alias: String,
}

#[derive(Debug)]
enum ProcLine {
    Proc(LlamaProc),
    Short,
    BadPid,
}

fn parse_proc_line(line: &str) -> ProcLine {
    let mut f = model::Fields::new(line);
    let pid_s = match f.next() {
        Some(t) => t,
        None => return ProcLine::Short,
    };
    let rest = f.rest();
    if rest.is_empty() {
        return ProcLine::Short;
    }
    let pid = match pid_s.parse::<i64>() {
        Ok(v) => v,
        Err(_) => return ProcLine::BadPid,
    };
    let argv: Vec<&str> = rest.split_whitespace().collect();
    let port_s = argv_flag(&argv, &["--port"]);
    let port = match port_s {
        Some(p) if p.chars().all(|c| c.is_ascii_digit()) && !p.is_empty() => {
            p.parse::<i64>().unwrap_or(8080)
        }
        Some(_) | None => 8080,
    };
    ProcLine::Proc(LlamaProc {
        pid,
        port,
        model: argv_flag(&argv, &["-m", "--model"]).unwrap_or("-").to_string(),
        ctx: argv_flag(&argv, &["-c", "--ctx-size"]).unwrap_or("-").to_string(),
        alias: argv_flag(&argv, &["--alias"]).unwrap_or("-").to_string(),
    })
}

struct Props {
    alias: String,
    model: String,
    n_ctx: Option<i64>,
    slots: Option<i64>,
}

fn props(port: u16) -> Option<Props> {
    let f = http::fetch(port, "/props", 2.0, 200000);
    let body = match f.outcome {
        http::Outcome::Ok { code, body } => {
            if code >= 400 {
                return None;
            }
            body
        }
        http::Outcome::Client { code } => {
            let _ = code;
            return None;
        }
        http::Outcome::Net(_) => return None,
    };
    let d = crate::json::parse(&body).ok()?;
    let n_ctx = match d.get("default_generation_settings") {
        Some(g) if g.truthy() => g.get("n_ctx").and_then(|v| v.as_i64()),
        Some(_) | None => None,
    };
    let alias = match d.get("model_alias").and_then(|v| v.as_str()) {
        Some(s) if !s.is_empty() => s.to_string(),
        Some(_) | None => "-".to_string(),
    };
    let model = match d.get("model_path").and_then(|v| v.as_str()) {
        Some(s) if !s.is_empty() => s.to_string(),
        Some(_) | None => "-".to_string(),
    };
    Some(Props {
        alias,
        model,
        n_ctx,
        slots: d.get("total_slots").and_then(|v| v.as_i64()),
    })
}

pub fn cmd_server() -> R<J> {
    let (rc, out, _err) = run(&["pgrep", "-x", "-a", "llama-server"], 5.0);
    let mut procs: Vec<LlamaProc> = Vec::new();
    if rc == 0 {
        for line in out.trim().lines() {
            match parse_proc_line(line) {
                ProcLine::Proc(p) => procs.push(p),
                ProcLine::Short | ProcLine::BadPid => continue,
            }
        }
    }
    let mut ports: Vec<u16> = Vec::new();
    for endpoint in crate::config::model_endpoints()? {
        if !ports.contains(&endpoint.port) {
            ports.push(endpoint.port);
        }
    }
    for tool in crate::config::tools()? {
        if !ports.contains(&tool.port) {
            ports.push(tool.port);
        }
    }
    for p in procs.iter() {
        if p.port >= 0 && p.port <= u16::MAX as i64 {
            let pp = p.port as u16;
            if !ports.contains(&pp) {
                ports.push(pp);
            }
        }
    }
    ports.sort_unstable();

    let mut eps: Vec<J> = Vec::with_capacity(ports.len());
    let mut states: Vec<Health> = Vec::with_capacity(ports.len());
    for port in ports.iter() {
        let h = http::probe(*port, "/health", 2.0);
        let p = if h.is_up() { props(*port) } else { None };
        eps.push(obj(vec![
            ("port", J::from(*port)),
            ("up", J::Bool(h.is_up())),
            ("http_status", J::from(h.http_status())),
            ("latency_ms", J::Float(py_round(h.latency_ms(), 2))),
            ("error", J::from(h.error().map(|e| e.to_string()))),
            ("alias", J::from(p.as_ref().map(|x| x.alias.clone()))),
            ("model", J::from(p.as_ref().map(|x| x.model.clone()))),
            ("n_ctx", J::from(p.as_ref().and_then(|x| x.n_ctx))),
            ("slots", J::from(p.as_ref().and_then(|x| x.slots))),
        ]));
        states.push(h);
    }
    let running = procs.len();
    let proc_json: Vec<J> = procs
        .iter()
        .map(|p| {
            obj(vec![
                ("pid", J::from(p.pid)),
                ("port", J::from(p.port)),
                ("model", J::from(p.model.as_str())),
                ("ctx", J::from(p.ctx.as_str())),
                ("alias", J::from(p.alias.as_str())),
            ])
        })
        .collect();
    let all_up = !eps.is_empty() && states.iter().all(|h| h.is_up());
    Ok(obj(vec![
        ("running", J::from(running)),
        ("processes", J::Arr(proc_json)),
        ("endpoints", J::Arr(eps)),
        ("configured", J::Bool(!ports.is_empty())),
        ("all_up", J::Bool(all_up)),
    ]))
}

pub fn render_server(d: &J) -> Vec<String> {
    let mut lines = vec![format!("llama-server procs: {}", int_of(d.get("running")))];
    if d.get("configured").and_then(|v| v.as_bool()) == Some(false) {
        lines.push("endpoints: not configured".to_string());
    }
    if let Some(ps) = d.get("processes").and_then(|v| v.as_arr()) {
        for p in ps {
            let model = str_of(p.get("model"));
            let base = model.rsplit('/').next().unwrap_or("");
            lines.push(format!(
                "pid {}: port {}, {}, ctx {}, alias {}",
                int_of(p.get("pid")),
                int_of(p.get("port")),
                base,
                str_of(p.get("ctx")),
                str_of(p.get("alias"))
            ));
        }
    }
    if let Some(eps) = d.get("endpoints").and_then(|v| v.as_arr()) {
        for e in eps {
            let up = e.get("up").and_then(|v| v.as_bool()).unwrap_or(false);
            if up {
                let ctx = match e.get("n_ctx") {
                    Some(J::Int(n)) => n.to_string(),
                    Some(J::Float(f)) => crate::json::fmt_f64(*f),
                    Some(_) | None => "-".to_string(),
                };
                let slots = match e.get("slots") {
                    Some(J::Int(n)) => n.to_string(),
                    Some(J::Float(f)) => crate::json::fmt_f64(*f),
                    Some(_) | None => "-".to_string(),
                };
                let alias = match e.get("alias").and_then(|v| v.as_str()) {
                    Some(a) if !a.is_empty() => a.to_string(),
                    Some(_) | None => "-".to_string(),
                };
                lines.push(format!(
                    "{}: up, {}, ctx {}, {} slots, {:.1} ms",
                    int_of(e.get("port")),
                    alias,
                    ctx,
                    slots,
                    float_of(e.get("latency_ms"))
                ));
            } else {
                let err = match e.get("error").and_then(|v| v.as_str()) {
                    Some(x) if !x.is_empty() => x.to_string(),
                    Some(_) | None => format!("http {}", str_of(e.get("http_status"))),
                };
                lines.push(format!("{}: down ({})", int_of(e.get("port")), err));
            }
        }
    }
    lines
}

// ---------------------------------------------------------------- errors

fn journal_errors(extra: &[&str]) -> R<Vec<String>> {
    let mut cmd: Vec<&str> = vec![
        "journalctl",
        "-p",
        "err",
        "-b",
        "--no-pager",
        "-o",
        "short-iso",
    ];
    cmd.extend(extra.iter());
    let (rc, out, err) = run(&cmd, 15.0);
    if rc != 0 {
        return Err(Fail(format!(
            "journalctl failed (rc={}): {}",
            rc,
            format!("{}{}", err, out).trim().chars().take(120).collect::<String>()
        )));
    }
    let mut lines: Vec<String> = Vec::new();
    for l in out.split('\n') {
        if l.trim().is_empty() {
            continue;
        }
        lines.push(l.to_string());
    }
    Ok(lines)
}

struct LogEntry {
    ts: String,
    ident: String,
    pid: Option<i64>,
    msg: String,
}

pub fn cmd_errors() -> R<J> {
    if !util::which("journalctl") {
        return Ok(obj(vec![
            ("since_boot", J::Bool(true)),
            ("entries", J::from(0)),
            ("kernel_entries", J::from(0)),
            ("by_ident", J::Obj(Vec::new())),
            ("recent", J::Arr(Vec::new())),
            ("available", J::Bool(false)),
            ("error", J::from("journalctl not found")),
            ("skip_reason", J::from("journalctl not found")),
        ]));
    }
    let lines = match journal_errors(&[]) {
        Ok(lines) => lines,
        Err(Fail(msg)) => {
            return Ok(obj(vec![
                ("since_boot", J::Bool(true)),
                ("entries", J::from(0)),
                ("kernel_entries", J::from(0)),
                ("by_ident", J::Obj(Vec::new())),
                ("recent", J::Arr(Vec::new())),
                ("available", J::Bool(false)),
                ("error", J::from(msg.as_str())),
                ("skip_reason", J::from(msg.as_str())),
            ]));
        }
    };
    let kernel = journal_errors(&["-k"]).unwrap_or_default();

    // (ident, count) in first-seen order, then stable sort by descending count
    let mut by_ident: Vec<(String, i64)> = Vec::new();
    let mut recent: Vec<LogEntry> = Vec::new();
    let mut malformed = 0usize;
    for line in lines.iter() {
        match model::parse_log_line(line) {
            LogLine::Entry { ts, ident, pid, msg } => {
                match by_ident.iter_mut().find(|(k, _)| k == ident) {
                    Some((_, n)) => *n += 1,
                    None => by_ident.push((ident.to_string(), 1)),
                }
                recent.push(LogEntry {
                    ts: ts.to_string(),
                    ident: ident.to_string(),
                    pid,
                    msg: msg.chars().take(160).collect(),
                });
            }
            LogLine::Blank | LogLine::Truncated(_) | LogLine::NoIdentTerminator => {
                malformed += 1;
            }
        }
    }
    by_ident.sort_by(|a, b| b.1.cmp(&a.1)); // stable: ties keep first-seen order
    let recent_tail: Vec<J> = recent
        .iter()
        .skip(recent.len().saturating_sub(6))
        .map(|r| {
            obj(vec![
                ("ts", J::from(r.ts.as_str())),
                ("ident", J::from(r.ident.as_str())),
                ("pid", J::from(r.pid)),
                ("msg", J::from(r.msg.as_str())),
            ])
        })
        .collect();
    let _ = malformed;
    let ident_json: Vec<(String, J)> = by_ident
        .iter()
        .map(|(k, n)| (k.clone(), J::from(*n)))
        .collect();
    Ok(obj(vec![
        ("since_boot", J::Bool(true)),
        ("entries", J::from(lines.len())),
        ("kernel_entries", J::from(kernel.len())),
        ("by_ident", J::Obj(ident_json)),
        ("recent", J::Arr(recent_tail)),
        ("available", J::Bool(true)),
        ("error", J::Null),
        ("skip_reason", J::Null),
    ]))
}

pub fn render_errors(d: &J) -> Vec<String> {
    if d.get("available").and_then(|v| v.as_bool()) == Some(false) {
        return vec![format!("errors: unavailable ({})", str_of(d.get("error")))];
    }
    let entries = int_of(d.get("entries"));
    let mut lines = vec![format!(
        "errors_since_boot: {} (kernel: {})",
        entries,
        int_of(d.get("kernel_entries"))
    )];
    if entries == 0 {
        lines.push("clean: no err-level journal entries this boot".to_string());
        return lines;
    }
    if let Some(idents) = d.get("by_ident").and_then(|v| v.as_obj()) {
        for (k, v) in idents.iter().take(8) {
            lines.push(format!("by_ident {}: {}", k, int_of(Some(v))));
        }
    }
    if let Some(rec) = d.get("recent").and_then(|v| v.as_arr()) {
        for r in rec {
            lines.push(format!(
                "{} {}: {}",
                str_of(r.get("ts")),
                str_of(r.get("ident")),
                str_of(r.get("msg"))
            ));
        }
    }
    lines
}

// ---------------------------------------------------------------- units

fn systemctl_lines(args: &[&str]) -> R<Vec<J>> {
    let mut cmd: Vec<&str> = vec!["systemctl", "--user", "--no-pager", "--no-legend"];
    cmd.extend(args.iter());
    let out = need(&cmd, 10.0)?;
    let mut rows: Vec<J> = Vec::new();
    for line in out.lines() {
        match model::parse_unit_line(line) {
            UnitRow::Service { unit, load, active, sub, description } => {
                rows.push(obj(vec![
                    ("unit", J::from(unit)),
                    ("load", J::from(load)),
                    ("active", J::from(active.as_str())),
                    ("sub", J::from(sub)),
                    ("description", J::from(description)),
                ]));
            }
            UnitRow::Header | UnitRow::NotService | UnitRow::TooFewFields => continue,
        }
    }
    Ok(rows)
}

pub fn cmd_units() -> R<J> {
    if !util::which("systemctl") {
        return Ok(obj(vec![
            (
                "counts",
                obj(vec![
                    ("total", J::from(0)),
                    ("active", J::from(0)),
                    ("failed", J::from(0)),
                    ("inactive", J::from(0)),
                ]),
            ),
            ("failed", J::Arr(Vec::new())),
            ("services", J::Arr(Vec::new())),
            ("available", J::Bool(false)),
            ("error", J::from("systemctl not found")),
            ("skip_reason", J::from("systemctl not found")),
        ]));
    }
    let services = match systemctl_lines(&["list-units", "--type=service", "--all"]) {
        Ok(services) => services,
        Err(Fail(msg)) => {
            return Ok(obj(vec![
                (
                    "counts",
                    obj(vec![
                        ("total", J::from(0)),
                        ("active", J::from(0)),
                        ("failed", J::from(0)),
                        ("inactive", J::from(0)),
                    ]),
                ),
                ("failed", J::Arr(Vec::new())),
                ("services", J::Arr(Vec::new())),
                ("available", J::Bool(false)),
                ("error", J::from(msg.as_str())),
                ("skip_reason", J::from(msg.as_str())),
            ]));
        }
    };
    let mut failed: Vec<J> = Vec::new();
    let mut active_count = 0usize;
    for s in services.iter() {
        let active = match s.get("active").and_then(|v| v.as_str()) {
            Some(a) => model::unit_state(a),
            None => UnitState::Other(String::new()),
        };
        let sub = s.get("sub").and_then(|v| v.as_str()).unwrap_or("");
        if active.is_active() {
            active_count += 1;
        }
        let sub_failed = sub == "failed";
        if active.is_failed() || sub_failed {
            failed.push((*s).clone());
        }
    }
    let total = services.len();
    let failed_count = failed.len();
    Ok(obj(vec![
        (
            "counts",
            obj(vec![
                ("total", J::from(total)),
                ("active", J::from(active_count)),
                ("failed", J::from(failed_count)),
                ("inactive", J::from(total - active_count)),
            ]),
        ),
        ("failed", J::Arr(failed)),
        ("services", J::Arr(services)),
        ("available", J::Bool(true)),
        ("error", J::Null),
        ("skip_reason", J::Null),
    ]))
}

pub fn render_units(d: &J) -> Vec<String> {
    if d.get("available").and_then(|v| v.as_bool()) == Some(false) {
        return vec![format!("units: unavailable ({})", str_of(d.get("error")))];
    }
    let c = d.get("counts");
    let g = |k: &str| c.and_then(|x| x.get(k)).map(|v| int_of(Some(v))).unwrap_or(0);
    let mut lines = vec![format!(
        "user services: {} total, {} active, {} failed",
        g("total"),
        g("active"),
        g("failed")
    )];
    if let Some(ss) = d.get("services").and_then(|v| v.as_arr()) {
        for s in ss {
            lines.push(format!(
                "{}: {} {} ({})",
                str_of(s.get("unit")),
                str_of(s.get("active")),
                str_of(s.get("sub")),
                str_of(s.get("description"))
            ));
        }
    }
    lines
}

// ---------------------------------------------------------------- top

pub fn cmd_top() -> R<J> {
    if !util::which("ps") {
        return Ok(obj(vec![
            ("procs_total", J::from(0)),
            ("by_mem", J::Arr(Vec::new())),
            ("by_cpu", J::Arr(Vec::new())),
            ("available", J::Bool(false)),
            ("error", J::from("ps not found")),
            ("skip_reason", J::from("ps not found")),
        ]));
    }
    let out = match need(&["ps", "-eo", "pid,pcpu,rss,etime,comm", "--sort=-rss"], 10.0) {
        Ok(out) => out,
        Err(Fail(msg)) => {
            return Ok(obj(vec![
                ("procs_total", J::from(0)),
                ("by_mem", J::Arr(Vec::new())),
                ("by_cpu", J::Arr(Vec::new())),
                ("available", J::Bool(false)),
                ("error", J::from(msg.as_str())),
                ("skip_reason", J::from(msg.as_str())),
            ]));
        }
    };
    let mut rows: Vec<model::PsProc> = Vec::new();
    for (i, line) in out.trim().lines().enumerate() {
        if i == 0 {
            continue; // ps header
        }
        match model::parse_ps_line(line) {
            PsRow::Proc(p) => rows.push(p),
            PsRow::Header | PsRow::Truncated(_) | PsRow::BadPid | PsRow::BadPcpu | PsRow::BadRss => {
                continue
            }
        }
    }
    if rows.is_empty() {
        return Ok(obj(vec![
            ("procs_total", J::from(0)),
            ("by_mem", J::Arr(Vec::new())),
            ("by_cpu", J::Arr(Vec::new())),
            ("available", J::Bool(false)),
            ("error", J::from("ps produced no rows")),
            ("skip_reason", J::from("ps produced no rows")),
        ]));
    }
    let total = rows.len();
    let by_mem: Vec<J> = rows.iter().take(8).map(proc_json).collect();
    let mut order: Vec<usize> = (0..rows.len()).collect();
    order.sort_by(|a, b| rows[*b].pcpu.partial_cmp(&rows[*a].pcpu).unwrap_or(std::cmp::Ordering::Equal));
    let by_cpu: Vec<J> = order.iter().take(5).map(|i| proc_json(&rows[*i])).collect();
    Ok(obj(vec![
        ("procs_total", J::from(total)),
        ("by_mem", J::Arr(by_mem)),
        ("by_cpu", J::Arr(by_cpu)),
        ("available", J::Bool(true)),
        ("error", J::Null),
        ("skip_reason", J::Null),
    ]))
}

fn proc_json(p: &model::PsProc) -> J {
    obj(vec![
        ("pid", J::from(p.pid)),
        ("pcpu", J::Float(p.pcpu)),
        ("rss_bytes", J::from(p.rss_bytes)),
        ("etime", J::from(p.etime.as_str())),
        ("comm", J::from(p.comm.as_str())),
    ])
}

pub fn render_top(d: &J) -> Vec<String> {
    if d.get("available").and_then(|v| v.as_bool()) == Some(false) {
        return vec![format!("top: unavailable ({})", str_of(d.get("error")))];
    }
    let mut lines = vec![format!("procs: {}", int_of(d.get("procs_total")))];
    if let Some(ms) = d.get("by_mem").and_then(|v| v.as_arr()) {
        for r in ms {
            lines.push(format!(
                "mem {} {:.1}% {} pid {}, {}",
                mib_str(int_of(r.get("rss_bytes"))),
                float_of(r.get("pcpu")),
                str_of(r.get("comm")),
                int_of(r.get("pid")),
                str_of(r.get("etime"))
            ));
        }
    }
    if let Some(cs) = d.get("by_cpu").and_then(|v| v.as_arr()) {
        for r in cs {
            lines.push(format!(
                "cpu {} {:.1}% {} pid {}",
                mib_str(int_of(r.get("rss_bytes"))),
                float_of(r.get("pcpu")),
                str_of(r.get("comm")),
                int_of(r.get("pid"))
            ));
        }
    }
    lines
}

// ---------------------------------------------------------------- tools

pub const IDLE_LIMIT_S: i64 = 600;

pub const VRAM_NOTE: &str = "nvidia-smi --query-compute-apps pid/used_memory, matched to the unit's cgroup pids: per-process is exact for a unit, but the GPU total exceeds the sum by CUDA context + driver overhead";


/// (age_s, source) from the idle stopper's last-use stamp.
fn stamp_age(name: &str, state_dir: &str, now: f64) -> LastUse {
    let path = format!("{}/{}.stamp", state_dir, name);
    let raw = match std::fs::read(&path) {
        Ok(b) => b,
        Err(_) => return LastUse::Unknown,
    };
    let mut digits = String::new();
    for c in raw {
        if c.is_ascii_digit() {
            digits.push(c as char);
        }
    }
    if digits.is_empty() {
        return LastUse::Unknown;
    }
    match digits.parse::<i64>() {
        Ok(v) => LastUse::Stamp {
            age_s: (now - v as f64) as i64,
        },
        Err(_) => LastUse::Unknown,
    }
}

/// (age_s, 'unit_start') from ActiveEnterTimestamp.
fn unit_start_age(unit: &str, now: f64) -> LastUse {
    let (rc, out, _e) = run(
        &[
            "systemctl",
            "--user",
            "show",
            "-p",
            "ActiveEnterTimestamp",
            "--value",
            unit,
        ],
        5.0,
    );
    let ts = out.trim();
    if rc != 0 || ts.is_empty() {
        return LastUse::Unknown;
    }
    let (rc2, out2, _e2) = run(&["date", "-d", ts, "+%s"], 5.0);
    let epoch = out2.trim();
    if rc2 != 0 || epoch.is_empty() || !epoch.chars().all(|c| c.is_ascii_digit()) {
        return LastUse::Unknown;
    }
    match epoch.parse::<i64>() {
        Ok(v) => LastUse::UnitStart {
            age_s: (now - v as f64) as i64,
        },
        Err(_) => LastUse::Unknown,
    }
}

/// pids in the unit's cgroup (fallback: MainPID).
fn unit_pids(unit: &str) -> Vec<i64> {
    let (rc, out, _e) = run(
        &[
            "systemctl",
            "--user",
            "show",
            "-p",
            "ControlGroup",
            "-p",
            "MainPID",
            unit,
        ],
        5.0,
    );
    if rc != 0 {
        return Vec::new();
    }
    let mut cg = String::new();
    let mut main = String::new();
    for line in out.lines() {
        match line.split_once('=') {
            Some(("ControlGroup", v)) => cg = v.trim().to_string(),
            Some(("MainPID", v)) => main = v.trim().to_string(),
            Some(_) | None => continue,
        }
    }
    let mut pids: Vec<i64> = Vec::new();
    if !cg.is_empty() {
        if let Ok(txt) = std::fs::read_to_string(format!("/sys/fs/cgroup{}/cgroup.procs", cg)) {
            for tok in txt.split_whitespace() {
                if let Ok(p) = tok.parse::<i64>() {
                    pids.push(p);
                }
            }
        }
    }
    if pids.is_empty()
        && !main.is_empty()
        && main.chars().all(|c| c.is_ascii_digit())
        && main.parse::<i64>().map(|v| v > 0).unwrap_or(false)
    {
        if let Ok(v) = main.parse::<i64>() {
            pids.push(v);
        }
    }
    pids
}

/// pid -> MiB resident, from nvidia-smi compute apps.
fn gpu_procs() -> Option<Vec<(i64, i64)>> {
    if !util::which("nvidia-smi") {
        return None;
    }
    let (rc, out, _e) = run(
        &[
            "nvidia-smi",
            "--query-compute-apps=pid,used_memory",
            "--format=csv,noheader,nounits",
        ],
        5.0,
    );
    if rc != 0 {
        return None;
    }
    let mut procs: Vec<(i64, i64)> = Vec::new();
    for line in out.trim().lines() {
        let mut it = line.split(',').map(|x| x.trim());
        let pid = match it.next().and_then(|v| v.parse::<i64>().ok()) {
            Some(v) => v,
            None => continue,
        };
        let mem = match it.next().and_then(|v| v.parse::<i64>().ok()) {
            Some(v) => v,
            None => continue,
        };
        procs.push((pid, mem));
    }
    Some(procs)
}

fn pids_display(pids: &[i64]) -> String {
    if pids.is_empty() {
        return "\"-\"".to_string();
    }
    let items: Vec<String> = pids.iter().map(|p| p.to_string()).collect();
    format!("[{}]", items.join(", "))
}

pub fn cmd_tools() -> R<J> {
    let tools = crate::config::tools()?;
    let state_dir = crate::config::tool_state_dir()?;
    let systemctl_available = util::which("systemctl");
    let now = now_unix();
    let gpu = gpu_procs();
    let mut rows: Vec<J> = Vec::with_capacity(tools.len());
    let mut active_count = 0usize;

    for t in tools.iter() {
        // 1. unit state. A missing user bus is data, not a command failure.
        let raw_state = if systemctl_available {
            let (_rc, out, _err) = run(&["systemctl", "--user", "is-active", &t.unit], 5.0);
            out.trim().to_string()
        } else {
            String::new()
        };
        let state = if raw_state.is_empty() {
            UnitState::Other("unknown".to_string())
        } else {
            model::unit_state(&raw_state)
        };

        // 2. live probe
        let health = http::probe(t.port, "/health", 2.0);
        let tool_health = if health.is_up() {
            ToolHealth::Ok {
                latency_ms: health.latency_ms(),
            }
        } else {
            let e = match health.error() {
                Some(x) => x.to_string(),
                None => format!("http {}", str_or_none(health.http_status())),
            };
            ToolHealth::Down { error: e }
        };

        // 3. last-use evidence: stamp, else unit start (only while running)
        let stamp = stamp_age(&t.name, &state_dir, now);
        let last_use = match (&stamp, state.is_active()) {
            (LastUse::Stamp { .. }, _) => stamp,
            (LastUse::UnitStart { .. }, _) => stamp,
            (LastUse::Unknown, true) => unit_start_age(&t.unit, now),
            (LastUse::Unknown, false) => LastUse::Unknown,
        };

        // 4. activity: idle, or active with an explicit stop/vram attribution
        let activity = if state.is_active() {
            let pids = unit_pids(&t.unit);
            let vram = match &gpu {
                None => Vram::Unattributed {
                    note: "nvidia-smi unreadable; no per-process attribution".to_string(),
                },
                Some(map) => {
                    let mine: Vec<(i64, i64)> = pids
                        .iter()
                        .filter_map(|p| map.iter().find(|(gp, _)| gp == p).map(|(_, m)| (*p, *m)))
                        .collect();
                    match mine.len() {
                        0 => Vram::Unattributed {
                            note: format!(
                                "unit active but no nvidia-smi compute app matches its pids {}",
                                pids_display(&pids)
                            ),
                        },
                        1 => Vram::Single { pid: mine[0].0, mib: mine[0].1 },
                        _ => Vram::Summed {
                            mib: mine.iter().map(|(_, m)| *m).sum(),
                            pids: mine.len(),
                        },
                    }
                }
            };
            let stop_in_s = last_use.age_s().map(|age| IDLE_LIMIT_S - age);
            ToolActivity::Active { stop_in_s, pids, vram }
        } else {
            ToolActivity::Idle
        };

        if state.is_active() {
            active_count += 1;
        }

        let mut row: Vec<(&str, J)> = vec![
            ("name", J::from(t.name.as_str())),
            ("unit", J::from(t.unit.as_str())),
            ("port", J::from(t.port)),
            ("active_state", J::from(state.as_str())),
            (
                "health",
                J::from(if tool_health.is_ok() { "ok" } else { "down" }),
            ),
            (
                "latency_ms",
                match &tool_health {
                    ToolHealth::Ok { latency_ms } => J::Float(py_round(*latency_ms, 2)),
                    ToolHealth::Down { .. } => J::Null,
                },
            ),
            (
                "error",
                match &tool_health {
                    ToolHealth::Ok { .. } => J::Null,
                    ToolHealth::Down { error } => J::from(error.as_str()),
                },
            ),
            ("last_use_age_s", J::from(last_use.age_s())),
            ("last_use_source", J::from(last_use.source())),
        ];
        match &activity {
            ToolActivity::Active { stop_in_s, pids, vram } => {
                row.push(("stop_in_s", J::from(*stop_in_s)));
                row.push((
                    "pids",
                    J::Arr(pids.iter().map(|p| J::from(*p)).collect()),
                ));
                match vram {
                    Vram::Single { mib, .. } => {
                        row.push(("vram_mib", J::from(*mib)));
                    }
                    Vram::Summed { mib, pids: n } => {
                        row.push(("vram_mib", J::from(*mib)));
                        row.push((
                            "vram_note",
                            J::from(format!("summed over {} pids in the unit cgroup", n)),
                        ));
                    }
                    Vram::Unattributed { note } => {
                        row.push(("vram_mib", J::Null));
                        row.push(("vram_note", J::from(note.as_str())));
                    }
                }
            }
            ToolActivity::Idle => {}
        }
        rows.push(J::Obj(
            row.into_iter().map(|(k, v)| (k.to_string(), v)).collect(),
        ));
    }

    let configured = !tools.is_empty();
    let available = !configured || systemctl_available;
    Ok(obj(vec![
        ("idle_limit_s", J::from(IDLE_LIMIT_S)),
        ("active_count", J::from(active_count)),
        ("tools", J::Arr(rows)),
        ("vram_attribution", J::from(VRAM_NOTE)),
        ("configured", J::Bool(configured)),
        ("available", J::Bool(available)),
        (
            "skip_reason",
            if available {
                J::Null
            } else {
                J::from("systemctl not found")
            },
        ),
    ]))
}

fn str_or_none(v: Option<u16>) -> String {
    match v {
        Some(n) => n.to_string(),
        None => "None".to_string(),
    }
}

fn age_text(age: Option<i64>) -> String {
    match age {
        None => "unknown".to_string(),
        Some(s) => format!("{} ago", fmt_dur(s as f64)),
    }
}

pub fn render_tools(d: &J) -> Vec<String> {
    let tools = match d.get("tools").and_then(|v| v.as_arr()) {
        Some(t) => t,
        None => return Vec::new(),
    };
    let mut lines = vec![format!(
        "tools: {} ({} active, idle stop at {}s)",
        tools.len(),
        int_of(d.get("active_count")),
        int_of(d.get("idle_limit_s"))
    )];
    if d.get("configured").and_then(|v| v.as_bool()) == Some(false) {
        lines.push("tools: not configured".to_string());
    }
    for t in tools {
        let state = str_of(t.get("active_state"));
        let mut parts: Vec<String> = Vec::with_capacity(5);
        parts.push(format!("{} :{}", state, int_of(t.get("port"))));
        if str_of(t.get("health")) == "ok" {
            parts.push(format!("health ok {:.1} ms", float_of(t.get("latency_ms"))));
        } else {
            let e = match t.get("error").and_then(|v| v.as_str()) {
                Some(x) if !x.is_empty() => x.to_string(),
                Some(_) | None => "-".to_string(),
            };
            parts.push(format!("health down ({})", e));
        }
        if state == "active" {
            match t.get("vram_mib") {
                None | Some(J::Null) => parts.push("vram unattributed".to_string()),
                Some(v) => {
                    let pids: Vec<String> = match t.get("pids").and_then(|x| x.as_arr()) {
                        Some(ps) => ps.iter().map(|p| int_of(Some(p)).to_string()).collect(),
                        None => Vec::new(),
                    };
                    let joined = if pids.is_empty() {
                        "-".to_string()
                    } else {
                        pids.join(",")
                    };
                    parts.push(format!("vram {} MiB pid {}", int_of(Some(v)), joined));
                }
            }
            match t.get("stop_in_s") {
                None | Some(J::Null) => parts.push("stop_in unknown".to_string()),
                Some(v) => parts.push(format!("stop_in {}s", int_of(Some(v)))),
            }
        }
        parts.push(format!(
            "last_use {}",
            age_text(match t.get("last_use_age_s") {
                Some(J::Int(i)) => Some(*i),
                Some(J::Float(f)) => Some(*f as i64),
                Some(_) | None => None,
            })
        ));
        lines.push(format!("{}: {}", str_of(t.get("name")), parts.join(", ")));
    }
    if tools
        .iter()
        .any(|t| matches!(t.get("vram_note"), Some(J::Str(s)) if !s.is_empty()))
    {
        for t in tools {
            if let Some(J::Str(note)) = t.get("vram_note") {
                if !note.is_empty() {
                    lines.push(format!("note {}: {}", str_of(t.get("name")), note));
                }
            }
        }
    }
    lines
}
