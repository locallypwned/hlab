//! rhlab — dependency-free Rust implementation of the hlab bus agent and CLI.
//!
//! Read-only homelab inspector. Every subcommand emits either `key: value`
//! lines (human, default) or one JSON object (`--json`).
//!
//! Structure: `json` (ordered value + hand-written emitter/parser), `util`
//! (subprocess + formatting), `http` (probe state machine), `model` (pure
//! line-parser state machines), `cmds_a`/`cmds_b` (collect + render pairs),
//! `media` (mount + library + media-server states) and this file (invocation
//! state machine + selftest).
//!
//! The named parse-error states in `model` (Truncated/BadNumber/NoIdentTerminator
//! …) exist so a malformed line ends somewhere nameable rather than in a silent
//! partial parse; some of them are only reachable on input this host never
//! produces, so they are kept even when not currently constructed.
#![allow(dead_code)]

mod bus;
mod config;
mod cmds_a;
mod cmds_b;
mod http;
mod json;
mod media;
mod model;
mod util;

use std::time::Instant;

use json::J;
use util::{py_round, Fail, R};

const VERSION: &str = "1.4";

static EMPTY_ARR: Vec<J> = Vec::new();

const DOC: &str = "hlab - read-only homelab inspector.

Every subcommand emits either `key: value` lines (human/default) or a single
JSON object (--json). Read-only: this program never mutates system state.

Optional local checks are configured by environment: HLAB_USER_UNITS,
HLAB_SYSTEM_UNITS, HLAB_MOUNTS, HLAB_MEDIA_MOUNT, HLAB_MEDIA_LIBRARIES,
HLAB_JELLYFIN_URL, HLAB_WEB_SERVICES, HLAB_MODEL_ENDPOINTS, HLAB_TOOLS,
HLAB_TOOL_STATE_DIR. See README.md for exact formats.";

// ---------------------------------------------------------------- commands

/// One variant per subcommand; every match below is exhaustive, so adding a
/// subcommand is a compile error in each place that must know about it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Cmd {
    Status,
    Services,
    Gpu,
    Disks,
    Docker,
    Models,
    Web,
    Net,
    Ports,
    Server,
    Errors,
    Units,
    Top,
    Tools,
    Media,
}

impl Cmd {
    const ALL: [Cmd; 15] = [
        Cmd::Status,
        Cmd::Services,
        Cmd::Gpu,
        Cmd::Disks,
        Cmd::Docker,
        Cmd::Models,
        Cmd::Web,
        Cmd::Net,
        Cmd::Ports,
        Cmd::Server,
        Cmd::Errors,
        Cmd::Units,
        Cmd::Top,
        Cmd::Tools,
        Cmd::Media,
    ];

