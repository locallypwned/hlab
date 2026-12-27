// cmd_units.cpp - all user services: unit / load / active / sub / description.
#include "hlab.h"

namespace hlab {
namespace {

// One row of `systemctl --user list-units --no-legend`.
enum class UnitRow { Ok, TooFewFields, NotAService, BlankOrBanner, MissingFlag };

struct ServiceRow {
  std::string unit;
  std::string load;
  std::string active;
  std::string sub;
  std::string description;
};

struct UnitReading {
  UnitRow state = UnitRow::BlankOrBanner;
  ServiceRow row;
};

bool is_banner(const std::string& line) {
  return starts_with(line, "UNIT ") || starts_with(line, "0 loaded") || starts_with(line, "Legend:");
}

std::string normalize(const std::string& raw) {
  return py_strip(py_lstrip_set(py_strip(raw), "\u25cf*"));
}

UnitReading parse_unit_line(const std::string& raw) {
  UnitReading r;
  const std::string line = normalize(raw);
  if (line.empty() || is_banner(line)) {
    r.state = UnitRow::BlankOrBanner;
    return r;
  }
  auto f = split_ws(line, 4);
  if (f.size() < 4) {
    r.state = UnitRow::TooFewFields;
    return r;
  }
  if (!ends_with(f[0], ".service")) {
    r.state = UnitRow::NotAService;
    return r;
  }
  r.row.unit = f[0];
  r.row.load = f[1];
  r.row.active = f[2];
  r.row.sub = f[3];
  r.row.description = f.size() > 4 ? py_strip(f[4]) : std::string();
  r.state = UnitRow::Ok;
  return r;
}

}  // namespace

J cmd_units() {
  auto unavailable = [](const std::string& reason) {
    J counts = J::obj();
    counts.add("total", J::integer(0));
    counts.add("active", J::integer(0));
    counts.add("failed", J::integer(0));
    counts.add("inactive", J::integer(0));
    J d = J::obj();
    d.add("counts", counts);
    d.add("failed", J::arr());
    d.add("services", J::arr());
    d.add("available", J::boolean(false));
    d.add("error", J::str(reason));
    d.add("skip_reason", J::str(reason));
    return d;
  };
  if (!which("systemctl")) return unavailable("systemctl not found");
  std::string out;
  try {
    out = need({"systemctl", "--user", "--no-pager", "--no-legend", "list-units",
                "--type=service", "--all"},
               10);
  } catch (const Fail& e) {
    return unavailable(e.what());
  }

  std::vector<ServiceRow> services;
  long long active = 0;
  std::vector<ServiceRow> failed;

  for (const auto& line : splitlines(out)) {
    UnitReading r = parse_unit_line(line);
    switch (r.state) {
      case UnitRow::BlankOrBanner:
      case UnitRow::TooFewFields:
      case UnitRow::NotAService:
      case UnitRow::MissingFlag: continue;
      case UnitRow::Ok: break;
    }
    if (r.row.active == "active") ++active;
    if (r.row.active == "failed" || r.row.sub == "failed") failed.push_back(r.row);
    services.push_back(std::move(r.row));
  }

  J counts = J::obj();
  counts.add("total", J::integer(static_cast<long long>(services.size())));
  counts.add("active", J::integer(active));
  counts.add("failed", J::integer(static_cast<long long>(failed.size())));
  counts.add("inactive", J::integer(static_cast<long long>(services.size()) - active));

  auto to_json = [](const ServiceRow& s) {
    J o = J::obj();
    o.add("unit", J::str(s.unit));
    o.add("load", J::str(s.load));
    o.add("active", J::str(s.active));
    o.add("sub", J::str(s.sub));
    o.add("description", J::str(s.description));
    return o;
  };

  J failed_arr = J::arr();
  for (const auto& s : failed) failed_arr.push(to_json(s));
  J services_arr = J::arr();
  for (const auto& s : services) services_arr.push(to_json(s));

  J d = J::obj();
  d.add("counts", counts);
  d.add("failed", failed_arr);
  d.add("services", services_arr);
  d.add("available", J::boolean(true));
  d.add("error", J::nul());
  d.add("skip_reason", J::nul());
  return d;
}

Lines render_units(const J& d) {
  const J* available = d.find("available");
  if (available && available->t == J::BOOL && !available->b) {
    return {"units: unavailable (" + d.get_str("error").value_or("unknown") + ")"};
  }
  Lines lines;
  const J* c = d.find("counts");
  lines.push_back(sfmt("user services: %lld total, %lld active, %lld failed",
                       c->get_int("total").value_or(0), c->get_int("active").value_or(0),
                       c->get_int("failed").value_or(0)));
  for (const auto& s : d.find("services")->a) {
    lines.push_back(s.find("unit")->s + ": " + s.find("active")->s + " " + s.find("sub")->s +
                    " (" + s.find("description")->s + ")");
  }
  return lines;
}

}  // namespace hlab
