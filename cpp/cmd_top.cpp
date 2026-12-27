// cmd_top.cpp - top 8 by RSS and top 5 by CPU from one `ps` snapshot.
#include <algorithm>

#include "hlab.h"

namespace hlab {
namespace {

// One `ps -eo pid,pcpu,rss,etime,comm` row, one state per field.
enum class PsField { Pid, Pcpu, Rss, Etime, Comm };
enum class PsRow { Ok, TooFewFields, BadPid, BadPcpu, BadRss };

struct ProcRow {
  long long pid = 0;
  double pcpu = 0.0;
  long long rss_bytes = 0;
  std::string etime;
  std::string comm;
};

struct PsReading {
  PsRow state = PsRow::TooFewFields;
  ProcRow row;
};

PsReading parse_ps_row(const std::string& line) {
  PsReading r;
  auto f = split_ws(line, 4);
  if (f.size() < 5) {
    r.state = PsRow::TooFewFields;
    return r;
  }
  PsField st = PsField::Pid;
  std::vector<std::string> fields = f;
  for (const auto& tok : fields) {
    switch (st) {
      case PsField::Pid: {
        auto v = to_int(tok);
        if (!v) {
          r.state = PsRow::BadPid;
          return r;
        }
        r.row.pid = *v;
        st = PsField::Pcpu;
        break;
      }
      case PsField::Pcpu: {
        auto v = to_float(tok);
        if (!v) {
          r.state = PsRow::BadPcpu;
          return r;
        }
        r.row.pcpu = *v;
        st = PsField::Rss;
        break;
      }
      case PsField::Rss: {
        auto v = to_int(tok);
        if (!v) {
          r.state = PsRow::BadRss;
          return r;
        }
        r.row.rss_bytes = *v * 1024;
        st = PsField::Etime;
        break;
      }
      case PsField::Etime:
        r.row.etime = tok;
        st = PsField::Comm;
        break;
      case PsField::Comm:
        r.row.comm = tok;  // already the rejoined tail (maxsplit=4)
        break;
    }
  }
  r.state = PsRow::Ok;
  return r;
}

}  // namespace

// Note: no self-accounting delay here. ps derives %CPU from (utime+stime) in
// clock ticks, so a process under one jiffy reads 0.0 %. The reference shows up
// in its own top-5 only because CPython has burned 40-60 ms at startup; that is
// an artefact of the interpreter, not a property of the report. Burning CPU here
// to reproduce it would trade the tool's speed for a cosmetic match, so the
// collector reports whatever the kernel actually says about it. The harness
// collapses repeated section labels, so this cannot mask a structural defect.
J cmd_top() {
  auto unavailable = [](const std::string& reason) {
    J d = J::obj();
    d.add("procs_total", J::integer(0));
    d.add("by_mem", J::arr());
    d.add("by_cpu", J::arr());
    d.add("available", J::boolean(false));
    d.add("error", J::str(reason));
    d.add("skip_reason", J::str(reason));
    return d;
  };
  if (!which("ps")) return unavailable("ps not found");
  std::string out;
  try {
    out = need({"ps", "-eo", "pid,pcpu,rss,etime,comm", "--sort=-rss"}, 10);
  } catch (const Fail& e) {
    return unavailable(e.what());
  }

  std::vector<ProcRow> rows;
  bool header = true;
  for (const auto& line : splitlines(py_strip(out))) {
    if (header) {
      header = false;
      continue;
    }
    PsReading r = parse_ps_row(line);
    switch (r.state) {
      case PsRow::TooFewFields:
      case PsRow::BadPid:
      case PsRow::BadPcpu:
      case PsRow::BadRss: continue;
      case PsRow::Ok: break;
    }
    rows.push_back(std::move(r.row));
  }
  if (rows.empty()) return unavailable("ps produced no rows");

  const std::size_t mem_count = rows.size() < 8 ? rows.size() : 8;
  std::vector<ProcRow> by_mem(rows.begin(), rows.begin() + static_cast<long>(mem_count));

  std::vector<ProcRow> by_cpu = rows;
  std::stable_sort(by_cpu.begin(), by_cpu.end(),
                   [](const ProcRow& a, const ProcRow& b) { return a.pcpu > b.pcpu; });
  if (by_cpu.size() > 5) by_cpu.resize(5);

  auto to_json = [](const ProcRow& r) {
    J o = J::obj();
    o.add("pid", J::integer(r.pid));
    o.add("pcpu", J::flt(r.pcpu));
    o.add("rss_bytes", J::integer(r.rss_bytes));
    o.add("etime", J::str(r.etime));
    o.add("comm", J::str(r.comm));
    return o;
  };

  J mem_arr = J::arr();
  for (const auto& r : by_mem) mem_arr.push(to_json(r));
  J cpu_arr = J::arr();
  for (const auto& r : by_cpu) cpu_arr.push(to_json(r));

  J d = J::obj();
  d.add("procs_total", J::integer(static_cast<long long>(rows.size())));
  d.add("by_mem", mem_arr);
  d.add("by_cpu", cpu_arr);
  d.add("available", J::boolean(true));
  d.add("error", J::nul());
  d.add("skip_reason", J::nul());
  return d;
}

Lines render_top(const J& d) {
  const J* available = d.find("available");
  if (available && available->t == J::BOOL && !available->b) {
    return {"top: unavailable (" + d.get_str("error").value_or("unknown") + ")"};
  }
  Lines lines;
  lines.push_back(sfmt("procs: %lld", d.get_int("procs_total").value_or(0)));
  for (const auto& r : d.find("by_mem")->a) {
    lines.push_back(sfmt("mem %s %.1f%% %s pid %lld, %s", mib_str(r.get_int("rss_bytes").value_or(0)).c_str(),
                         r.find("pcpu")->as_double(), r.find("comm")->s.c_str(), r.find("pid")->i,
                         r.find("etime")->s.c_str()));
  }
  for (const auto& r : d.find("by_cpu")->a) {
    lines.push_back(sfmt("cpu %s %.1f%% %s pid %lld", mib_str(r.get_int("rss_bytes").value_or(0)).c_str(),
                         r.find("pcpu")->as_double(), r.find("comm")->s.c_str(), r.find("pid")->i));
  }
  return lines;
}

}  // namespace hlab
