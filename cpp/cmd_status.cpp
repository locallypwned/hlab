// cmd_status.cpp - host/kernel/uptime/load/RAM/swap + the GPU one-liner.
#include <sys/utsname.h>

#include <map>

#include "hlab.h"

namespace hlab {
namespace {

// Line states for the /proc readers, so a malformed kernel line ends in a
// named state instead of a silently zeroed field.
enum class MeminfoLine { Ok, MissingColon, MissingValue, NotNumeric };
enum class UptimeField { Seconds, Rest };
enum class LoadField { One, Five, Fifteen, Rest };

struct Machine {
  std::string sysname;
  std::string release;
  std::string nodename;
};

Machine machine_info() {
  struct utsname u {};
  if (uname(&u) != 0) throw Fail("uname failed");
  Machine m;
  m.sysname = u.sysname;
  m.release = u.release;
  m.nodename = u.nodename;
  return m;
}

double read_uptime() {
  std::string text;
  if (!slurp("/proc/uptime", text)) throw Fail("cannot read /proc/uptime");
  auto fields = split_ws(text);
  switch (UptimeField st = fields.empty() ? UptimeField::Rest : UptimeField::Seconds; st) {
    case UptimeField::Seconds: {
      auto v = to_float(fields[0]);
      if (!v) throw Fail("cannot parse /proc/uptime");
      return *v;
    }
    case UptimeField::Rest:
      break;
  }
  throw Fail("cannot parse /proc/uptime");
}

void read_load(double out[3]) {
  std::string text;
  if (!slurp("/proc/loadavg", text)) throw Fail("cannot read /proc/loadavg");
  auto f = split_ws(text);
  LoadField st = LoadField::One;
  int seen = 0;
  for (const auto& tok : f) {
    switch (st) {
      case LoadField::One:
        out[0] = to_float(tok).value_or(0.0);
        st = LoadField::Five;
        ++seen;
        break;
      case LoadField::Five:
        out[1] = to_float(tok).value_or(0.0);
        st = LoadField::Fifteen;
        ++seen;
        break;
      case LoadField::Fifteen:
        out[2] = to_float(tok).value_or(0.0);
        st = LoadField::Rest;
        ++seen;
        break;
      case LoadField::Rest: break;
    }
  }
  if (seen < 3) throw Fail("cannot parse /proc/loadavg");
}

std::map<std::string, long long> read_meminfo() {
  std::string text;
  if (!slurp("/proc/meminfo", text)) throw Fail("cannot read /proc/meminfo");
  std::map<std::string, long long> mem;
  for (const auto& line : splitlines(text)) {
    std::size_t colon = line.find(':');
    MeminfoLine st = MeminfoLine::Ok;
    std::string key, rest;
    if (colon == std::string::npos) {
      st = MeminfoLine::MissingColon;
    } else {
      key = line.substr(0, colon);
      rest = line.substr(colon + 1);
    }
    std::string value;
    if (st == MeminfoLine::Ok) {
      auto fields = split_ws(rest);
      if (fields.empty()) st = MeminfoLine::MissingValue;
      else value = fields[0];
    }
    long long n = 0;
    if (st == MeminfoLine::Ok) {
      auto parsed = to_int(value);
      if (!parsed) st = MeminfoLine::NotNumeric;
      else n = *parsed;
    }
    switch (st) {
      case MeminfoLine::Ok: mem[key] = n * 1024; break;  // kB -> bytes
      case MeminfoLine::MissingColon:
      case MeminfoLine::MissingValue:
      case MeminfoLine::NotNumeric:
        // The Python indexes the split unconditionally and would die here; a
        // named failure keeps the contract (exit 1 with a message).
        throw Fail("unexpected /proc/meminfo line: " + line);
    }
  }
  return mem;
}

long long mem_required(const std::map<std::string, long long>& mem, const std::string& key) {
  auto it = mem.find(key);
  if (it == mem.end()) throw Fail("/proc/meminfo lacks " + key);
  return it->second;
}

}  // namespace

J cmd_status() {
  Machine mach = machine_info();
  double up_s = read_uptime();
  double load[3] = {0.0, 0.0, 0.0};
  read_load(load);
  auto mem = read_meminfo();

  long long mem_total = mem_required(mem, "MemTotal");
  long long mem_avail = mem_required(mem, "MemAvailable");
  auto swap_it = mem.find("SwapTotal");
  long long swap_total = swap_it == mem.end() ? 0 : swap_it->second;
  auto free_it = mem.find("SwapFree");
  long long swap_free = free_it == mem.end() ? 0 : free_it->second;

  J load_arr = J::arr();
  load_arr.push(J::flt(py_round(load[0], 2)));
  load_arr.push(J::flt(py_round(load[1], 2)));
  load_arr.push(J::flt(py_round(load[2], 2)));

  J mem_obj = J::obj();
  mem_obj.add("total_bytes", J::integer(mem_total));
  mem_obj.add("used_bytes", J::integer(mem_total - mem_avail));
  mem_obj.add("available_bytes", J::integer(mem_avail));

  J swap_obj = J::obj();
  swap_obj.add("total_bytes", J::integer(swap_total));
  swap_obj.add("used_bytes", J::integer(swap_total - swap_free));

  J d = J::obj();
  d.add("host", J::str(mach.nodename));
  d.add("kernel", J::str(mach.sysname + " " + mach.release));
  d.add("uptime_s", J::integer(static_cast<long long>(up_s)));
  d.add("uptime", J::str(fmt_dur(up_s)));
  d.add("load", load_arr);
  d.add("mem", mem_obj);
  d.add("swap", swap_obj);
  try {
    d.add("gpu", gpu_data());
  } catch (const Fail& e) {
    J gpu = J::obj();
    gpu.add("available", J::boolean(false));
    gpu.add("error", J::str(e.what()));
    gpu.add("skip_reason", J::str(e.what()));
    d.add("gpu", gpu);
  }
  return d;
}

Lines render_status(const J& d) {
  Lines lines;
  const J* mem = d.find("mem");
  const J* sw = d.find("swap");
  const J* g = d.find("gpu");
  const J* load = d.find("load");

  lines.push_back("host: " + d.find("host")->s);
  lines.push_back("kernel: " + d.find("kernel")->s);
  lines.push_back("uptime: " + d.find("uptime")->s);
  lines.push_back(sfmt("load: %.2f %.2f %.2f", load->a[0].as_double(), load->a[1].as_double(),
                       load->a[2].as_double()));
  lines.push_back(sfmt("mem: %.1f GiB used, %.1f GiB avail, %.1f GiB total",
                       gib(mem->get_int("used_bytes").value_or(0)),
                       gib(mem->get_int("available_bytes").value_or(0)),
                       gib(mem->get_int("total_bytes").value_or(0))));
  lines.push_back(sfmt("swap: %.1f GiB used / %.1f GiB", gib(sw->get_int("used_bytes").value_or(0)),
                       gib(sw->get_int("total_bytes").value_or(0))));
  const J* gpu_available = g->find("available");
  if (gpu_available && gpu_available->t == J::BOOL && !gpu_available->b) {
    lines.push_back("gpu: unavailable (" + g->get_str("error").value_or("unknown") + ")");
  } else {
    lines.push_back(sfmt("gpu: %s %lld/%lld MiB, util %lld%%, %lldC", g->find("name")->s.c_str(),
                         g->get_int("vram_used_mib").value_or(0),
                         g->get_int("vram_total_mib").value_or(0),
                         g->get_int("util_pct").value_or(0), g->get_int("temp_c").value_or(0)));
  }
  return lines;
}

}  // namespace hlab
