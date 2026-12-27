//! `media` — the configured media mount, library entry counts, and the
//! optional media server, as three explicit state machines:
//!
//! * `MountState`  — the configured mount and its `df` row.
//! * `ScanState`   — one `readdir` pass per configured library directory.
//! * `JellyfinState` — credential-free reachability of the configured URL.
//!
//! `all_up` folds those same states and nothing else, so the aggregate can never
//! disagree with the rows printed above it.
//!
//! Read-only and dependency-free. No login is attempted anywhere and no
//! credential file is opened. Unconfigured parts report that state plainly.

use std::os::unix::ffi::OsStrExt;

use crate::json::{obj, J};
use crate::model;
use crate::util::{self, R};

// ---------------------------------------------------------------- mount

/// Whether the mount row is real. A path that is not a mount point does not count:
/// `df` would happily answer for the filesystem underneath it, so the mount
/// check comes first and `Missing` is reported instead of a borrowed row.
pub enum MountState {
    Mounted {
        size: String,
        used: String,
        avail: String,
        use_pct: String,
    },
    /// the configured mount is not a mount point
    Missing,
    /// no media mount is configured
    NotConfigured,
    /// it is a mount point but `df` failed or printed no parsable row — a hung
    /// NFS server lands here, and it is data, not a subcommand failure
    Unreadable,
}

impl MountState {
    fn present(&self) -> bool {
        match self {
            MountState::Mounted { .. } => true,
            MountState::Missing => false,
            MountState::Unreadable => false,
            MountState::NotConfigured => false,
        }
    }
}

fn mount_state(mount: Option<&str>) -> MountState {
    let Some(mount) = mount else {
        return MountState::NotConfigured;
    };
    if !crate::cmds_a::is_mount(mount) {
        return MountState::Missing;
    }
    // a failed `df` (rc != 0, or killed at the deadline on a hung server) is
    // reported as an unreadable mount rather than aborting the whole subcommand
    let out = match util::need(&["df", "-h", mount], 5.0) {
        Ok(o) => o,
        Err(_) => return MountState::Unreadable,
    };
    for (i, line) in out.trim().lines().enumerate() {
        if i == 0 {
            continue; // df header
        }
        match model::parse_df_line(line) {
            model::DfRow::Mount(r) => {
                return MountState::Mounted {
                    size: r.size,
                    used: r.used,
                    avail: r.avail,
                    use_pct: r.use_pct,
                }
            }
            model::DfRow::Header | model::DfRow::Truncated(_) => continue,
        }
    }
    MountState::Unreadable
}

// ---------------------------------------------------------------- libraries

/// The outcome of the single `readdir` pass over one library directory.
pub enum ScanState {
    /// immediate non-hidden entries; files and directories counted alike
    Counted(usize),
    /// path absent, unreadable, or the stream broke mid-scan — reported as null
    /// rather than as a partial count
    Unreadable,
}

impl ScanState {
    fn as_json(&self) -> J {
        match self {
            ScanState::Counted(n) => J::from(*n),
            ScanState::Unreadable => J::Null,
        }
    }
}

/// One `readdir` pass, no per-entry syscalls beyond the `DT_UNKNOWN` fallback.
fn scan_entries(path: &str) -> ScanState {
    let rd = match std::fs::read_dir(path) {
        Ok(r) => r,
        Err(_) => return ScanState::Unreadable,
    };
    let mut n = 0usize;
    for ent in rd {
        let ent = match ent {
            Ok(e) => e,
            Err(_) => return ScanState::Unreadable,
        };
        if ent.file_name().as_bytes().first() == Some(&b'.') {
            continue; // hidden: .stfolder, .DS_Store, temp files
        }
        // `DirEntry::file_type` is answered from the dirent's d_type on Linux;
        // it falls back to lstat() only when the filesystem reports DT_UNKNOWN,
        // which is what NFS does. Counting files and directories alike means
        // this is the only syscall an entry can cost.
        match ent.file_type() {
            Ok(_) => n += 1,
            // the entry went away between readdir and the type check
            Err(_) => {}
        }
    }
    ScanState::Counted(n)
}

// ---------------------------------------------------------------- http

