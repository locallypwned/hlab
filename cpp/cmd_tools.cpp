// cmd_tools.cpp - state of configured on-demand tool services.
//
// This subcommand holds the most implicit logic in the Python, so it is spelled
// out as states:
//   ToolState   - what systemctl says the unit is doing (Active is the only
//                 state that gets a cgroup/VRAM read)
//   HealthState - a live /health probe
//   LastUse     - where the "last use" number came from: the stamp file, the
//                 unit's ActiveEnterTimestamp, or nowhere at all
//   VramVerdict - how the GPU memory for an active unit was attributed
#include <map>

#include "hlab.h"

namespace hlab {
namespace {

// Generic idle-stop reporting limit.
const int kIdleLimitS = 600;

const char* const kVramNote =
    "nvidia-smi --query-compute-apps pid/used_memory, matched to the unit's cgroup "
    "pids: per-process is exact for a unit, but the GPU total exceeds the sum by CUDA "
    "context + driver overhead";

enum class ToolState { Active, Inactive, Failed, Activating, Deactivating, Reloading, Unknown };
enum class HealthState { Ok, Down };
enum class LastUse { StampAge, UnitStartAge, Unknown };
enum class VramVerdict { Single, Summed, Unattributed, SmiUnreadable };

ToolState classify_tool(const std::string& raw) {
  if (raw == "active") return ToolState::Active;
  if (raw == "inactive") return ToolState::Inactive;
  if (raw == "failed") return ToolState::Failed;
  if (raw == "activating") return ToolState::Activating;
  if (raw == "deactivating") return ToolState::Deactivating;
  if (raw == "reloading") return ToolState::Reloading;
  return ToolState::Unknown;
}

struct LastUseReading {
  LastUse state = LastUse::Unknown;
  std::optional<long long> age_s;
};

struct ToolReading {
  std::string name;
  std::string unit;
  int port = 0;
  std::string active_state;  // verbatim systemctl word
  ToolState state = ToolState::Unknown;
  HealthState health = HealthState::Down;
  Probe probe;
  LastUseReading last_use;
  std::optional<long long> stop_in_s;
  std::vector<int> pids;
  VramVerdict vram = VramVerdict::Unattributed;
  std::optional<long long> vram_mib;
  std::string vram_note;
};

// <state-dir>/<tool>.stamp, digits only; digits -> age.
LastUseReading stamp_age(const std::string& name, const std::string& state_dir, double now) {
  LastUseReading r;
  std::string content;
  if (!slurp(state_dir + "/" + name + ".stamp", content)) return r;
  std::string digits;
  for (char c : content)
    if (c >= '0' && c <= '9') digits += c;
  if (digits.empty()) return r;
  r.age_s = static_cast<long long>(now) - std::stoll(digits);
  r.state = LastUse::StampAge;
  return r;
}

// systemctl --user show -p ActiveEnterTimestamp --value, then `date -d`.
LastUseReading unit_start_age(const std::string& unit, double now) {
  LastUseReading r;
  RC show = run({"systemctl", "--user", "show", "-p", "ActiveEnterTimestamp", "--value", unit}, 5);
  std::string ts = py_strip(show.out);
  if (show.rc != 0 || ts.empty()) return r;
  RC epoch = run({"date", "-d", ts, "+%s"}, 5);
  std::string text = py_strip(epoch.out);
  if (epoch.rc != 0 || !is_digits(text)) return r;
  r.age_s = static_cast<long long>(now) - std::stoll(text);
  r.state = LastUse::UnitStartAge;
  return r;
}

// pids in the unit's cgroup, falling back to MainPID; empty when the unit is down.
std::vector<int> unit_pids(const std::string& unit) {
  std::vector<int> pids;
  RC rc = run({"systemctl", "--user", "show", "-p", "ControlGroup", "-p", "MainPID", unit}, 5);
  if (rc.rc != 0) return pids;
  std::string cg, main_pid;
  for (const auto& line : splitlines(rc.out)) {
    std::size_t eq = line.find('=');
    if (eq == std::string::npos) continue;
    std::string k = line.substr(0, eq);
    std::string v = py_strip(line.substr(eq + 1));
    if (k == "ControlGroup") cg = v;
    else if (k == "MainPID") main_pid = v;
  }
  if (!cg.empty()) {
    std::string content;
    if (slurp("/sys/fs/cgroup" + cg + "/cgroup.procs", content)) {
      for (const auto& tok : split_ws(content)) {
        auto v = to_int(tok);
        if (v) pids.push_back(static_cast<int>(*v));
      }
    }
  }
  if (pids.empty() && is_digits(main_pid)) {
    auto v = to_int(main_pid);
    if (v && *v > 0) pids.push_back(static_cast<int>(*v));
  }
  return pids;
}

// pid -> MiB resident from nvidia-smi compute apps; nullopt when unreadable.
std::optional<std::map<int, long long>> gpu_procs() {
  if (!which("nvidia-smi")) return std::nullopt;
  RC rc = run({"nvidia-smi", "--query-compute-apps=pid,used_memory", "--format=csv,noheader,nounits"},
              5);
  if (rc.rc != 0) return std::nullopt;
  std::map<int, long long> procs;
  for (const auto& line : splitlines(py_strip(rc.out))) {
    std::vector<std::string> f;
    std::size_t pos = 0;
    while (true) {
      std::size_t comma = line.find(',', pos);
      if (comma == std::string::npos) {
        f.push_back(py_strip(line.substr(pos)));
        break;
      }
      f.push_back(py_strip(line.substr(pos, comma - pos)));
      pos = comma + 1;
    }
    if (f.size() < 2) continue;
    auto pid = to_int(f[0]);
    auto mib = to_int(f[1]);
    if (!pid || !mib) continue;
    procs[static_cast<int>(*pid)] = *mib;
  }
  return procs;
}

std::string age_text(const std::optional<long long>& age) {
  if (!age) return "unknown";
  return fmt_dur(static_cast<double>(*age)) + " ago";
}

}  // namespace

J cmd_tools() {
  std::vector<ToolConfig> configured_tools = config_tools();
  std::string state_dir = config_tool_state_dir();
  bool systemctl_available = which("systemctl");
  const double now = epoch_s();
  auto gpu = gpu_procs();

  std::vector<ToolReading> rows;
  rows.reserve(configured_tools.size());

  for (const auto& spec : configured_tools) {
    ToolReading r;
    r.name = spec.name;
    r.unit = spec.unit;
    r.port = spec.port;

    if (systemctl_available) {
      RC rc = run({"systemctl", "--user", "is-active", r.unit}, 5);
      r.active_state = py_strip(rc.out);
    }
    if (r.active_state.empty()) r.active_state = "unknown";
    r.state = classify_tool(r.active_state);

    r.probe = probe_url(sfmt("http://127.0.0.1:%d/health", r.port), 2.0);
    r.health = r.probe.up ? HealthState::Ok : HealthState::Down;

    r.last_use = stamp_age(r.name, state_dir, now);
    if (r.last_use.state == LastUse::Unknown && r.state == ToolState::Active) {
      r.last_use = unit_start_age(r.unit, now);
    }

    if (r.state == ToolState::Active) {
      if (r.last_use.age_s) r.stop_in_s = kIdleLimitS - *r.last_use.age_s;
      r.pids = unit_pids(r.unit);
      switch (gpu ? VramVerdict::Single : VramVerdict::SmiUnreadable) {
        case VramVerdict::SmiUnreadable:
          r.vram = VramVerdict::SmiUnreadable;
          r.vram_note = "nvidia-smi unreadable; no per-process attribution";
          break;
        case VramVerdict::Single: {
          std::vector<long long> mine;
          for (int pid : r.pids) {
            auto it = gpu->find(pid);
            if (it != gpu->end()) mine.push_back(it->second);
          }
          if (mine.size() == 1) {
            r.vram = VramVerdict::Single;
            r.vram_mib = mine.front();
          } else if (!mine.empty()) {
            long long sum = 0;
            for (long long m : mine) sum += m;
            r.vram = VramVerdict::Summed;
            r.vram_mib = sum;
            r.vram_note = sfmt("summed over %zu pids in the unit cgroup", mine.size());
          } else {
            r.vram = VramVerdict::Unattributed;
            r.vram_note = "unit active but no nvidia-smi compute app matches its pids " +
                          (r.pids.empty() ? std::string("-") : py_list_repr(r.pids));
          }
          break;
        }
        case VramVerdict::Summed:
        case VramVerdict::Unattributed:
          break;
      }
    }
    rows.push_back(std::move(r));
  }

  J tools = J::arr();
  long long active_count = 0;
  for (const auto& r : rows) {
    if (r.state == ToolState::Active) ++active_count;
    J o = J::obj();
    o.add("name", J::str(r.name));
    o.add("unit", J::str(r.unit));
    o.add("port", J::integer(r.port));
    o.add("active_state", J::str(r.active_state));
    o.add("health", J::str(r.health == HealthState::Ok ? "ok" : "down"));
    if (r.health == HealthState::Ok) {
      o.add("latency_ms", J::flt(r.probe.latency_ms));
      o.add("error", J::nul());
    } else {
      o.add("latency_ms", J::nul());
      std::string reason = (r.probe.error && !r.probe.error->empty())
                               ? *r.probe.error
                               : "http " + py_str(r.probe.http_status);
      o.add("error", J::str(reason));
    }
    o.add("last_use_age_s", r.last_use.age_s ? J::integer(*r.last_use.age_s) : J::nul());
    switch (r.last_use.state) {
      case LastUse::StampAge: o.add("last_use_source", J::str("stamp")); break;
      case LastUse::UnitStartAge: o.add("last_use_source", J::str("unit_start")); break;
      case LastUse::Unknown: o.add("last_use_source", J::nul()); break;
    }
    if (r.state == ToolState::Active) {
      o.add("stop_in_s", r.stop_in_s ? J::integer(*r.stop_in_s) : J::nul());
      J pids = J::arr();
      for (int pid : r.pids) pids.push(J::integer(pid));
      o.add("pids", pids);
      switch (r.vram) {
        case VramVerdict::Single:
        case VramVerdict::Summed: o.add("vram_mib", J::integer(*r.vram_mib)); break;
        case VramVerdict::Unattributed:
        case VramVerdict::SmiUnreadable: o.add("vram_mib", J::nul()); break;
      }
      if (!r.vram_note.empty()) o.add("vram_note", J::str(r.vram_note));
    }
    tools.push(o);
  }

  J d = J::obj();
  d.add("idle_limit_s", J::integer(kIdleLimitS));
  d.add("active_count", J::integer(active_count));
  d.add("tools", tools);
  d.add("vram_attribution", J::str(kVramNote));
  bool configured = !configured_tools.empty();
  bool available = !configured || systemctl_available;
  d.add("configured", J::boolean(configured));
  d.add("available", J::boolean(available));
  d.add("skip_reason", available ? J::nul() : J::str("systemctl not found"));
  return d;
}

Lines render_tools(const J& d) {
  Lines lines;
  const J* tools = d.find("tools");
  lines.push_back(sfmt("tools: %zu (%lld active, idle stop at %llds)", tools->a.size(),
                       d.get_int("active_count").value_or(0),
                       d.get_int("idle_limit_s").value_or(0)));
  const J* configured = d.find("configured");
  if (configured && configured->t == J::BOOL && !configured->b) {
    lines.push_back("tools: not configured");
  }
  for (const auto& t : tools->a) {
    const std::string state = t.find("active_state")->s;
    const bool ok = t.find("health")->s == "ok";
    std::string joined = state + " :" + std::to_string(t.find("port")->i);
    if (ok) {
      joined += sfmt(", health ok %.1f ms", t.find("latency_ms")->as_double());
    } else {
      const J* err = t.find("error");
      joined += ", health down (" + ((err->t == J::STR && !err->s.empty()) ? err->s : "-") + ")";
    }
    if (state == "active") {
      const J* vram = t.find("vram_mib");
      if (vram->t != J::INT) {
        joined += ", vram unattributed";
      } else {
        const J* pids = t.find("pids");
        std::vector<std::string> names;
        names.reserve(pids->a.size());
        for (const auto& p : pids->a) names.push_back(std::to_string(p.i));
        joined += sfmt(", vram %lld MiB pid %s", vram->i,
                       names.empty() ? "-" : join(names, ",").c_str());
      }
      const J* stop = t.find("stop_in_s");
      if (stop->t != J::INT) joined += ", stop_in unknown";
      else joined += sfmt(", stop_in %llds", stop->i);
    }
    const J* age = t.find("last_use_age_s");
    joined += ", last_use " + age_text(age->t == J::INT ? std::optional<long long>(age->i) : std::nullopt);
    lines.push_back(t.find("name")->s + ": " + joined);
  }
  bool any_note = false;
  for (const auto& t : tools->a) {
    const J* note = t.find("vram_note");
    if (note && note->t == J::STR && !note->s.empty()) any_note = true;
  }
  switch (any_note ? 1 : 0) {
    case 1:
      for (const auto& t : tools->a) {
        const J* note = t.find("vram_note");
        if (note && note->t == J::STR && !note->s.empty()) {
          lines.push_back("note " + t.find("name")->s + ": " + note->s);
        }
      }
      break;
    case 0: break;
  }
  return lines;
}

}  // namespace hlab
