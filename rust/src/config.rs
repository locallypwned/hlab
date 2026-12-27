//! Environment configuration for the optional local-inspector checks.
//!
//! Host-specific names, paths, ports, and URLs are not compiled in. Empty or
//! unset values mean "not configured" unless a function documents a generic
//! default. Invalid entries are errors: silently dropping a configured check
//! would make a healthy-looking report out of a typo.

use crate::util::{Fail, R};

#[derive(Clone, Debug)]
pub struct NamedUrl {
    pub name: String,
    pub url: String,
    pub base: String,
    pub port: u16,
    pub path: String,
}

#[derive(Clone, Debug)]
pub struct WebService {
    pub endpoint: NamedUrl,
    pub kind: String,
}

#[derive(Clone, Debug)]
pub struct ToolDef {
    pub name: String,
    pub unit: String,
    pub port: u16,
}

fn fail(var: &str, msg: impl Into<String>) -> Fail {
    Fail(format!("{}: {}", var, msg.into()))
}

fn raw(var: &str) -> Option<String> {
    std::env::var(var).ok()
}

fn split_entries(var: &str, value: &str, sep: char) -> R<Vec<String>> {
    if value.trim().is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for part in value.split(sep) {
        let item = part.trim();
        if item.is_empty() {
            return Err(fail(var, "empty entry"));
        }
        out.push(item.to_string());
    }
    Ok(out)
}

fn check_unique(var: &str, names: &[String]) -> R<()> {
    for (i, name) in names.iter().enumerate() {
        if names[..i].iter().any(|n| n == name) {
            return Err(fail(var, format!("duplicate entry '{}'", name)));
        }
    }
    Ok(())
}

fn list(var: &str) -> R<Vec<String>> {
    match raw(var) {
        None => Ok(Vec::new()),
        Some(v) => {
            let out = split_entries(var, &v, ',')?;
            check_unique(var, &out)?;
            Ok(out)
        }
    }
}

fn valid_name(var: &str, name: &str, allow_space: bool) -> R<()> {
    if name.is_empty()
        || name.chars().any(|c| {
            c == ',' || c == ';' || c == '=' || c == '|' || (!allow_space && c.is_whitespace())
        })
    {
        return Err(fail(var, format!("invalid name '{}'", name)));
    }
    Ok(())
}

fn valid_unit(var: &str, unit: &str) -> R<()> {
    if unit.is_empty()
        || unit.starts_with('-')
        || unit
            .chars()
            .any(|c| !(c.is_ascii_alphanumeric() || "._@:-".contains(c)))
    {
        return Err(fail(var, format!("invalid systemd unit '{}'", unit)));
    }
    Ok(())
}

fn valid_absolute_path(var: &str, path: &str) -> R<()> {
    if !path.starts_with('/') || path.contains('\n') {
        return Err(fail(
            var,
            format!("path must be absolute: '{}'", path),
        ));
    }
    Ok(())
}

pub fn user_units() -> R<Vec<String>> {
    let units = list("HLAB_USER_UNITS")?;
    for unit in &units {
        valid_unit("HLAB_USER_UNITS", unit)?;
    }
    Ok(units)
}

pub fn system_units() -> R<Vec<String>> {
    let units = list("HLAB_SYSTEM_UNITS")?;
    for unit in &units {
        valid_unit("HLAB_SYSTEM_UNITS", unit)?;
    }
    Ok(units)
}

pub fn mounts() -> R<Vec<String>> {
    // The root filesystem is the one generic default. Setting the variable to
    // an empty value explicitly disables mount rows.
    let mounts = match raw("HLAB_MOUNTS") {
        None => vec!["/".to_string()],
        Some(v) => split_entries("HLAB_MOUNTS", &v, ',')?,
    };
    check_unique("HLAB_MOUNTS", &mounts)?;
    for mount in &mounts {
        valid_absolute_path("HLAB_MOUNTS", mount)?;
    }
    Ok(mounts)
}

pub fn media_mount() -> R<Option<String>> {
    match raw("HLAB_MEDIA_MOUNT") {
        None => Ok(None),
        Some(v) if v.trim().is_empty() => Ok(None),
        Some(v) => {
            let path = v.trim().to_string();
            valid_absolute_path("HLAB_MEDIA_MOUNT", &path)?;
            Ok(Some(path))
        }
    }
}

pub fn media_libraries() -> R<Vec<(String, String)>> {
    let var = "HLAB_MEDIA_LIBRARIES";
    let entries = match raw(var) {
        None => return Ok(Vec::new()),
        Some(v) => split_entries(var, &v, ';')?,
    };
    let mut out = Vec::new();
    let mut names = Vec::new();
    for entry in entries {
        let (name, path) = entry
            .split_once('=')
            .ok_or_else(|| fail(var, format!("expected Name=/absolute/path, got '{}'", entry)))?;
        let name = name.trim().to_string();
        let path = path.trim().to_string();
        valid_name(var, &name, true)?;
        valid_absolute_path(var, &path)?;
        names.push(name.clone());
        out.push((name, path));
    }
    check_unique(var, &names)?;
    Ok(out)
}

