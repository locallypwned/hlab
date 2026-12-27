// cmd_errors.cpp - err-level journal entries since boot, grouped by writer.
//
// The journal line parser is a hand-written walk over one string_view with an
// explicit cursor state per field (timestamp, host, ident[pid], message); a
// short or malformed line ends in a named state instead of a partial entry.
#include <algorithm>

#include "hlab.h"

namespace hlab {
namespace {

// Cursor position while scanning one journal line.
enum class LogScan { Timestamp, Host, Ident, Message };
// Verdict for one line.
enum class LogLine { Ok, NoTimestamp, NoHost, NoIdent, NoSuffix };

struct LogEntry {
  std::string ts;
  std::string ident;
  std::optional<long long> pid;
  std::string msg;
};

struct IdentMatch {
  LogLine state = LogLine::NoIdent;
  std::size_t ident_len = 0;
  std::optional<long long> pid;
  std::size_t msg_offset = 0;
};

bool ident_char(char c) {
  if (c >= 'a' && c <= 'z') return true;
  if (c >= 'A' && c <= 'Z') return true;
  if (c >= '0' && c <= '9') return true;
  return c == '_' || c == '.' || c == '@' || c == '-';
}

// ([A-Za-z0-9_.@-]+?) (?:\[(\d+)\])? : \s?
IdentMatch match_ident(const std::string& line, std::size_t start) {
  IdentMatch m;
  const std::size_t n = line.size();
  std::size_t maxlen = 0;
  while (start + maxlen < n && ident_char(line[start + maxlen])) ++maxlen;
  if (maxlen == 0) {
    m.state = LogLine::NoIdent;
    return m;
  }
  for (std::size_t len = 1; len <= maxlen; ++len) {
    const std::size_t pos = start + len;
    switch (pos < n ? LogScan::Ident : LogScan::Message) {
      case LogScan::Ident: {
        if (line[pos] == ':') {
          m.state = LogLine::Ok;
          m.ident_len = len;
          m.pid.reset();
          std::size_t next = pos + 1;
          if (next < n && py_isspace(static_cast<unsigned char>(line[next]))) ++next;
          m.msg_offset = next;
          return m;
        }
        if (line[pos] == '[') {
          std::size_t d = pos + 1, e = d;
          while (e < n && line[e] >= '0' && line[e] <= '9') ++e;
          if (e > d && e + 1 < n && line[e] == ']' && line[e + 1] == ':') {
            m.state = LogLine::Ok;
            m.ident_len = len;
            m.pid = std::stoll(line.substr(d, e - d));
            std::size_t next = e + 2;
            if (next < n && py_isspace(static_cast<unsigned char>(line[next]))) ++next;
            m.msg_offset = next;
            return m;
          }
        }
        break;
      }
      case LogScan::Message:
        m.state = LogLine::NoSuffix;
        return m;
      case LogScan::Timestamp:
      case LogScan::Host:
        break;
    }
  }
  m.state = LogLine::NoSuffix;
  return m;
}

LogLine parse_log_line(const std::string& line, LogEntry& out) {
  const std::size_t n = line.size();
  std::size_t i = 0;
  LogScan scan = LogScan::Timestamp;
  while (true) {
    switch (scan) {
      case LogScan::Timestamp: {
        std::size_t start = i;
        while (i < n && !py_isspace(static_cast<unsigned char>(line[i]))) ++i;
        if (i == start) return LogLine::NoTimestamp;
        out.ts = line.substr(start, i - start);
        if (i >= n) return LogLine::NoHost;
        while (i < n && py_isspace(static_cast<unsigned char>(line[i]))) ++i;
        scan = LogScan::Host;
        break;
      }
      case LogScan::Host: {
        std::size_t start = i;
        while (i < n && !py_isspace(static_cast<unsigned char>(line[i]))) ++i;
        if (i == start) return LogLine::NoHost;
        if (i >= n) return LogLine::NoIdent;
        while (i < n && py_isspace(static_cast<unsigned char>(line[i]))) ++i;
        scan = LogScan::Ident;
        break;
      }
      case LogScan::Ident: {
        IdentMatch m = match_ident(line, i);
        switch (m.state) {
          case LogLine::Ok: break;
          case LogLine::NoIdent: return LogLine::NoIdent;
          case LogLine::NoSuffix:
          case LogLine::NoTimestamp:
          case LogLine::NoHost: return LogLine::NoSuffix;
        }
        out.ident = line.substr(i, m.ident_len);
        out.pid = m.pid;
        out.msg = line.substr(m.msg_offset);
        return LogLine::Ok;
      }
      case LogScan::Message:
        return LogLine::NoSuffix;
    }
  }
}

std::vector<std::string> journal_errors(const std::vector<std::string>& extra) {
  std::vector<std::string> cmd = {"journalctl", "-p", "err", "-b", "--no-pager", "-o", "short-iso"};
  for (const auto& e : extra) cmd.push_back(e);
  RC rc = run(cmd, 15);
  if (rc.rc != 0) {
    std::string blurb = py_strip(rc.err.empty() ? rc.out : rc.err).substr(0, 120);
    throw Fail(sfmt("journalctl failed (rc=%d): %s", rc.rc, blurb.c_str()));
  }
  std::vector<std::string> lines;
  for (const auto& line : splitlines(rc.out)) {
    if (!py_strip(line).empty()) lines.push_back(line);
  }
  return lines;
}

// Insertion-ordered counter: the Python dict that later gets a stable sort by
// descending count (ties keep first-seen order).
struct Counts {
  std::vector<std::pair<std::string, long long>> items;

