// cmd_disks.cpp - df -h for configured mounts + lsblk -P block devices.
#include "hlab.h"

namespace hlab {
namespace {

// df row: 6+ whitespace separated fields; the mount column may contain spaces
// and is the rejoined tail.
enum class DfRow { Ok, TooFewFields };
// lsblk -P is `KEY="value" KEY="value"`; a token without '=' carries no field.
enum class LsblkRow { Ok, NoPairs, EmptyLine };

struct BlockRow {
  std::string name, size, type, mount;
};

struct DfReading {
  DfRow state = DfRow::TooFewFields;
  MountFacts row;
};

struct LsblkReading {
  LsblkRow state = LsblkRow::EmptyLine;
  BlockRow row;
};

DfReading parse_df_row(const std::string& line) {
  DfReading r;
  auto f = split_ws(line);
  switch (f.size() < 6 ? DfRow::TooFewFields : DfRow::Ok) {
    case DfRow::TooFewFields: return r;
    case DfRow::Ok: break;
  }
  std::vector<std::string> tail(f.begin() + 5, f.end());
  r.row.device = f[0];
  r.row.size = f[1];
  r.row.used = f[2];
  r.row.avail = f[3];
  r.row.use_pct = f[4];
  r.row.mount = join(tail, " ");
  r.state = DfRow::Ok;
  return r;
}

LsblkReading parse_lsblk_row(const std::string& line) {
  LsblkReading r;
  std::size_t pairs = 0;
  std::string name, size, type, mount;
  std::size_t pos = 0;
  while (pos <= line.size()) {
    std::size_t sp = line.find(' ', pos);
    std::string tok = sp == std::string::npos ? line.substr(pos) : line.substr(pos, sp - pos);
    std::size_t eq = tok.find('=');
    if (eq != std::string::npos) {
      std::string k = tok.substr(0, eq);
      std::string v = strip_chars(tok.substr(eq + 1), "\"");
      ++pairs;
      if (k == "NAME") name = v;
      else if (k == "SIZE") size = v;
      else if (k == "TYPE") type = v;
      else if (k == "MOUNTPOINT") mount = v;
    }
    if (sp == std::string::npos) break;
    pos = sp + 1;
  }
  switch (pairs == 0 ? LsblkRow::NoPairs : LsblkRow::Ok) {
    case LsblkRow::NoPairs:
      r.state = LsblkRow::EmptyLine;
      return r;
    case LsblkRow::Ok:
    case LsblkRow::EmptyLine:
      break;
  }
  r.row.name = name;
  r.row.size = size;
  r.row.type = type;
  r.row.mount = mount.empty() ? "-" : mount;
  r.state = LsblkRow::Ok;
  return r;
}

}  // namespace

// Shared with `media`: one df invocation, one pass over its rows.
std::vector<MountFacts> df_mounts(const std::vector<std::string>& mounts) {
  std::vector<std::string> df_cmd = {"df", "-h"};
  for (const auto& m : mounts) df_cmd.push_back(m);
  const std::string df_out = need(df_cmd, 5);

  std::vector<MountFacts> rows;
  bool first = true;
  for (const auto& line : splitlines(py_strip(df_out))) {
    if (first) {  // header
      first = false;
      continue;
    }
    DfReading r = parse_df_row(line);
    switch (r.state) {
      case DfRow::TooFewFields: continue;
      case DfRow::Ok: break;
    }
    rows.push_back(std::move(r.row));
  }
  if (rows.empty()) throw Fail("df produced no rows");
  return rows;
}

J cmd_disks() {
  std::vector<std::string> configured_mounts = config_mounts();
  std::vector<std::string> present, missing;
  for (const auto& mount : configured_mounts) {
    if (ismount(mount)) present.push_back(mount);
    else missing.push_back(mount);
  }

  J mounts = J::arr();
  bool available = true;
  std::optional<std::string> skip_reason;
  if (!present.empty()) {
    if (!which("df")) {
      available = false;
      skip_reason = "df not found";
    } else {
      try {
        for (const auto& row : df_mounts(present)) {
          J m = J::obj();
          m.add("device", J::str(row.device));
          m.add("size", J::str(row.size));
          m.add("used", J::str(row.used));
          m.add("avail", J::str(row.avail));
          m.add("use_pct", J::str(row.use_pct));
          m.add("mount", J::str(row.mount));
          mounts.push(m);
        }
      } catch (const Fail& e) {
        available = false;
        skip_reason = e.what();
      }
    }
  }

  J blk = J::arr();
  J warnings = J::arr();
  if (!which("lsblk")) {
    warnings.push(J::str("lsblk not found"));
  } else {
    try {
      std::string blk_out = need({"lsblk", "-P", "-o", "NAME,SIZE,TYPE,MOUNTPOINT"}, 5);
      for (const auto& line : splitlines(py_strip(blk_out))) {
        LsblkReading r = parse_lsblk_row(line);
        switch (r.state) {
          case LsblkRow::EmptyLine:
          case LsblkRow::NoPairs: continue;
          case LsblkRow::Ok: break;
        }
        J b = J::obj();
        b.add("name", J::str(r.row.name));
        b.add("size", J::str(r.row.size));
        b.add("type", J::str(r.row.type));
        b.add("mount", J::str(r.row.mount));
        blk.push(b);
      }
    } catch (const Fail& e) {
      warnings.push(J::str(e.what()));
    }
  }

  J missing_arr = J::arr();
  for (const auto& mount : missing) missing_arr.push(J::str(mount));
  J configured_arr = J::arr();
  for (const auto& mount : configured_mounts) configured_arr.push(J::str(mount));

  J d = J::obj();
  d.add("mounts", mounts);
  d.add("block_devices", blk);
  d.add("missing_mounts", missing_arr);
  d.add("configured_mounts", configured_arr);
  d.add("available", J::boolean(available));
  d.add("skip_reason", skip_reason ? J::str(*skip_reason) : J::nul());
  d.add("warnings", warnings);
  return d;
}

Lines render_disks(const J& d) {
  Lines lines;
  if (d.find("mounts")->a.empty()) lines.push_back("mounts: none present");
  for (const auto& m : d.find("mounts")->a) {
    lines.push_back(m.find("mount")->s + ": " + m.find("used")->s + " used / " +
                    m.find("size")->s + ", " + m.find("avail")->s + " avail, " +
                    m.find("use_pct")->s + " (" + m.find("device")->s + ")");
  }
  for (const auto& b : d.find("block_devices")->a) {
    lines.push_back("blk " + b.find("name")->s + ": " + b.find("size")->s + " " +
                    b.find("type")->s + " " + b.find("mount")->s);
  }
  const J* missing = d.find("missing_mounts");
  if (!missing->a.empty()) {
    std::vector<std::string> names;
    names.reserve(missing->a.size());
    for (const auto& m : missing->a) names.push_back(m.s);
    lines.push_back("missing: " + join(names, " "));
  }
  const J* available = d.find("available");
  if (available && available->t == J::BOOL && !available->b) {
    lines.push_back("available: no (" + d.get_str("skip_reason").value_or("unknown") + ")");
  }
  return lines;
}

}  // namespace hlab
