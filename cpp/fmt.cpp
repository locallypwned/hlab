// fmt.cpp - formatting helpers, copied from the Python reference semantics.
#include <cmath>
#include <cstdarg>
#include <cstdio>
#include <cstdlib>
#include <cstring>

#include "hlab.h"

namespace hlab {

std::string sfmt(const char* fmt, ...) {
  char stack_buf[512];
  va_list ap;
  va_start(ap, fmt);
  int n = std::vsnprintf(stack_buf, sizeof stack_buf, fmt, ap);
  va_end(ap);
  if (n < 0) return std::string();
  if (static_cast<std::size_t>(n) < sizeof stack_buf) {
    return std::string(stack_buf, static_cast<std::size_t>(n));
  }
  std::string big(static_cast<std::size_t>(n) + 1, '\0');
  va_start(ap, fmt);
  std::vsnprintf(big.data(), big.size(), fmt, ap);
  va_end(ap);
  big.resize(static_cast<std::size_t>(n));
  return big;
}

double gib(long long nbytes) { return static_cast<double>(nbytes) / (1024.0 * 1024.0 * 1024.0); }

std::string fmt_dur(double seconds) {
  long long s = static_cast<long long>(seconds);  // Python int() truncates toward 0
  long long d = s / 86400;
  s -= d * 86400;
  long long h = s / 3600;
  s -= h * 3600;
  long long m = s / 60;
  s -= m * 60;
  if (d) return sfmt("%lldd %lldh %lldm", d, h, m);
  if (h) return sfmt("%lldh %lldm", h, m);
  return sfmt("%lldm %llds", m, s);
}

std::string mib_str(long long nbytes) {
  double mib = static_cast<double>(nbytes) / (1024.0 * 1024.0);
  if (mib < 1024.0) return sfmt("%.0f MiB", mib);
  return sfmt("%.2f GiB", mib / 1024.0);
}

// Python round(x, nd): decimal rounding, ties to even, result is the closest
// double to that decimal. printf does the same correct rounding here.
double py_round(double x, int nd) {
  char buf[64];
  std::snprintf(buf, sizeof buf, "%.*f", nd, x);
  return std::strtod(buf, nullptr);
}

// Truncate a UTF-8 string to at most max_codepoints code points (Python's
// str[:n] slicing).
std::string ut_slice(const std::string& s, std::size_t max_codepoints) {
  std::size_t cps = 0;
  std::size_t i = 0;
  while (i < s.size()) {
    unsigned char c = static_cast<unsigned char>(s[i]);
    std::size_t len = 1;
    if (c >= 0xF0) len = 4;
    else if (c >= 0xE0) len = 3;
    else if (c >= 0xC0) len = 2;
    if (cps == max_codepoints) break;
    i += len;
    ++cps;
  }
  if (i > s.size()) i = s.size();
  return s.substr(0, i);
}

std::string py_list_repr(const std::vector<std::string>& v) {
  std::string out = "[";
  for (std::size_t i = 0; i < v.size(); ++i) {
    if (i) out += ", ";
    out += "'";
    out += v[i];
    out += "'";
  }
  out += "]";
  return out;
}

std::string py_list_repr(const std::vector<int>& v) {
  std::string out = "[";
  for (std::size_t i = 0; i < v.size(); ++i) {
    if (i) out += ", ";
    out += std::to_string(v[i]);
  }
  out += "]";
  return out;
}

}  // namespace hlab