    fn name(&self) -> &'static str {
        match self {
            Cmd::Status => "status",
            Cmd::Services => "services",
            Cmd::Gpu => "gpu",
            Cmd::Disks => "disks",
            Cmd::Docker => "docker",
            Cmd::Models => "models",
            Cmd::Web => "web",
            Cmd::Net => "net",
            Cmd::Ports => "ports",
            Cmd::Server => "server",
            Cmd::Errors => "errors",
            Cmd::Units => "units",
            Cmd::Top => "top",
            Cmd::Tools => "tools",
            Cmd::Media => "media",
        }
    }

    fn from_name(s: &str) -> Option<Cmd> {
        match s {
            "status" => Some(Cmd::Status),
            "services" => Some(Cmd::Services),
            "gpu" => Some(Cmd::Gpu),
            "disks" => Some(Cmd::Disks),
            "docker" => Some(Cmd::Docker),
            "models" => Some(Cmd::Models),
            "web" => Some(Cmd::Web),
            "net" => Some(Cmd::Net),
            "ports" => Some(Cmd::Ports),
            "server" => Some(Cmd::Server),
            "errors" => Some(Cmd::Errors),
            "units" => Some(Cmd::Units),
            "top" => Some(Cmd::Top),
            "tools" => Some(Cmd::Tools),
            "media" => Some(Cmd::Media),
            _ => None,
        }
    }

    fn collect(&self) -> R<J> {
        match self {
            Cmd::Status => cmds_a::cmd_status(),
            Cmd::Services => cmds_a::cmd_services(),
            Cmd::Gpu => cmds_a::cmd_gpu(),
            Cmd::Disks => cmds_a::cmd_disks(),
            Cmd::Docker => cmds_a::cmd_docker(),
            Cmd::Models => cmds_a::cmd_models(),
            Cmd::Web => cmds_a::cmd_web(),
            Cmd::Net => cmds_a::cmd_net(),
            Cmd::Ports => cmds_b::cmd_ports(),
            Cmd::Server => cmds_b::cmd_server(),
            Cmd::Errors => cmds_b::cmd_errors(),
            Cmd::Units => cmds_b::cmd_units(),
            Cmd::Top => cmds_b::cmd_top(),
            Cmd::Tools => cmds_b::cmd_tools(),
            Cmd::Media => media::cmd_media(),
        }
    }

    fn render(&self, d: &J) -> Vec<String> {
        match self {
            Cmd::Status => cmds_a::render_status(d),
            Cmd::Services => cmds_a::render_services(d),
            Cmd::Gpu => cmds_a::render_gpu(d),
            Cmd::Disks => cmds_a::render_disks(d),
            Cmd::Docker => cmds_a::render_docker(d),
            Cmd::Models => cmds_a::render_models(d),
            Cmd::Web => cmds_a::render_web(d),
            Cmd::Net => cmds_a::render_net(d),
            Cmd::Ports => cmds_b::render_ports(d),
            Cmd::Server => cmds_b::render_server(d),
            Cmd::Errors => cmds_b::render_errors(d),
            Cmd::Units => cmds_b::render_units(d),
            Cmd::Top => cmds_b::render_top(d),
            Cmd::Tools => cmds_b::render_tools(d),
            Cmd::Media => media::render_media(d),
        }
    }
}

// ---------------------------------------------------------------- invocation

enum Invocation {
    Usage { explicit: bool },
    Version,
    SelfTest,
    Run { cmd: Cmd, want_wall: bool },
    Bus { rest: Vec<String> },
    Unknown(String),
}

fn classify(args: &[String]) -> Invocation {
    if args.is_empty() {
        return Invocation::Usage { explicit: false };
    }
    match args[0].as_str() {
        "-h" | "--help" | "help" => Invocation::Usage { explicit: true },
        "-V" | "--version" | "version" => Invocation::Version,
        "selftest" => Invocation::SelfTest,
        "bus" => Invocation::Bus { rest: args[1..].to_vec() },
        other => match Cmd::from_name(other) {
            Some(cmd) => Invocation::Run {
                cmd,
                want_wall: args.iter().any(|a| a == "--time"),
            },
            None => Invocation::Unknown(other.to_string()),
        },
    }
}

fn usage() -> i32 {
    2
}

fn print_doc() {
    println!("{}", DOC);
    let names: Vec<&str> = Cmd::ALL.iter().map(|c| c.name()).collect();
    println!("\nsubcommands: {}, selftest", names.join(", "));
    println!("bus subcommands: init, agent, watch, status, pub");
}

// ---------------------------------------------------------------- selftest

/// A selftest row is a state, not a bag of flags.
enum CheckState {
    Pass {
        human_rc: i32,
        human_lines: usize,
        json_rc: i32,
        json_keys: usize,
    },
    Skip {
        human_rc: i32,
        human_lines: usize,
        json_rc: i32,
        json_keys: usize,
        reason: String,
    },
    Fail {
        human_rc: i32,
        json_rc: i32,
        err: String,
    },
}

fn first_line(s: &str) -> String {
    let t = s.trim();
    match t.lines().next() {
        Some(l) => l.chars().take(120).collect(),
        None => String::new(),
    }
}

