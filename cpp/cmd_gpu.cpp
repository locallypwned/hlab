// cmd_gpu.cpp - nvidia-smi query-gpu row, shared by `gpu` and `status`.
#include "hlab.h"

namespace hlab {
namespace {

// One row of the csv,noheader,nounits query: exactly 5 fields.
enum class GpuField { Name, MemUsed, MemTotal, Util, Temp, Extra };
enum class GpuRow { Complete, Short };

struct GpuReading {
  GpuRow state = GpuRow::Short;
  std::string name;
  long long used = 0;
  long long total = 0;
  long long util = 0;
  long long temp = 0;
};

GpuReading parse_gpu_row(const std::string& raw_line) {
  GpuReading r;

  // Python splits on ',' then strips each part.
  std::vector<std::string> parts;
  std::string cur;
  GpuField st = GpuField::Name;
  for (std::size_t i = 0; i <= raw_line.size(); ++i) {
    bool end = i == raw_line.size() || raw_line[i] == ',';
    if (!end) {
      cur += raw_line[i];
      continue;
    }
    switch (st) {
      case GpuField::Name:
        r.name = py_strip(cur);
        st = GpuField::MemUsed;
        break;
      case GpuField::MemUsed:
        r.used = to_int(py_strip(cur)).value_or(0);
        st = GpuField::MemTotal;
        break;
      case GpuField::MemTotal:
        r.total = to_int(py_strip(cur)).value_or(0);
        st = GpuField::Util;
        break;
      case GpuField::Util:
        r.util = to_int(py_strip(cur)).value_or(0);
        st = GpuField::Temp;
        break;
      case GpuField::Temp:
        r.temp = to_int(py_strip(cur)).value_or(0);
        st = GpuField::Extra;
        break;
      case GpuField::Extra: break;
    }
    parts.push_back(cur);
    cur.clear();
  }
  r.state = parts.size() >= 5 ? GpuRow::Complete : GpuRow::Short;
  return r;
}

std::string first_line(const std::string& text) {
  std::string t = py_strip(text);
  if (t.empty()) return std::string();
  auto lines = splitlines(t);
  return lines.empty() ? std::string() : lines[0];
}

}  // namespace

J gpu_data() {
  if (!which("nvidia-smi")) throw Fail("nvidia-smi not found");
  std::string out = need({"nvidia-smi",
                          "--query-gpu=name,memory.used,memory.total,utilization.gpu,temperature.gpu",
                          "--format=csv,noheader,nounits"},
                         5);
  std::string line = first_line(out);
  GpuReading r = parse_gpu_row(line);
  switch (r.state) {
    case GpuRow::Short:
      throw Fail("unexpected nvidia-smi output: '" + line + "'");
    case GpuRow::Complete: break;
  }
  J d = J::obj();
  d.add("name", J::str(r.name));
  d.add("vram_used_mib", J::integer(r.used));
  d.add("vram_total_mib", J::integer(r.total));
  d.add("util_pct", J::integer(r.util));
  d.add("temp_c", J::integer(r.temp));
  return d;
}

J cmd_gpu() {
  try {
    J d = gpu_data();
    d.add("available", J::boolean(true));
    d.add("error", J::nul());
    d.add("skip_reason", J::nul());
    return d;
  } catch (const Fail& e) {
    J d = J::obj();
    d.add("name", J::nul());
    d.add("vram_used_mib", J::nul());
    d.add("vram_total_mib", J::nul());
    d.add("util_pct", J::nul());
    d.add("temp_c", J::nul());
    d.add("available", J::boolean(false));
    d.add("error", J::str(e.what()));
    d.add("skip_reason", J::str(e.what()));
    return d;
  }
}

Lines render_gpu(const J& d) {
  const J* available = d.find("available");
  if (available && available->t == J::BOOL && !available->b) {
    return {"gpu: unavailable (" + d.get_str("error").value_or("unknown") + ")"};
  }
  Lines lines;
  lines.push_back("name: " + d.find("name")->s);
  lines.push_back(sfmt("vram: %lld / %lld MiB", d.get_int("vram_used_mib").value_or(0),
                       d.get_int("vram_total_mib").value_or(0)));
  lines.push_back(sfmt("util: %lld%%", d.get_int("util_pct").value_or(0)));
  lines.push_back(sfmt("temp: %lldC", d.get_int("temp_c").value_or(0)));
  return lines;
}

}  // namespace hlab