/// One credential-free GET, reduced to the three endings that matter here.
enum HttpResponse {
    /// 200 and the body was captured
    Body(String),
    /// any other status (>= 400 raises before urllib reads a body)
    Status(u16),
    /// transport failure, named as the Python exception it mirrors
    Net(&'static str),
}

fn get_ok(port: u16, path: &str) -> HttpResponse {
    let f = crate::http::fetch(port, path, 3.0, 8192);
    match f.outcome {
        crate::http::Outcome::Net(e) => HttpResponse::Net(e.name()),
        crate::http::Outcome::Client { code } => HttpResponse::Status(code),
        crate::http::Outcome::Ok { code, body } => {
            if code == 200 {
                HttpResponse::Body(body)
            } else {
                HttpResponse::Status(code)
            }
        }
    }
}

/// The failure text a down row carries; empty for a 200.
fn error_text(r: &HttpResponse) -> String {
    match r {
        HttpResponse::Body(_) => String::new(),
        HttpResponse::Status(code) => format!("http {}", code),
        HttpResponse::Net(name) => (*name).to_string(),
    }
}

// ---------------------------------------------------------------- jellyfin

pub enum JellyfinState {
    /// 200 and both identity fields present: "<name> <version>"
    Identified { name: String, version: String },
    /// 200, but the body carried no usable identity ("http 200" in `web`)
    Anonymous,
    /// never got a 200; the text is the failure the row reports
    Down(String),
    /// no Jellyfin URL is configured
    NotConfigured,
}

impl JellyfinState {
    fn is_up(&self) -> bool {
        match self {
            JellyfinState::Identified { .. } => true,
            JellyfinState::Anonymous => true,
            JellyfinState::Down(_) => false,
            JellyfinState::NotConfigured => false,
        }
    }
}

/// One string field of the public-info object; empty counts as absent.
pub fn public_field(body: &str, key: &str) -> Option<String> {
    match crate::json::parse(body) {
        Ok(v @ J::Obj(_)) => match v.get(key).and_then(|x| x.as_str()) {
            Some(s) if !s.is_empty() => Some(s.to_string()),
            Some(_) | None => None,
        },
        // not JSON at all: .get() on a non-dict has nothing to offer
        Ok(_) | Err(_) => None,
    }
}

fn jellyfin_state(endpoint: Option<&crate::config::NamedUrl>) -> JellyfinState {
    let Some(endpoint) = endpoint else {
        return JellyfinState::NotConfigured;
    };
    match get_ok(endpoint.port, &endpoint.path) {
        HttpResponse::Body(body) => {
            match (public_field(&body, "ServerName"), public_field(&body, "Version")) {
                (Some(name), Some(version)) => JellyfinState::Identified { name, version },
                (Some(_), None) | (None, Some(_)) | (None, None) => JellyfinState::Anonymous,
            }
        }
        other @ (HttpResponse::Status(_) | HttpResponse::Net(_)) => {
            JellyfinState::Down(error_text(&other))
        }
    }
}

// ---------------------------------------------------------------- collect

pub fn cmd_media() -> R<J> {
    let media_mount = crate::config::media_mount()?;
    let libraries = crate::config::media_libraries()?;
    let jellyfin_endpoint = crate::config::jellyfin_url()?;
    let mount = mount_state(media_mount.as_deref());

    let mut libs: Vec<J> = Vec::with_capacity(libraries.len());
    for (name, path) in &libraries {
        let st = scan_entries(path);
        libs.push(obj(vec![
            ("name", J::from(name.as_str())),
            ("path", J::from(path.as_str())),
            ("entries", st.as_json()),
        ]));
    }

    let jf = jellyfin_state(jellyfin_endpoint.as_ref());

    let mount_json = match &mount {
        MountState::Mounted {
            size,
            used,
            avail,
            use_pct,
        } => obj(vec![
            ("configured", J::Bool(true)),
            ("mount", J::from(media_mount.as_deref().unwrap_or(""))),
            ("size", J::from(size.as_str())),
            ("used", J::from(used.as_str())),
            ("avail", J::from(avail.as_str())),
            ("use_pct", J::from(use_pct.as_str())),
        ]),
        MountState::Missing | MountState::Unreadable => obj(vec![
            ("configured", J::Bool(true)),
            ("mount", J::from(media_mount.as_deref().unwrap_or(""))),
            ("size", J::Null),
            ("used", J::Null),
            ("avail", J::Null),
            ("use_pct", J::Null),
        ]),
        MountState::NotConfigured => obj(vec![
            ("configured", J::Bool(false)),
            ("mount", J::Null),
            ("size", J::Null),
            ("used", J::Null),
            ("avail", J::Null),
            ("use_pct", J::Null),
        ]),
    };

    let jellyfin_json = match &jf {
        JellyfinState::Identified { name, version } => obj(vec![
            ("configured", J::Bool(true)),
            ("up", J::Bool(true)),
            ("name", J::from(name.as_str())),
            ("version", J::from(version.as_str())),
            ("error", J::Null),
            ("url", J::from(jellyfin_endpoint.as_ref().map(|e| e.url.as_str()).unwrap_or(""))),
        ]),
        JellyfinState::Anonymous => obj(vec![
            ("configured", J::Bool(true)),
            ("up", J::Bool(true)),
            ("name", J::Null),
            ("version", J::Null),
            ("error", J::Null),
            ("url", J::from(jellyfin_endpoint.as_ref().map(|e| e.url.as_str()).unwrap_or(""))),
        ]),
        JellyfinState::Down(err) => obj(vec![
            ("configured", J::Bool(true)),
            ("up", J::Bool(false)),
            ("name", J::Null),
            ("version", J::Null),
            ("error", J::from(err.as_str())),
            ("url", J::from(jellyfin_endpoint.as_ref().map(|e| e.url.as_str()).unwrap_or(""))),
        ]),
        JellyfinState::NotConfigured => obj(vec![
            ("configured", J::Bool(false)),
            ("up", J::Bool(false)),
            ("name", J::Null),
            ("version", J::Null),
            ("error", J::from("not configured")),
            ("url", J::Null),
        ]),
    };

    let mut configured_checks = 0usize;
    let mut up_checks = 0usize;
    if media_mount.is_some() {
        configured_checks += 1;
        if mount.present() {
            up_checks += 1;
        }
    }
    if jellyfin_endpoint.is_some() {
        configured_checks += 1;
        if jf.is_up() {
            up_checks += 1;
        }
    }
    let all_up = configured_checks > 0 && up_checks == configured_checks;

    Ok(obj(vec![
        ("mount", mount_json),
        ("libraries", J::Arr(libs)),
        ("jellyfin", jellyfin_json),
        ("configured", J::Bool(configured_checks > 0 || !libraries.is_empty())),
        ("all_up", J::Bool(all_up)),
    ]))
}

// ---------------------------------------------------------------- render

pub fn render_media(d: &J) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();