fn configured_names(cmd: Cmd) -> Result<Vec<String>, String> {
    let names = match cmd {
        Cmd::Tools => config::tools()
            .map_err(|e| e.0)?
            .into_iter()
            .map(|t| t.name)
            .collect::<Vec<_>>(),
        Cmd::Web => config::web_services()
            .map_err(|e| e.0)?
            .into_iter()
            .map(|s| s.endpoint.name)
            .collect::<Vec<_>>(),
        Cmd::Media => config::media_libraries()
            .map_err(|e| e.0)?
            .into_iter()
            .map(|(name, _)| name)
            .collect::<Vec<_>>(),
        _ => Vec::new(),
    };
    Ok(names)
}

fn check_cmd(exe: &str, cmd: Cmd) -> CheckState {
    let (human_rc, human_out, human_err) = util::run(&[exe, cmd.name()], 30.0);
    let human_lines = human_out
        .trim()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .count();
    let human_ok = human_rc == 0 && human_lines > 0;

    let (json_rc, json_out, json_err) = util::run(&[exe, cmd.name(), "--json"], 30.0);
    let parsed = json::parse(&json_out);
    let (json_ok, json_keys, json_err_txt) = match &parsed {
        Ok(J::Obj(m)) => (json_rc == 0, m.len(), String::new()),
        Ok(_) => (false, 0, String::new()),
        Err(e) => (false, 0, e.chars().take(80).collect::<String>()),
    };

    let expected_names = match configured_names(cmd) {
        Ok(names) => names,
        Err(e) => {
            return CheckState::Fail {
                human_rc,
                json_rc,
                err: e,
            };
        }
    };

    let state_ok = match (cmd, &parsed) {
        (Cmd::Tools, Ok(J::Obj(_))) => {
            let doc = parsed.as_ref().unwrap();
            let ts: &Vec<J> = match doc.get("tools").and_then(|v| v.as_arr()) {
                Some(t) => t,
                None => &EMPTY_ARR,
            };
            let names: Vec<String> = ts
                .iter()
                .map(|t| cmds_a::str_of(t.get("name")))
                .collect();
            let states_ok = ts.iter().all(|t| {
                let st = cmds_a::str_of(t.get("active_state"));
                !st.is_empty()
            });
            let health_ok = ts.iter().all(|t| {
                let h = cmds_a::str_of(t.get("health"));
                h == "ok" || h == "down"
            });
            let age_ok = ts.iter().all(|t| t.get("last_use_age_s").is_some());
            names == expected_names && states_ok && health_ok && age_ok
        }
        (Cmd::Web, Ok(J::Obj(_))) => {
            let doc = parsed.as_ref().unwrap();
            let ws: &Vec<J> = match doc.get("services").and_then(|v| v.as_arr()) {
                Some(s) => s,
                None => &EMPTY_ARR,
            };
            let names: Vec<String> = ws
                .iter()
                .map(|s| cmds_a::str_of(s.get("name")))
                .collect();
            let bool_up = ws.iter().all(|s| matches!(s.get("up"), Some(J::Bool(_))));
            let has_port = ws.iter().all(|s| match s.get("port") {
                Some(J::Str(p)) => !p.is_empty(),
                _ => false,
            });
            names == expected_names && bool_up && has_port && doc.get("all_up").is_some()
        }
        (Cmd::Media, Ok(J::Obj(_))) => {
            let doc = parsed.as_ref().unwrap();
            let libs: &Vec<J> = match doc.get("libraries").and_then(|v| v.as_arr()) {
                Some(l) => l,
                None => &EMPTY_ARR,
            };
            let names: Vec<String> = libs
                .iter()
                .map(|l| cmds_a::str_of(l.get("name")))
                .collect();
            let entries_ok = libs.iter().all(|l| match l.get("entries") {
                Some(J::Int(_)) | Some(J::Null) => true,
                _ => false,
            });
            let jf_ok = matches!(
                doc.get("jellyfin").and_then(|v| v.get("up")),
                Some(J::Bool(_))
            );
            let mount_ok = matches!(doc.get("mount"), Some(J::Obj(_)));
            names == expected_names && entries_ok && jf_ok && mount_ok && doc.get("all_up").is_some()
        }
        _ => true,
    };

    if human_ok && json_ok && state_ok {
        if let Ok(doc) = &parsed {
            if doc.get("available").and_then(|v| v.as_bool()) == Some(false) {
                let reason = doc
                    .get("skip_reason")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or("optional dependency unavailable")
                    .to_string();
                return CheckState::Skip {
                    human_rc,
                    human_lines,
                    json_rc,
                    json_keys,
                    reason,
                };
            }
        }
        CheckState::Pass {
            human_rc,
            human_lines,
            json_rc,
            json_keys,
        }
    } else {
        let err = if !human_err.trim().is_empty() {
            first_line(&human_err)
        } else if !json_err.trim().is_empty() {
            first_line(&json_err)
        } else if !state_ok {
            "state assertion failed".to_string()
        } else {
            json_err_txt
        };
        CheckState::Fail {
            human_rc,
            json_rc,
            err,
        }
    }
}

