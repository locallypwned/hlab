// cmd_config.cpp - environment configuration for optional local checks.
//
// Host-specific names, paths, ports, and URLs are not compiled in. Empty or
// unset values mean "not configured" unless a function documents a generic
// default. Invalid entries throw Fail: silently dropping a configured check
// would make a healthy-looking report out of a typo.
#include <algorithm>
#include <cctype>
#include <cstdlib>

#include "hlab.h"

namespace hlab {
namespace {

[[noreturn]] void config_fail(const std::string& var, const std::string& msg) {
  throw Fail(var + ": " + msg);
}

std::optional<std::string> raw_env(const char* var) {
  const char* value = std::getenv(var);
  if (!value) return std::nullopt;
  return std::string(value);
}

std::vector<std::string> split_entries(const std::string& var, const std::string& value, char sep) {
  if (py_strip(value).empty()) return {};
  std::vector<std::string> out;
  std::size_t pos = 0;
  while (true) {
    std::size_t next = value.find(sep, pos);
    std::string item = py_strip(value.substr(
        pos, next == std::string::npos ? std::string::npos : next - pos));
    if (item.empty()) config_fail(var, "empty entry");
    out.push_back(item);
    if (next == std::string::npos) break;
    pos = next + 1;
  }
  return out;
}

void check_unique(const std::string& var, const std::vector<std::string>& names) {
  for (std::size_t i = 0; i < names.size(); ++i) {
    if (std::find(names.begin(), names.begin() + static_cast<long>(i), names[i]) !=
        names.begin() + static_cast<long>(i)) {
      config_fail(var, "duplicate entry '" + names[i] + "'");
    }
  }
}

std::vector<std::string> list_env(const char* var) {
  auto value = raw_env(var);
  if (!value) return {};
  auto out = split_entries(var, *value, ',');
  check_unique(var, out);
  return out;
}

void valid_name(const std::string& var, const std::string& name, bool allow_space) {
  bool bad = name.empty();
  for (unsigned char c : name) {
    if (c == ',' || c == ';' || c == '=' || c == '|' ||
        (!allow_space && std::isspace(c))) {
      bad = true;
    }
  }
  if (bad) config_fail(var, "invalid name '" + name + "'");
}

void valid_unit(const std::string& var, const std::string& unit) {
  bool bad = unit.empty() || unit.front() == '-';
  for (unsigned char c : unit) {
    if (!(std::isalnum(c) || c == '.' || c == '_' || c == '@' || c == ':' || c == '-')) {
      bad = true;
    }
  }
  if (bad) config_fail(var, "invalid systemd unit '" + unit + "'");
}

void valid_absolute_path(const std::string& var, const std::string& path) {
  if (path.empty() || path.front() != '/' || path.find('\n') != std::string::npos) {
    config_fail(var, "path must be absolute: '" + path + "'");
  }
}

struct ParsedUrl {
  std::string url;
  std::string base;
  int port = 0;
  std::string path;
};

ParsedUrl parse_loopback_url(const std::string& var, const std::string& raw_value,
                             const std::string& default_path) {
  std::string value = py_strip(raw_value);
  const std::string prefix = "http://";
  if (!starts_with(value, prefix)) {
    config_fail(var, "URL must start with http://: '" + value + "'");
  }
  std::string rest = value.substr(prefix.size());
  if (rest.find('@') != std::string::npos || rest.find('?') != std::string::npos ||
      rest.find('#') != std::string::npos ||
      std::any_of(rest.begin(), rest.end(),
                  [](unsigned char c) { return std::isspace(c); })) {
    config_fail(var,
                "URL must not contain credentials, query, fragment, or spaces: '" + value + "'");
  }
  std::size_t slash = rest.find('/');
  std::string hostport = slash == std::string::npos ? rest : rest.substr(0, slash);
  std::string path = slash == std::string::npos ? default_path : rest.substr(slash);
  std::size_t colon = hostport.rfind(':');
  if (colon == std::string::npos) {
    config_fail(var, "URL must include an explicit port: '" + value + "'");
  }
  std::string host = hostport.substr(0, colon);
  std::string port_s = hostport.substr(colon + 1);
  if (host != "127.0.0.1" && host != "localhost") {
    config_fail(var, "only loopback HTTP URLs are supported: '" + value + "'");
  }
  auto port = to_int(port_s);
  if (!port || *port < 1 || *port > 65535) {
    config_fail(var, "invalid port in URL '" + value + "'");
  }
  ParsedUrl out;
  out.base = prefix + host + ":" + std::to_string(*port);
  out.port = static_cast<int>(*port);
  out.path = path;
  out.url = out.base + path;
  return out;
}

NamedUrl named_url(const std::string& var, const std::string& entry,
                   const std::string& default_path) {
  std::size_t eq = entry.find('=');
  if (eq == std::string::npos) {
    config_fail(var,
                "expected name=http://127.0.0.1:PORT/path, got '" + entry + "'");
  }
  NamedUrl out;
  out.name = py_strip(entry.substr(0, eq));
  valid_name(var, out.name, false);
  ParsedUrl parsed = parse_loopback_url(var, entry.substr(eq + 1), default_path);
  out.url = parsed.url;
  out.base = parsed.base;
  out.port = parsed.port;
  out.path = parsed.path;
  return out;
}

}  // namespace

std::vector<std::string> config_user_units() {
  auto units = list_env("HLAB_USER_UNITS");
  for (const auto& unit : units) valid_unit("HLAB_USER_UNITS", unit);
  return units;
}

std::vector<std::string> config_system_units() {
  auto units = list_env("HLAB_SYSTEM_UNITS");
  for (const auto& unit : units) valid_unit("HLAB_SYSTEM_UNITS", unit);
  return units;
}

std::vector<std::string> config_mounts() {
  auto value = raw_env("HLAB_MOUNTS");
  std::vector<std::string> mounts =
      value ? split_entries("HLAB_MOUNTS", *value, ',') : std::vector<std::string>{"/"};
  check_unique("HLAB_MOUNTS", mounts);
  for (const auto& mount : mounts) valid_absolute_path("HLAB_MOUNTS", mount);
  return mounts;
}

std::optional<std::string> config_media_mount() {
  auto value = raw_env("HLAB_MEDIA_MOUNT");
  if (!value || py_strip(*value).empty()) return std::nullopt;
  std::string path = py_strip(*value);
  valid_absolute_path("HLAB_MEDIA_MOUNT", path);
  return path;
}

std::vector<std::pair<std::string, std::string>> config_media_libraries() {
  const std::string var = "HLAB_MEDIA_LIBRARIES";
  auto value = raw_env(var.c_str());
  if (!value) return {};
  std::vector<std::pair<std::string, std::string>> out;
  std::vector<std::string> names;
  for (const auto& entry : split_entries(var, *value, ';')) {
    std::size_t eq = entry.find('=');
    if (eq == std::string::npos) {
      config_fail(var, "expected Name=/absolute/path, got '" + entry + "'");
    }
    std::string name = py_strip(entry.substr(0, eq));
    std::string path = py_strip(entry.substr(eq + 1));
    valid_name(var, name, true);
    valid_absolute_path(var, path);
    names.push_back(name);
    out.push_back({name, path});
  }
  check_unique(var, names);
  return out;
}

std::vector<NamedUrl> config_model_endpoints() {
  const std::string var = "HLAB_MODEL_ENDPOINTS";
  auto value = raw_env(var.c_str());
  if (!value) return {};
  std::vector<NamedUrl> out;
  std::vector<std::string> names;
  for (const auto& entry : split_entries(var, *value, ';')) {
    NamedUrl endpoint = named_url(var, entry, "/health");
    names.push_back(endpoint.name);
    out.push_back(endpoint);
  }
  check_unique(var, names);
  return out;
}

std::vector<WebServiceConfig> config_web_services() {
  const std::string var = "HLAB_WEB_SERVICES";
  auto value = raw_env(var.c_str());
  if (!value) return {};
  std::vector<WebServiceConfig> out;
  std::vector<std::string> names;
  for (const auto& entry : split_entries(var, *value, ';')) {
    std::string endpoint_part = entry;
    std::string kind = "root-page";
    std::size_t bar = entry.rfind('|');
    if (bar != std::string::npos && entry.substr(bar + 1).find('=') == std::string::npos) {
      endpoint_part = py_strip(entry.substr(0, bar));
      kind = py_strip(entry.substr(bar + 1));
    }
    if (kind != "root-page" && kind != "status-up" && kind != "json-list" &&
        kind != "public-info") {
      config_fail(var,
                  "kind must be root-page, status-up, json-list, or public-info: '" + entry + "'");
    }
    WebServiceConfig service;
    service.endpoint = named_url(var, endpoint_part, "/");
    service.kind = kind;
    names.push_back(service.endpoint.name);
    out.push_back(service);
  }
  check_unique(var, names);
  return out;
}

std::optional<NamedUrl> config_jellyfin_url() {
  const std::string var = "HLAB_JELLYFIN_URL";
  auto value = raw_env(var.c_str());
  if (!value || py_strip(*value).empty()) return std::nullopt;
  ParsedUrl parsed = parse_loopback_url(var, *value, "/System/Info/Public");
  NamedUrl out;
  out.name = "jellyfin";
  out.url = parsed.url;
  out.base = parsed.base;
  out.port = parsed.port;
  out.path = parsed.path;
  return out;
}

std::vector<ToolConfig> config_tools() {
  const std::string var = "HLAB_TOOLS";
  auto value = raw_env(var.c_str());
  if (!value) return {};
  std::vector<ToolConfig> out;
  std::vector<std::string> names;
  for (const auto& entry : split_entries(var, *value, ';')) {
    std::size_t eq = entry.find('=');
    if (eq == std::string::npos) {
      config_fail(var, "expected name=unit.service:PORT, got '" + entry + "'");
    }
    ToolConfig tool;
    tool.name = py_strip(entry.substr(0, eq));
    valid_name(var, tool.name, false);
    std::string rest = py_strip(entry.substr(eq + 1));
    std::size_t colon = rest.rfind(':');
    if (colon == std::string::npos) {
      config_fail(var, "expected name=unit.service:PORT, got '" + entry + "'");
    }
    tool.unit = py_strip(rest.substr(0, colon));
    valid_unit(var, tool.unit);
    auto port = to_int(py_strip(rest.substr(colon + 1)));
    if (!port || *port < 1 || *port > 65535) {
      config_fail(var, "invalid port in '" + entry + "'");
    }
    tool.port = static_cast<int>(*port);
    names.push_back(tool.name);
    out.push_back(tool);
  }
  check_unique(var, names);
  return out;
}

std::string config_tool_state_dir() {
  const std::string var = "HLAB_TOOL_STATE_DIR";
  auto value = raw_env(var.c_str());
  if (value && !py_strip(*value).empty()) {
    std::string path = py_strip(*value);
    valid_absolute_path(var, path);
    return path;
  }
  auto xdg = raw_env("XDG_STATE_HOME");
  if (xdg && starts_with(*xdg, "/")) {
    std::string base = *xdg;
    while (base.size() > 1 && base.back() == '/') base.pop_back();
    return base + "/hlab/tools";
  }
  auto home = raw_env("HOME");
  std::string base = home && !home->empty() ? *home : ".";
  while (base.size() > 1 && base.back() == '/') base.pop_back();
  return base + "/.local/state/hlab/tools";
}

}  // namespace hlab
