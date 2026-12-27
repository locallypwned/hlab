// cmd_services.cpp - configured user/system units and all_active derived
// from those same per-unit states.
#include "hlab.h"

namespace hlab {
namespace {

// Per-unit state, shared by the human line, the JSON value and all_active.
enum class UnitState { Active, Inactive, Failed, Activating, Deactivating, Reloading, Unknown };

UnitState classify(const std::string& raw) {
  if (raw == "active") return UnitState::Active;
  if (raw == "inactive") return UnitState::Inactive;
  if (raw == "failed") return UnitState::Failed;
  if (raw == "activating") return UnitState::Activating;
  if (raw == "deactivating") return UnitState::Deactivating;
  if (raw == "reloading") return UnitState::Reloading;
  return UnitState::Unknown;
}

struct UnitReading {
  std::string name;
  std::string raw;  // the exact word systemctl printed (JSON value)
  UnitState state = UnitState::Unknown;
};

bool all_active(const std::vector<UnitReading>& units) {
  for (const auto& u : units)
    if (u.state != UnitState::Active) return false;
  return true;
}

}  // namespace

J cmd_services() {
  std::vector<std::string> user_units = config_user_units();
  std::vector<std::string> system_units = config_system_units();
  bool configured = !user_units.empty() || !system_units.empty();
  bool available = true;
  std::optional<std::string> skip_reason;
  std::vector<UnitReading> units;

  if (configured && !which("systemctl")) {
    available = false;
    skip_reason = "systemctl not found";
    for (const auto& unit : user_units) units.push_back({unit, "unknown", UnitState::Unknown});
    for (const auto& unit : system_units) units.push_back({unit, "unknown", UnitState::Unknown});
  } else {
    if (!user_units.empty()) {
      std::vector<std::string> user_cmd = {"systemctl", "--user", "is-active"};
      for (const auto& unit : user_units) user_cmd.push_back(unit);
      RC user_rc = run(user_cmd, 5);
      auto states = splitlines(py_strip(user_rc.out));
      if (states.size() != user_units.size()) {
        available = false;
        std::string blurb = py_strip(user_rc.out + user_rc.err).substr(0, 200);
        skip_reason = sfmt("systemctl --user is-active returned %zu lines: '%s'", states.size(),
                           blurb.c_str());
        for (const auto& unit : user_units) {
          units.push_back({unit, "unknown", UnitState::Unknown});
        }
      } else {
        for (std::size_t i = 0; i < user_units.size(); ++i) {
          std::string state = py_strip(states[i]);
          units.push_back({user_units[i], state, classify(state)});
        }
      }
    }
    for (const auto& unit : system_units) {
      RC r = run({"systemctl", "is-active", unit}, 5);
      std::string state = py_strip(r.out);
      if (state.empty()) {
        available = false;
        if (!skip_reason) {
          skip_reason = "could not read state of system unit '" + unit + "': '" +
                        py_strip(r.err).substr(0, 160) + "'";
        }
        units.push_back({unit, "unknown", UnitState::Unknown});
      } else {
        units.push_back({unit, state, classify(state)});
      }
    }
  }

  J units_obj = J::obj();
  for (const auto& unit : units) units_obj.add(unit.name, J::str(unit.raw));
  J user_arr = J::arr();
  for (const auto& unit : user_units) user_arr.push(J::str(unit));
  J system_arr = J::arr();
  for (const auto& unit : system_units) system_arr.push(J::str(unit));
  J scope = J::obj();
  scope.add("user", user_arr);
  scope.add("system", system_arr);

  J d = J::obj();
  d.add("units", units_obj);
  d.add("scope", scope);
  d.add("configured", J::boolean(configured));
  d.add("available", J::boolean(available));
  d.add("skip_reason", skip_reason ? J::str(*skip_reason) : J::nul());
  d.add("all_active", J::boolean(configured && available && all_active(units)));
  return d;
}

Lines render_services(const J& d) {
  Lines lines;
  const J* configured = d.find("configured");
  if (configured && configured->t == J::BOOL && !configured->b) {
    lines.push_back("units: not configured");
  }
  const J* units = d.find("units");
  for (const auto& kv : units->o) lines.push_back("unit " + kv.first + ": " + kv.second.s);
  const J* available = d.find("available");
  if (available && available->t == J::BOOL && !available->b) {
    lines.push_back("available: no (" + d.get_str("skip_reason").value_or("unknown") + ")");
  }
  lines.push_back(std::string("all_active: ") + (d.find("all_active")->b ? "yes" : "no"));
  return lines;
}

}  // namespace hlab
