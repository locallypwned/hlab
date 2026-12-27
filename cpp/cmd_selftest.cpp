// cmd_selftest.cpp - runs every local subcommand as a subprocess in human and
// JSON mode. Missing optional host dependencies are SKIP, not FAIL. Invalid
// configuration and malformed output are FAIL.
#include <algorithm>

#include "hlab.h"

namespace hlab {
namespace {

enum class CheckStatus { Pass, Skip, Fail };

struct Check {
  std::string cmd;
  CheckStatus status = CheckStatus::Fail;
  std::optional<std::string> reason;
  long long human_rc = 0;
  long long human_lines = 0;
  bool human_ok = false;
  long long json_rc = 0;
  bool json_ok = false;
  long long json_keys = 0;
  std::optional<std::string> json_err;
  bool state_ok = false;
  bool ok = false;
  std::optional<std::string> err;
};

long long count_lines(const std::string& out) {
  long long n = 0;
  for (const auto& line : splitlines(py_strip(out))) {
    if (!line.empty()) ++n;
  }
  return n;
}

std::string first_line_short(const std::string& text, std::size_t max_len) {
  std::string stripped = py_strip(text);
  auto lines = splitlines(stripped);
  std::string first = lines.empty() ? std::string() : lines[0];
  if (first.size() > max_len) first.resize(max_len);
  return first;
}

std::vector<std::string> configured_names(const std::string& cmd) {
  std::vector<std::string> names;
  if (cmd == "tools") {
    for (const auto& tool : config_tools()) names.push_back(tool.name);
  } else if (cmd == "web") {
    for (const auto& service : config_web_services()) names.push_back(service.endpoint.name);
  } else if (cmd == "media") {
    for (const auto& library : config_media_libraries()) names.push_back(library.first);
  }
  return names;
}

bool check_state(const std::string& cmd, const J& parsed,
                 const std::vector<std::string>& expected_names) {
  if (cmd == "tools") {
    const J* tools = parsed.find("tools");
    if (!tools || !tools->is_arr()) return false;
    std::vector<std::string> names;
    for (const auto& tool : tools->a) {
      if (!tool.is_obj()) return false;
      names.push_back(tool.get_str("name").value_or(""));
      auto state = tool.get_str("active_state");
      if (!state || state->empty()) return false;
      auto health = tool.get_str("health");
      if (!health || (*health != "ok" && *health != "down")) return false;
      if (!tool.find("last_use_age_s")) return false;
    }
    return names == expected_names;
  }
  if (cmd == "web") {
    const J* services = parsed.find("services");
    if (!services || !services->is_arr() || !parsed.find("all_up")) return false;
    std::vector<std::string> names;
    for (const auto& service : services->a) {
      if (!service.is_obj()) return false;
      names.push_back(service.get_str("name").value_or(""));
      const J* up = service.find("up");
      if (!up || up->t != J::BOOL) return false;
      auto port = service.get_str("port");
      if (!port || port->empty()) return false;
    }
    return names == expected_names;
  }
  if (cmd == "media") {
    const J* libraries = parsed.find("libraries");
    const J* mount = parsed.find("mount");
    const J* jellyfin = parsed.find("jellyfin");
    if (!libraries || !libraries->is_arr() || !mount || !mount->is_obj() || !jellyfin ||
        !jellyfin->is_obj() || !parsed.find("all_up")) {
      return false;
    }
    const J* jellyfin_up = jellyfin->find("up");
    if (!jellyfin_up || jellyfin_up->t != J::BOOL) return false;
    std::vector<std::string> names;
    for (const auto& library : libraries->a) {
      if (!library.is_obj()) return false;
      names.push_back(library.get_str("name").value_or(""));
      const J* entries = library.find("entries");
      if (!entries || (entries->t != J::INT && entries->t != J::NUL)) return false;
    }
    return names == expected_names;
  }
  return true;
}

const char* status_name(CheckStatus status) {
  switch (status) {
    case CheckStatus::Pass: return "pass";
    case CheckStatus::Skip: return "skip";
    case CheckStatus::Fail: return "fail";
  }
  return "fail";
}

}  // namespace

J cmd_selftest() {
  const std::string me = exe_path();
  std::vector<Check> checks;
  const auto& table = command_table();
  checks.reserve(table.size());

  for (const auto& def : table) {
    Check c;
    c.cmd = def.name;

    RC human = run({me, def.name}, 30);
    c.human_rc = human.rc;
    c.human_lines = count_lines(human.out);
    c.human_ok = human.rc == 0 && c.human_lines > 0;

    RC json = run({me, def.name, "--json"}, 30);
    c.json_rc = json.rc;
    J parsed;
    std::string perr;
    const bool parsed_ok = parse(json.out, parsed, &perr);
    c.json_ok = json.rc == 0 && parsed_ok && parsed.is_obj();
    c.json_keys = c.json_ok ? static_cast<long long>(parsed.o.size()) : 0;
    c.json_err = c.json_ok ? std::nullopt
                           : std::optional<std::string>(first_line_short(perr, 80));

    std::vector<std::string> expected_names;
    std::optional<std::string> config_error;
    try {
      expected_names = configured_names(c.cmd);
    } catch (const Fail& e) {
      config_error = e.what();
    }

    c.state_ok = !config_error && c.json_ok && check_state(c.cmd, parsed, expected_names);
    c.ok = c.human_ok && c.json_ok && c.state_ok;

    if (c.ok) {
      const J* available = parsed.find("available");
      if (available && available->t == J::BOOL && !available->b) {
        c.status = CheckStatus::Skip;
        c.reason = parsed.get_str("skip_reason").value_or("optional dependency unavailable");
        if (c.reason->empty()) c.reason = "optional dependency unavailable";
      } else {
        c.status = CheckStatus::Pass;
      }
    } else {
      c.status = CheckStatus::Fail;
      if (config_error) {
        c.err = *config_error;
      } else if (!human.err.empty()) {
        c.err = first_line_short(human.err, 120);
      } else if (!json.err.empty()) {
        c.err = first_line_short(json.err, 120);
      } else if (!c.state_ok) {
        c.err = "state assertion failed";
      } else {
        c.err = c.json_err;
      }
      c.reason = c.err;
    }
    checks.push_back(std::move(c));
  }

  J rows = J::arr();
  long long passed = 0;
  long long skipped = 0;
  long long failed = 0;
  for (const auto& c : checks) {
    switch (c.status) {
      case CheckStatus::Pass: ++passed; break;
      case CheckStatus::Skip: ++skipped; break;
      case CheckStatus::Fail: ++failed; break;
    }
    J r = J::obj();
    r.add("cmd", J::str(c.cmd));
    r.add("status", J::str(status_name(c.status)));
    r.add("reason", c.reason ? J::str(*c.reason) : J::nul());
    r.add("human_rc", J::integer(c.human_rc));
    r.add("human_lines", J::integer(c.human_lines));
    r.add("human_ok", J::boolean(c.human_ok));
    r.add("json_rc", J::integer(c.json_rc));
    r.add("json_ok", J::boolean(c.json_ok));
    r.add("json_keys", J::integer(c.json_keys));
    r.add("json_err", c.json_err ? J::str(*c.json_err) : J::nul());
    r.add("state_ok", J::boolean(c.state_ok));
    r.add("ok", J::boolean(c.ok));
    r.add("err", c.err ? J::str(*c.err) : J::nul());
    rows.push(r);
  }

  J d = J::obj();
  d.add("checks", rows);
  d.add("passed", J::integer(passed));
  d.add("skipped", J::integer(skipped));
  d.add("failed", J::integer(failed));
  d.add("ok", J::boolean(failed == 0));
  return d;
}

Lines render_selftest(const J& d) {
  Lines lines;
  for (const auto& r : d.find("checks")->a) {
    const std::string cmd = r.find("cmd")->s;
    const std::string status = r.get_str("status").value_or("fail");
    if (status == "pass") {
      lines.push_back(sfmt("%s: PASS (human rc=%lld, %lld lines; json rc=%lld, %lld keys)",
                           cmd.c_str(), r.find("human_rc")->i, r.find("human_lines")->i,
                           r.find("json_rc")->i, r.find("json_keys")->i));
    } else if (status == "skip") {
      lines.push_back(cmd + ": SKIP (" +
                      r.get_str("reason").value_or("optional dependency unavailable") + ")");
    } else {
      const J* err = r.find("err");
      std::string extra;
      if (err && err->t == J::STR && !err->s.empty()) extra = ", " + err->s;
      lines.push_back(sfmt("%s: FAIL (human rc=%lld; json rc=%lld%s)", cmd.c_str(),
                           r.find("human_rc")->i, r.find("json_rc")->i, extra.c_str()));
    }
  }
  const long long passed = d.get_int("passed").value_or(0);
  const long long skipped = d.get_int("skipped").value_or(0);
  const long long failed = d.get_int("failed").value_or(0);
  lines.push_back(sfmt("result: %lld passed, %lld skipped, %lld failed", passed, skipped, failed));
  lines.push_back(std::string("SELFTEST ") + (d.find("ok")->b ? "PASS" : "FAIL"));
  return lines;
}

}  // namespace hlab