  void bump(const std::string& key) {
    for (auto& kv : items) {
      if (kv.first == key) {
        ++kv.second;
        return;
      }
    }
    items.emplace_back(key, 1);
  }
};

}  // namespace

J cmd_errors() {
  auto unavailable = [](const std::string& reason) {
    J d = J::obj();
    d.add("since_boot", J::boolean(true));
    d.add("entries", J::integer(0));
    d.add("kernel_entries", J::integer(0));
    d.add("by_ident", J::obj());
    d.add("recent", J::arr());
    d.add("available", J::boolean(false));
    d.add("error", J::str(reason));
    d.add("skip_reason", J::str(reason));
    return d;
  };
  if (!which("journalctl")) return unavailable("journalctl not found");
  std::vector<std::string> lines;
  try {
    lines = journal_errors({});
  } catch (const Fail& e) {
    return unavailable(e.what());
  }
  std::vector<std::string> kernel;
  try {
    kernel = journal_errors({"-k"});
  } catch (const Fail&) {
    kernel.clear();
  }

  Counts by_ident;
  std::vector<LogEntry> recent;  // ring of the last 6 parsed entries
  recent.reserve(6);

  for (const auto& line : lines) {
    LogEntry e;
    LogLine st = parse_log_line(line, e);
    switch (st) {
      case LogLine::Ok: break;
      case LogLine::NoTimestamp:
      case LogLine::NoHost:
      case LogLine::NoIdent:
      case LogLine::NoSuffix: continue;  // unparsable: counted, not attributed
    }
    by_ident.bump(e.ident);
    if (recent.size() == 6) recent.erase(recent.begin());
    e.msg = ut_slice(e.msg, 160);
    recent.push_back(std::move(e));
  }

  std::stable_sort(by_ident.items.begin(), by_ident.items.end(),
                   [](const auto& a, const auto& b) { return a.second > b.second; });

  J by = J::obj();
  for (const auto& kv : by_ident.items) by.add(kv.first, J::integer(kv.second));

  J recent_arr = J::arr();
  for (const auto& e : recent) {
    J o = J::obj();
    o.add("ts", J::str(e.ts));
    o.add("ident", J::str(e.ident));
    o.add("pid", e.pid ? J::integer(*e.pid) : J::nul());
    o.add("msg", J::str(e.msg));
    recent_arr.push(o);
  }

  J d = J::obj();
  d.add("since_boot", J::boolean(true));
  d.add("entries", J::integer(static_cast<long long>(lines.size())));
  d.add("kernel_entries", J::integer(static_cast<long long>(kernel.size())));
  d.add("by_ident", by);
  d.add("recent", recent_arr);
  d.add("available", J::boolean(true));
  d.add("error", J::nul());
  d.add("skip_reason", J::nul());
  return d;
}

Lines render_errors(const J& d) {
  const J* available = d.find("available");
  if (available && available->t == J::BOOL && !available->b) {
    return {"errors: unavailable (" + d.get_str("error").value_or("unknown") + ")"};
  }
  Lines lines;
  const long long entries = d.get_int("entries").value_or(0);
  lines.push_back(sfmt("errors_since_boot: %lld (kernel: %lld)", entries,
                       d.get_int("kernel_entries").value_or(0)));
  if (entries == 0) {
    lines.push_back("clean: no err-level journal entries this boot");
    return lines;
  }
  const J* by = d.find("by_ident");
  std::size_t shown = 0;
  for (const auto& kv : by->o) {
    if (shown == 8) break;
    lines.push_back("by_ident " + kv.first + ": " + std::to_string(kv.second.i));
    ++shown;
  }
  for (const auto& r : d.find("recent")->a) {
    lines.push_back(r.find("ts")->s + " " + r.find("ident")->s + ": " + r.find("msg")->s);
  }
  return lines;
}

}  // namespace hlab