fn cmd_selftest() -> R<J> {
    let exe = match std::env::current_exe() {
        Ok(p) => p.to_string_lossy().into_owned(),
        Err(e) => return Err(Fail(e.to_string())),
    };
    let mut rows: Vec<J> = Vec::with_capacity(Cmd::ALL.len());
    let mut passed = 0i64;
    let mut skipped = 0i64;
    let mut failed = 0i64;
    for cmd in Cmd::ALL.iter() {
        let state = check_cmd(&exe, *cmd);
        match state {
            CheckState::Pass {
                human_rc,
                human_lines,
                json_rc,
                json_keys,
            } => {
                passed += 1;
                rows.push(json::obj(vec![
                    ("cmd", J::from(cmd.name())),
                    ("status", J::from("pass")),
                    ("reason", J::Null),
                    ("human_rc", J::from(human_rc)),
                    ("human_lines", J::from(human_lines)),
                    ("human_ok", J::Bool(true)),
                    ("json_rc", J::from(json_rc)),
                    ("json_ok", J::Bool(true)),
                    ("json_keys", J::from(json_keys)),
                    ("json_err", J::Null),
                    ("state_ok", J::Bool(true)),
                    ("ok", J::Bool(true)),
                    ("err", J::Null),
                ]));
            }
            CheckState::Skip {
                human_rc,
                human_lines,
                json_rc,
                json_keys,
                reason,
            } => {
                skipped += 1;
                rows.push(json::obj(vec![
                    ("cmd", J::from(cmd.name())),
                    ("status", J::from("skip")),
                    ("reason", J::from(reason.as_str())),
                    ("human_rc", J::from(human_rc)),
                    ("human_lines", J::from(human_lines)),
                    ("human_ok", J::Bool(true)),
                    ("json_rc", J::from(json_rc)),
                    ("json_ok", J::Bool(true)),
                    ("json_keys", J::from(json_keys)),
                    ("json_err", J::Null),
                    ("state_ok", J::Bool(true)),
                    ("ok", J::Bool(true)),
                    ("err", J::Null),
                ]));
            }
            CheckState::Fail {
                human_rc,
                json_rc,
                err,
            } => {
                failed += 1;
                rows.push(json::obj(vec![
                    ("cmd", J::from(cmd.name())),
                    ("status", J::from("fail")),
                    ("reason", J::from(err.as_str())),
                    ("human_rc", J::from(human_rc)),
                    ("human_lines", J::from(0)),
                    ("human_ok", J::Bool(false)),
                    ("json_rc", J::from(json_rc)),
                    ("json_ok", J::Bool(false)),
                    ("json_keys", J::from(0)),
                    ("json_err", J::from(err.as_str())),
                    ("state_ok", J::Bool(false)),
                    ("ok", J::Bool(false)),
                    ("err", J::from(err.as_str())),
                ]));
            }
        }
    }
    Ok(json::obj(vec![
        ("checks", J::Arr(rows)),
        ("passed", J::from(passed)),
        ("skipped", J::from(skipped)),
        ("failed", J::from(failed)),
        ("ok", J::Bool(failed == 0)),
    ]))
}