    match d.get("mount") {
        Some(t @ J::Obj(_))
            if t.get("configured").and_then(|v| v.as_bool()) == Some(false) =>
        {
            lines.push("mount: not configured".to_string())
        }
        Some(t @ J::Obj(_)) if matches!(t.get("used"), Some(J::Str(_))) => lines.push(format!(
            "mount: {} used / {}, {} avail, {}",
            crate::cmds_a::str_of(t.get("used")),
            crate::cmds_a::str_of(t.get("size")),
            crate::cmds_a::str_of(t.get("avail")),
            crate::cmds_a::str_of(t.get("use_pct"))
        )),
        Some(_) | None => lines.push("mount: missing".to_string()),
    }

    if let Some(ls) = d.get("libraries").and_then(|v| v.as_arr()) {
        for l in ls {
            let name = crate::cmds_a::str_of(l.get("name"));
            match l.get("entries") {
                Some(J::Int(n)) => lines.push(format!("{}: {} entries", name, n)),
                Some(J::Null) | Some(J::Bool(_)) | Some(J::Float(_)) | Some(J::Str(_))
                | Some(J::Arr(_)) | Some(J::Obj(_)) | None => {
                    lines.push(format!("{}: missing", name))
                }
            }
        }
    }

    let jf = d.get("jellyfin");
    let jf_up = jf
        .and_then(|v| v.get("up"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if jf.and_then(|v| v.get("configured")).and_then(|v| v.as_bool()) == Some(false) {
        lines.push("jellyfin: not configured".to_string());
    } else if jf_up {
        match (
            jf.and_then(|v| v.get("name")).and_then(|v| v.as_str()),
            jf.and_then(|v| v.get("version")).and_then(|v| v.as_str()),
        ) {
            (Some(name), Some(version)) => lines.push(format!("jellyfin: up {} {}", name, version)),
            (Some(_), None) | (None, Some(_)) | (None, None) => {
                lines.push("jellyfin: up".to_string())
            }
        }
    } else {
        let err = match jf.and_then(|v| v.get("error")).and_then(|v| v.as_str()) {
            Some(e) if !e.is_empty() => e.to_string(),
            Some(_) | None => "unknown".to_string(),
        };
        lines.push(format!("jellyfin: down {}", err));
    }

    let all_up = d
        .get("all_up")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    lines.push(format!("all_up: {}", if all_up { "yes" } else { "no" }));
    lines
}
