// cmd_ports.cpp - listening TCP sockets from `ss -tlnp`, one row per
// (port, process) pair, with an explicit per-line parse state.
#include <algorithm>

#include "hlab.h"

namespace hlab {
namespace {

// Where the parser stands inside one ss line. Fixed columns, then the trailing
// `users:(("name",pid=N,fd=M))` blob which may be absent.
enum class SsField { State, RecvQ, SendQ, Local, Peer, Tail };
// Outcome of parsing one ss line.
enum class SsRow { NotListener, TooFewFields, NoPortColumn, BadPort, Attributed, Unattributed };

struct Listener {
  int port = 0;
  std::optional<std::string> process;
  std::optional<long long> pid;
  std::vector<std::string> binds;
};

struct SsReading {
  SsRow state = SsRow::TooFewFields;
  int port = 0;
  std::optional<std::string> process;
  std::optional<long long> pid;
  std::string bind;
};

// Mirror of re.search(r'users:\(\("([^"]+)",pid=(\d+)', tail).
bool parse_users(const std::string& tail, std::string& name, long long& pid) {
  static const std::string marker = "users:((\"";
  std::size_t pos = tail.find(marker);
  if (pos == std::string::npos) return false;
  std::size_t start = pos + marker.size();
  std::size_t quote = tail.find('"', start);
  if (quote == std::string::npos || quote == start) return false;
  static const std::string needle = "\",pid=";
  if (tail.compare(quote, needle.size(), needle) != 0) return false;
  std::size_t d = quote + needle.size();
  std::size_t e = d;
  while (e < tail.size() && tail[e] >= '0' && tail[e] <= '9') ++e;
  if (e == d) return false;
  name = tail.substr(start, quote - start);
  pid = std::stoll(tail.substr(d, e - d));
  return true;
}

SsReading parse_ss_line(const std::string& line) {
  SsReading r;
  auto f = split_ws(line);
  SsField st = SsField::State;
  std::string local, tail;
  std::size_t index = 0;
  for (const auto& tok : f) {
    switch (st) {
      case SsField::State:
        if (tok != "LISTEN") r.state = SsRow::NotListener;
        st = SsField::RecvQ;
        break;
      case SsField::RecvQ: st = SsField::SendQ; break;
      case SsField::SendQ: st = SsField::Local; break;
      case SsField::Local:
        local = tok;
        st = SsField::Peer;
        break;
      case SsField::Peer:
        st = SsField::Tail;
        break;
      case SsField::Tail:
        if (!tail.empty()) tail += ' ';
        tail += tok;
        break;
    }
    ++index;
  }
  if (r.state == SsRow::NotListener) return r;
  if (f.size() < 5) {
    r.state = SsRow::TooFewFields;
    return r;
  }
  (void)index;

  std::size_t colon = local.rfind(':');
  if (colon == std::string::npos) {
    r.state = SsRow::NoPortColumn;
    return r;
  }
  auto port = to_int(local.substr(colon + 1));
  if (!port) {
    r.state = SsRow::BadPort;
    return r;
  }
  r.port = static_cast<int>(*port);
  r.bind = local.substr(0, colon);

  std::string name;
  long long pid = 0;
  if (parse_users(tail, name, pid)) {
    r.process = name;
    r.pid = pid;
    r.state = SsRow::Attributed;
  } else {
    r.state = SsRow::Unattributed;
  }
  return r;
}

// Python: addr.replace("%tailscale0", "@tailscale0")
std::string bind_name(const std::string& addr) {
  static const std::string from = "%tailscale0";
  static const std::string to = "@tailscale0";
  std::string out;
  std::size_t pos = 0;
  while (true) {
    std::size_t hit = addr.find(from, pos);
    if (hit == std::string::npos) {
      out.append(addr, pos, std::string::npos);
      break;
    }
    out.append(addr, pos, hit - pos);
    out += to;
    pos = hit + from.size();
  }
  return out;
}

enum class BindScope { All, Tailnet, Loopback, Bound };

BindScope bind_scope(const std::vector<std::string>& binds) {
  for (const auto& b : binds)
    if (b == "0.0.0.0" || b == "*" || b == "[::]") return BindScope::All;
  for (const auto& b : binds)
    if (b.find("@tailscale0") != std::string::npos) return BindScope::Tailnet;
  bool loopback_only = true;
  for (const auto& b : binds) {
    if (!starts_with(b, "127.") && !starts_with(b, "[::1]")) loopback_only = false;
  }
  return loopback_only ? BindScope::Loopback : BindScope::Bound;
}

const char* bind_note(BindScope s) {
  switch (s) {
    case BindScope::All: return "all";
    case BindScope::Tailnet: return "tailnet";
    case BindScope::Loopback: return "loopback";
    case BindScope::Bound: return "bound";
  }
  return "bound";
}

// Group key: (port, process, pid) - Python uses a plain tuple.
struct GroupKey {
  int port;
  std::optional<std::string> process;
  std::optional<long long> pid;
  bool operator==(const GroupKey& other) const {
    return port == other.port && process == other.process && pid == other.pid;
  }
};

}  // namespace

J cmd_ports() {
  auto unavailable = [](const std::string& reason) {
    J d = J::obj();
    d.add("count", J::integer(0));
    d.add("unattributed", J::integer(0));
    d.add("listeners", J::arr());
    d.add("available", J::boolean(false));
    d.add("error", J::str(reason));
    d.add("skip_reason", J::str(reason));
    return d;
  };
  if (!which("ss")) return unavailable("ss not found");
  std::string out;
  try {
    out = need({"ss", "-tlnp"}, 5);
  } catch (const Fail& e) {
    return unavailable(e.what());
  }

  std::vector<Listener> groups;
  for (const auto& line : splitlines(py_strip(out))) {
    SsReading r = parse_ss_line(line);
    std::string bind;
    switch (r.state) {
      case SsRow::NotListener:
      case SsRow::TooFewFields:
      case SsRow::NoPortColumn:
      case SsRow::BadPort: continue;
      case SsRow::Attributed:
      case SsRow::Unattributed:
        bind = bind_name(r.bind);
        break;
    }
    GroupKey key{r.port, r.process, r.pid};
    bool found = false;
    for (auto& g : groups) {
      if (!(GroupKey{g.port, g.process, g.pid} == key)) continue;
      if (std::find(g.binds.begin(), g.binds.end(), bind) == g.binds.end()) g.binds.push_back(bind);
      found = true;
      break;
    }
    if (found) continue;
    Listener fresh;
    fresh.port = r.port;
    fresh.process = r.process;
    fresh.pid = r.pid;
    fresh.binds.push_back(bind);
    groups.push_back(std::move(fresh));
  }

  // Python: sorted(key=(port, process or "")); stable.
  std::stable_sort(groups.begin(), groups.end(), [](const Listener& a, const Listener& b) {
    if (a.port != b.port) return a.port < b.port;
    const std::string ap = a.process.value_or("");
    const std::string bp = b.process.value_or("");
    return ap < bp;
  });

  long long unattributed = 0;
  for (const auto& g : groups)
    if (!g.pid) ++unattributed;

  J listeners = J::arr();
  for (const auto& g : groups) {
    J binds = J::arr();
    for (const auto& b : g.binds) binds.push(J::str(b));
    J o = J::obj();
    o.add("port", J::integer(g.port));
    o.add("process", g.process ? J::str(*g.process) : J::nul());
    o.add("pid", g.pid ? J::integer(*g.pid) : J::nul());
    o.add("binds", binds);
    listeners.push(o);
  }

  J d = J::obj();
  d.add("count", J::integer(static_cast<long long>(groups.size())));
  d.add("unattributed", J::integer(unattributed));
  d.add("listeners", listeners);
  d.add("available", J::boolean(true));
  d.add("error", J::nul());
  d.add("skip_reason", J::nul());
  return d;
}

Lines render_ports(const J& d) {
  const J* available = d.find("available");
  if (available && available->t == J::BOOL && !available->b) {
    return {"ports: unavailable (" + d.get_str("error").value_or("unknown") + ")"};
  }
  Lines lines;
  const long long count = d.get_int("count").value_or(0);
  const long long unattributed = d.get_int("unattributed").value_or(0);
  std::string head = sfmt("listeners: %lld", count);
  if (unattributed) {
    head += sfmt(", %lld unattributed (other uid, pid hidden)", unattributed);
  }
  lines.push_back(head);
  for (const auto& r : d.find("listeners")->a) {
    const J* pid = r.find("pid");
    const J* proc = r.find("process");
    std::string who = "unknown";
    if (pid->t == J::INT) {
      who = (proc->t == J::STR ? proc->s : std::string("None")) + " pid " + std::to_string(pid->i);
    }
    std::vector<std::string> binds;
    for (const auto& b : r.find("binds")->a) binds.push_back(b.s);
    lines.push_back(sfmt("%lld: %s, %s, %zu bind(s)", r.find("port")->i, who.c_str(),
                         bind_note(bind_scope(binds)), binds.size()));
  }
  return lines;
}

}  // namespace hlab