fn render_selftest(d: &J) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    let checks = match d.get("checks").and_then(|v| v.as_arr()) {
        Some(c) => c,
        None => return Vec::new(),
    };
    for r in checks {
        let status = r.get("status").and_then(|v| v.as_str()).unwrap_or("fail");
        let rc = |k: &str| match r.get(k) {
            Some(J::Int(i)) => *i,
            Some(J::Float(f)) => *f as i64,
            _ => 0,
        };
        match status {
            "pass" => lines.push(format!(
                "{}: PASS (human rc={}, {} lines; json rc={}, {} keys)",
                cmds_a::str_of(r.get("cmd")),
                rc("human_rc"),
                rc("human_lines"),
                rc("json_rc"),
                rc("json_keys")
            )),
            "skip" => lines.push(format!(
                "{}: SKIP ({})",
                cmds_a::str_of(r.get("cmd")),
                cmds_a::str_of(r.get("reason"))
            )),
            _ => {
                let err = match r.get("err") {
                    Some(J::Str(s)) if !s.is_empty() => format!(", {}", s),
                    Some(_) | None => String::new(),
                };
                lines.push(format!(
                    "{}: FAIL (human rc={}; json rc={}{})",
                    cmds_a::str_of(r.get("cmd")),
                    rc("human_rc"),
                    rc("json_rc"),
                    err
                ));
            }
        }
    }
    let passed = match d.get("passed") {
        Some(J::Int(i)) => *i,
        _ => 0,
    };
    let skipped = match d.get("skipped") {
        Some(J::Int(i)) => *i,
        _ => 0,
    };
    let failed = match d.get("failed") {
        Some(J::Int(i)) => *i,
        _ => 0,
    };
    lines.push(format!(
        "result: {} passed, {} skipped, {} failed",
        passed, skipped, failed
    ));
    lines.push(format!(
        "SELFTEST {}",
        if failed == 0 { "PASS" } else { "FAIL" }
    ));
    lines
}

// ---------------------------------------------------------------- main

fn run_selftest(as_json: bool) -> i32 {
    let t0 = Instant::now();
    let data = match cmd_selftest() {
        Ok(d) => d,
        Err(Fail(msg)) => {
            eprintln!("hlab selftest: {}", msg);
            return 1;
        }
    };
    let wall = t0.elapsed().as_secs_f64() * 1000.0;
    let ok = data.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
    if as_json {
        println!("{}", json::dumps(&data));
    } else {
        let mut lines = render_selftest(&data);
        lines.push(format!("wall_ms: {:.0}", wall));
        println!("{}", lines.join("\n"));
    }
    if ok {
        0
    } else {
        1
    }
}

fn run_cmd(cmd: Cmd, as_json: bool, want_wall: bool) -> i32 {
    let t0 = Instant::now();
    let mut data = match cmd.collect() {
        Ok(d) => d,
        Err(Fail(msg)) => {
            eprintln!("hlab {}: {}", cmd.name(), msg);
            return 1;
        }
    };
    let wall = t0.elapsed().as_secs_f64() * 1000.0;
    if as_json {
        if want_wall {
            if let J::Obj(m) = &mut data {
                m.push(("wall_ms".to_string(), J::Float(py_round(wall, 2))));
            }
        }
        println!("{}", json::dumps(&data));
    } else {
        println!("{}", cmd.render(&data).join("\n"));
    }
    0
}

fn main() {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let as_json = argv.iter().any(|a| a == "--json");
    let args: Vec<String> = argv.into_iter().filter(|a| a != "--json").collect();

    let code = match classify(&args) {
        Invocation::Usage { explicit } => {
            print_doc();
            if explicit {
                0
            } else {
                usage()
            }
        }
        Invocation::Version => {
            println!("hlab {}", VERSION);
            0
        }
        Invocation::Unknown(name) => {
            eprintln!("hlab: unknown subcommand '{}'", name);
            2
        }
        Invocation::SelfTest => run_selftest(as_json),
        Invocation::Bus { rest } => bus::run(&rest),
        Invocation::Run { cmd, want_wall } => run_cmd(cmd, as_json, want_wall),
    };
    std::process::exit(code);
}