fn parse_loopback_url(var: &str, value: &str, default_path: &str) -> R<(String, String, u16, String)> {
    let value = value.trim();
    let rest = value
        .strip_prefix("http://")
        .ok_or_else(|| fail(var, format!("URL must start with http://: '{}'", value)))?;
    if rest.contains('@') || rest.contains('?') || rest.contains('#') || rest.contains(char::is_whitespace) {
        return Err(fail(
            var,
            format!("URL must not contain credentials, query, fragment, or spaces: '{}'", value),
        ));
    }
    let (hostport, path) = match rest.split_once('/') {
        Some((hp, p)) => (hp, format!("/{}", p)),
        None => (rest, default_path.to_string()),
    };
    let (host, port_s) = hostport
        .rsplit_once(':')
        .ok_or_else(|| fail(var, format!("URL must include an explicit port: '{}'", value)))?;
    if host != "127.0.0.1" && host != "localhost" {
        return Err(fail(
            var,
            format!("only loopback HTTP URLs are supported: '{}'", value),
        ));
    }
    let port: u16 = port_s
        .parse()
        .map_err(|_| fail(var, format!("invalid port in URL '{}'", value)))?;
    if port == 0 {
        return Err(fail(var, format!("port must be 1..65535 in URL '{}'", value)));
    }
    if !path.starts_with('/') {
        return Err(fail(var, format!("invalid path in URL '{}'", value)));
    }
    let base = format!("http://{}:{}", host, port);
    Ok((format!("{}{}", base, path), base, port, path))
}

fn named_url(var: &str, entry: &str, default_path: &str) -> R<NamedUrl> {
    let (name, url) = entry
        .split_once('=')
        .ok_or_else(|| fail(var, format!("expected name=http://127.0.0.1:PORT/path, got '{}'", entry)))?;
    let name = name.trim().to_string();
    valid_name(var, &name, false)?;
    let (url, base, port, path) = parse_loopback_url(var, url.trim(), default_path)?;
    Ok(NamedUrl {
        name,
        url,
        base,
        port,
        path,
    })
}

pub fn model_endpoints() -> R<Vec<NamedUrl>> {
    let var = "HLAB_MODEL_ENDPOINTS";
    let entries = match raw(var) {
        None => return Ok(Vec::new()),
        Some(v) => split_entries(var, &v, ';')?,
    };
    let mut out = Vec::new();
    let mut names = Vec::new();
    for entry in entries {
        let endpoint = named_url(var, &entry, "/health")?;
        names.push(endpoint.name.clone());
        out.push(endpoint);
    }
    check_unique(var, &names)?;
    Ok(out)
}

pub fn web_services() -> R<Vec<WebService>> {
    let var = "HLAB_WEB_SERVICES";
    let entries = match raw(var) {
        None => return Ok(Vec::new()),
        Some(v) => split_entries(var, &v, ';')?,
    };
    let mut out = Vec::new();
    let mut names = Vec::new();
    for entry in entries {
        let (endpoint_part, kind) = match entry.rsplit_once('|') {
            Some((left, right)) if !right.contains('=') => (left, right.trim().to_string()),
            _ => (entry.as_str(), "root-page".to_string()),
        };
        if !["root-page", "status-up", "json-list", "public-info"].contains(&kind.as_str()) {
            return Err(fail(
                var,
                format!(
                    "kind must be root-page, status-up, json-list, or public-info: '{}'",
                    entry
                ),
            ));
        }
        let endpoint = named_url(var, endpoint_part.trim(), "/")?;
        names.push(endpoint.name.clone());
        out.push(WebService { endpoint, kind });
    }
    check_unique(var, &names)?;
    Ok(out)
}

pub fn jellyfin_url() -> R<Option<NamedUrl>> {
    let var = "HLAB_JELLYFIN_URL";
    match raw(var) {
        None => Ok(None),
        Some(v) if v.trim().is_empty() => Ok(None),
        Some(v) => {
            let (url, base, port, path) =
                parse_loopback_url(var, v.trim(), "/System/Info/Public")?;
            Ok(Some(NamedUrl {
                name: "jellyfin".to_string(),
                url,
                base,
                port,
                path,
            }))
        }
    }
}

pub fn tools() -> R<Vec<ToolDef>> {
    let var = "HLAB_TOOLS";
    let entries = match raw(var) {
        None => return Ok(Vec::new()),
        Some(v) => split_entries(var, &v, ';')?,
    };
    let mut out = Vec::new();
    let mut names = Vec::new();
    for entry in entries {
        let (name, rest) = entry
            .split_once('=')
            .ok_or_else(|| fail(var, format!("expected name=unit.service:PORT, got '{}'", entry)))?;
        let name = name.trim().to_string();
        valid_name(var, &name, false)?;
        let (unit, port_s) = rest
            .trim()
            .rsplit_once(':')
            .ok_or_else(|| fail(var, format!("expected name=unit.service:PORT, got '{}'", entry)))?;
        let unit = unit.trim().to_string();
        valid_unit(var, &unit)?;
        let port: u16 = port_s
            .trim()
            .parse()
            .map_err(|_| fail(var, format!("invalid port in '{}'", entry)))?;
        if port == 0 {
            return Err(fail(var, format!("port must be 1..65535 in '{}'", entry)));
        }
        names.push(name.clone());
        out.push(ToolDef { name, unit, port });
    }
    check_unique(var, &names)?;
    Ok(out)
}

pub fn tool_state_dir() -> R<String> {
    let var = "HLAB_TOOL_STATE_DIR";
    match raw(var) {
        Some(v) if !v.trim().is_empty() => {
            let path = v.trim().to_string();
            valid_absolute_path(var, &path)?;
            Ok(path)
        }
        _ => {
            if let Ok(xdg) = std::env::var("XDG_STATE_HOME") {
                if xdg.starts_with('/') {
                    return Ok(format!("{}/hlab/tools", xdg.trim_end_matches('/')));
                }
            }
            let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
            Ok(format!("{}/.local/state/hlab/tools", home.trim_end_matches('/')))
        }
    }
}
