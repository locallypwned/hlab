// cmd_bus.cpp - C++ parity client for the hlab bus: status | watch | cmd.
//
// Same wire protocol, same config file, same output as `rhlab bus ...`, so a
// consumer can run either binary on any box. The agent stays Rust (rhlab); this
// is the read client plus the command client that the parity harness compares.
//
// MQTT 3.1.1, QoS0: CONNECT, SUBSCRIBE, PUBLISH (+retain), PINGREQ. No TLS, no
// dependencies beyond POSIX sockets and the shared JSON model.
#include <arpa/inet.h>
#include <netdb.h>
#include <netinet/tcp.h>
#include <poll.h>
#include <sys/socket.h>
#include <unistd.h>

#include <algorithm>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <fstream>
#include <map>
#include <string>
#include <vector>

#include "hlab.h"
#include "json.h"

namespace hlab {
namespace {

struct Cfg {
  std::string broker = "127.0.0.1:1883";
  std::string user, pass;
  std::string path;
};

std::string home(const std::string& rel) {
  const char* h = getenv("HOME");
  return std::string(h ? h : ".") + "/" + rel;
}

std::string trim(const std::string& s) {
  std::size_t a = s.find_first_not_of(" \t\r\n");
  if (a == std::string::npos) return "";
  std::size_t b = s.find_last_not_of(" \t\r\n");
  return s.substr(a, b - a + 1);
}

Cfg load_cfg(const std::string& forced) {
  Cfg c;
  c.path = forced.empty() ? home(".config/hlab/reader.conf") : forced;
  if (forced.empty() && access(c.path.c_str(), R_OK) != 0) c.path = home(".config/hlab/agent.conf");
  std::ifstream f(c.path);
  std::string line, pwfile;
  while (std::getline(f, line)) {
    std::size_t hash = line.find('#');
    if (hash != std::string::npos) line = line.substr(0, hash);
    std::size_t eq = line.find('=');
    if (eq == std::string::npos) continue;
    std::string k = trim(line.substr(0, eq)), v = trim(line.substr(eq + 1));
    if (k == "broker" && !v.empty()) c.broker = v;
    else if (k == "user") c.user = v;
    else if (k == "password_file") pwfile = v;
  }
  if (const char* e = getenv("HLA_BUS_USER")) c.user = e;
  if (const char* e = getenv("HLA_BUS_PASS")) c.pass = e;
  if (c.pass.empty() && pwfile.empty()) pwfile = home(".config/hlab/broker.pass");
  if (c.pass.empty() && !pwfile.empty()) {
    std::ifstream p(pwfile);
    std::getline(p, c.pass);
  }
  return c;
}

void put_str(std::string& o, const std::string& s) {
  o.push_back(static_cast<char>((s.size() >> 8) & 0xff));
  o.push_back(static_cast<char>(s.size() & 0xff));
  o += s;
}

void put_varint(std::string& o, std::size_t n) {
  do {
    unsigned char b = static_cast<unsigned char>(n & 0x7f);
    n >>= 7;
    if (n) b |= 0x80;
    o.push_back(static_cast<char>(b));
  } while (n);
}

std::string packet(char hdr, const std::string& body) {
  std::string o;
  o.push_back(hdr);
  put_varint(o, body.size());
  o += body;
  return o;
}

bool write_all(int fd, const std::string& s) {
  std::size_t off = 0;
  while (off < s.size()) {
    ssize_t w = send(fd, s.data() + off, s.size() - off, MSG_NOSIGNAL);
    if (w <= 0) {
      if (errno == EINTR) continue;
      return false;
    }
    off += static_cast<std::size_t>(w);
  }
  return true;
}

// Read exactly n bytes, waiting at most deadline_ms total. Returns false on EOF,
// error, or timeout.
bool read_n(int fd, char* p, std::size_t n, int deadline_ms) {
  std::size_t got = 0;
  while (got < n) {
    struct pollfd pfd{fd, POLLIN, 0};
    int r = ::poll(&pfd, 1, deadline_ms);
    if (r <= 0) return false;
    ssize_t g = recv(fd, p + got, n - got, 0);
    if (g <= 0) {
      if (g < 0 && errno == EINTR) continue;
      return false;
    }
    got += static_cast<std::size_t>(g);
  }
  return true;
}

struct Mq {
  int fd = -1;
  ~Mq() {
    if (fd >= 0) ::close(fd);
  }

  bool open_broker(const std::string& hostport, std::string& err) {
    std::string host = hostport, port = "1883";
    std::size_t c = hostport.rfind(':');
    if (c != std::string::npos) {
      host = hostport.substr(0, c);
      port = hostport.substr(c + 1);
    }
    struct addrinfo hints{};
    hints.ai_family = AF_UNSPEC;
    hints.ai_socktype = SOCK_STREAM;
    struct addrinfo* res = nullptr;
    if (getaddrinfo(host.c_str(), port.c_str(), &hints, &res) != 0) {
      err = "cannot resolve " + hostport;
      return false;
    }
    for (auto* a = res; a; a = a->ai_next) {
      int s = ::socket(a->ai_family, a->ai_socktype, a->ai_protocol);
      if (s < 0) continue;
      if (::connect(s, a->ai_addr, a->ai_addrlen) == 0) {
        fd = s;
        break;
      }
      ::close(s);
    }
    freeaddrinfo(res);
    if (fd < 0) {
      err = "cannot connect to " + hostport;
      return false;
    }
    int one = 1;
    setsockopt(fd, IPPROTO_TCP, TCP_NODELAY, &one, sizeof one);
    return true;
  }

  bool connect_mqtt(const Cfg& c, const std::string& cid, std::string& err) {
    std::string b;
    put_str(b, "MQTT");
    b.push_back(4);
    unsigned char flags = 0x02;
    if (!c.user.empty()) flags = static_cast<unsigned char>(flags | 0xc0);
    b.push_back(static_cast<char>(flags));
    b.push_back(0);
    b.push_back(60);
    put_str(b, cid);
    if (!c.user.empty()) {
      put_str(b, c.user);
      put_str(b, c.pass);
    }
    if (!write_all(fd, packet(0x10, b))) {
      err = "connect write failed";
      return false;
    }
    char v[4];
    if (!read_n(fd, v, 4, 5000)) {
      err = "no CONNACK";
      return false;
    }
    if ((v[0] & 0xf0) != 0x20 || v[3] != 0) {
      err = "broker refused connection (rc=" + std::to_string(static_cast<int>(v[3])) + ")";
      return false;
    }
    return true;
  }

  bool subscribe(const std::string& filter) {
    std::string b;
    b.push_back(0);
    b.push_back(1);
    put_str(b, filter);
    b.push_back(0);
    return write_all(fd, packet(static_cast<char>(0x82), b));
  }

  bool publish(const std::string& topic, const std::string& payload, bool retain) {
    std::string b;
    put_str(b, topic);
    b += payload;
    return write_all(fd, packet(static_cast<char>(retain ? 0x31 : 0x30), b));
  }

  bool ping() {
    std::string b;
    return write_all(fd, packet(static_cast<char>(0xc0), b));
  }

  // One PUBLISH, waiting up to timeout_ms for bytes. Returns false on timeout.
  bool next(std::string& topic, std::string& payload, int timeout_ms) {
    char hdr = 0;
    if (!read_n(fd, &hdr, 1, timeout_ms)) return false;
    std::size_t mult = 1, len = 0;
    char c = 0;
    do {
      if (!read_n(fd, &c, 1, timeout_ms)) return false;
      len += static_cast<std::size_t>(c & 0x7f) * mult;
      mult *= 128;
    } while (c & 0x80);
    std::string body(len, '\0');
    if (len && !read_n(fd, &body[0], len, timeout_ms)) return false;
    unsigned char t = static_cast<unsigned char>(hdr);
    if ((t >> 4) != 3 || len < 2) return true;  // CONNACK/SUBACK/PINGRESP: skip
    std::size_t tl = (static_cast<unsigned char>(body[0]) << 8) | static_cast<unsigned char>(body[1]);
    if (2 + tl > len) return true;
    topic = body.substr(2, tl);
    std::size_t i = 2 + tl;
    if (((t >> 1) & 0x03) > 0) i += 2;  // packet id on QoS>0
    if (i > len) i = len;
    payload = body.substr(i);
    return true;
  }
};

double now_s() { return epoch_s(); }

long long payload_ts(const std::string& p) {
  std::size_t i = p.find("\"ts\":");
  if (i == std::string::npos) return -1;
  i += 5;
  while (i < p.size() && (p[i] == ' ')) ++i;
  std::size_t j = i;
  while (j < p.size() && p[j] >= '0' && p[j] <= '9') ++j;
  if (j == i) return -1;
  return std::atoll(p.substr(i, j - i).c_str());
}

std::vector<std::string> split(const std::string& s, char sep) {
  std::vector<std::string> out;
  std::size_t a = 0;
  for (;;) {
    std::size_t b = s.find(sep, a);
    if (b == std::string::npos) {
      out.push_back(s.substr(a));
      return out;
    }
    out.push_back(s.substr(a, b - a));
    a = b + 1;
  }
}

J infer(const std::string& v) {
  if (v == "true") return J::boolean(true);
  if (v == "false") return J::boolean(false);
  if (!v.empty() && (v.find_first_not_of("-0123456789") == std::string::npos)) {
    try {
      return J::integer(std::stoll(v));
    } catch (...) {
    }
  }
  char* end = nullptr;
  double d = std::strtod(v.c_str(), &end);
  if (end && *end == '\0' && !v.empty() && v != "nan") return J::flt(d);
  return J::str(v);
}

int cmd_status(const std::vector<std::string>& args) {
  std::string cfgp;
  int wait_ms = 700;
  for (std::size_t i = 0; i < args.size(); ++i) {
    if ((args[i] == "--config" || args[i] == "-c") && i + 1 < args.size()) cfgp = args[++i];
    else if (args[i] == "--wait" && i + 1 < args.size()) wait_ms = std::atoi(args[++i].c_str());
    else {
      std::fprintf(stderr, "chlab bus status: unknown argument %s\n", args[i].c_str());
      return 2;
    }
  }
  Cfg c = load_cfg(cfgp);
  Mq m;
  std::string err;
  if (!m.open_broker(c.broker, err) || !m.connect_mqtt(c, "chlab-status-" + std::to_string(getpid()), err)) {
    std::fprintf(stderr, "chlab bus status: %s\n", err.c_str());
    return 1;
  }
  m.subscribe("hlab/+/state");
  m.subscribe("hlab/+/telemetry/+");
  struct Box {
    std::string state;
    long long ts = 0;
    std::vector<std::string> groups;
  };
  std::map<std::string, Box> boxes;
  double end = now_s() + wait_ms / 1000.0;
  std::string topic, payload;
  while (now_s() < end) {
    int left = static_cast<int>((end - now_s()) * 1000.0);
    if (left < 1) left = 1;
    if (!m.next(topic, payload, left)) continue;
    auto parts = split(topic, '/');
    if (parts.size() < 3 || parts[0] != "hlab") continue;
    Box& b = boxes[parts[1]];
    if (parts[2] == "state") {
      b.state = payload.find("\"online\"") != std::string::npos ? "online" : "offline";
      b.ts = payload_ts(payload);
    } else if (parts.size() == 4 &&
               std::find(b.groups.begin(), b.groups.end(), parts[3]) == b.groups.end()) {
      b.groups.push_back(parts[3]);
    }
  }
  if (boxes.empty()) {
    std::printf("no boxes on hlab/+ (broker %s, filter hlab/+/state)\n", c.broker.c_str());
    return 1;
  }
  for (auto& kv : boxes) {
    std::vector<std::string> g = kv.second.groups;
    std::sort(g.begin(), g.end());
    std::string joined;
    for (std::size_t i = 0; i < g.size(); ++i) joined += (i ? "," : "") + g[i];
    std::string age = "unknown";
    if (kv.second.ts > 0) {
      long long a = static_cast<long long>(now_s()) - kv.second.ts;
      if (a < 0) a = 0;
      age = std::to_string(a) + "s";
    }
    std::printf("%s %s age=%s groups=%s\n", kv.first.c_str(),
                kv.second.state.empty() ? "unknown" : kv.second.state.c_str(), age.c_str(),
                joined.c_str());
  }
  return 0;
}

int cmd_watch(const std::vector<std::string>& args) {
  std::string cfgp, filter = "hlab/+/+";
  long duration = 0;
  for (std::size_t i = 0; i < args.size(); ++i) {
    if ((args[i] == "--config" || args[i] == "-c") && i + 1 < args.size()) cfgp = args[++i];
    else if ((args[i] == "--duration" || args[i] == "-d") && i + 1 < args.size())
      duration = std::atol(args[++i].c_str());
    else if (!args[i].empty() && args[i][0] != '-') filter = args[i];
    else {
      std::fprintf(stderr, "chlab bus watch: unknown flag %s\n", args[i].c_str());
      return 2;
    }
  }
  Cfg c = load_cfg(cfgp);
  Mq m;
  std::string err;
  if (!m.open_broker(c.broker, err) || !m.connect_mqtt(c, "chlab-reader-" + std::to_string(getpid()), err)) {
    std::fprintf(stderr, "chlab bus watch: %s\n", err.c_str());
    return 1;
  }
  if (!m.subscribe(filter)) {
    std::fprintf(stderr, "chlab bus watch: subscribe failed\n");
    return 1;
  }
  double t0 = now_s();
  std::string topic, payload;
  while (true) {
    if (duration > 0 && now_s() - t0 >= static_cast<double>(duration)) return 0;
    if (!m.next(topic, payload, 1000)) continue;
    if (topic.empty()) continue;
    long long ts = payload_ts(payload);
    long long age = ts > 0 ? static_cast<long long>(now_s()) - ts : -1;
    std::printf("%s age=%llds %s\n", topic.c_str(), age, payload.c_str());
    std::fflush(stdout);
  }
}

int cmd_cmd(const std::vector<std::string>& args) {
  std::string cfgp, caller = "cli", forced_id;
  long long forced_ts = -1;
  int timeout = 10;
  std::vector<std::string> pos;
  std::vector<std::pair<std::string, J>> kv;
  for (std::size_t i = 0; i < args.size(); ++i) {
    const std::string& a = args[i];
    if ((a == "--config" || a == "-c") && i + 1 < args.size()) cfgp = args[++i];
    else if (a == "--caller" && i + 1 < args.size()) caller = args[++i];
    else if (a == "--timeout" && i + 1 < args.size()) timeout = std::atoi(args[++i].c_str());
    else if (a == "--id" && i + 1 < args.size()) forced_id = args[++i];
    else if (a == "--ts" && i + 1 < args.size()) forced_ts = std::atoll(args[++i].c_str());
    else if (a.size() > 2 && a[0] == '-' && a[1] == '-') {
      std::string k = a.substr(2);
      if (i + 1 >= args.size()) {
        std::fprintf(stderr, "chlab bus cmd: --%s needs a value\n", k.c_str());
        return 2;
      }
      kv.emplace_back(k, infer(args[++i]));
    } else {
      pos.push_back(a);
    }
  }
  if (pos.size() < 2) {
    std::fprintf(stderr, "usage: chlab bus cmd <box> <action> [--arg value ...] [--caller NAME] [--timeout S]\n");
    return 2;
  }
  Cfg c = load_cfg(cfgp);
  std::string id = forced_id.empty() ? std::to_string(static_cast<long long>(now_s())) + "-" +
                                           std::to_string(getpid())
                                     : forced_id;
  std::string reply_topic = "hlab/" + pos[0] + "/reply/" + id;
  std::string cmd_topic = "hlab/" + pos[0] + "/cmd";
  J req = J::obj();
  req.add("v", J::integer(1));
  req.add("ts", J::integer(forced_ts < 0 ? static_cast<long long>(now_s()) : forced_ts));
  req.add("id", J::str(id));
  req.add("action", J::str(pos[1]));
  J a_obj = J::obj();
  for (auto& p : kv) a_obj.add(p.first, p.second);
  req.add("args", a_obj);
  req.add("caller", J::str(caller));
  req.add("reply_to", J::str(reply_topic));
  // One-line JSON: routing only, so the shared dumps() layout is not on the wire.
  std::string body = "{";
  auto esc = [](const std::string& s) {
    std::string o;
    for (char ch : s) {
      if (ch == '"' || ch == '\\') {
        o.push_back('\\');
        o.push_back(ch);
      } else o.push_back(ch);
    }
    return o;
  };
  body += "\"v\":1,\"ts\":" + std::to_string(forced_ts < 0 ? static_cast<long long>(now_s()) : forced_ts) +
          ",\"id\":\"" + esc(id) + "\",\"action\":\"" + esc(pos[1]) + "\",\"args\":{";
  for (std::size_t i = 0; i < kv.size(); ++i) {
    if (i) body += ",";
    body += "\"" + esc(kv[i].first) + "\":";
    const J& v = kv[i].second;
    if (v.t == J::STR) body += "\"" + esc(v.s) + "\"";
    else if (v.t == J::INT) body += std::to_string(v.i);
    else if (v.t == J::FLT) body += sfmt("%g", v.d);
    else if (v.t == J::BOOL) body += v.b ? "true" : "false";
    else body += "null";
  }
  body += "},\"caller\":\"" + esc(caller) + "\",\"reply_to\":\"" + esc(reply_topic) + "\"}";

  Mq m;
  std::string err;
  if (!m.open_broker(c.broker, err) || !m.connect_mqtt(c, "chlab-cmd-" + std::to_string(getpid()), err)) {
    std::fprintf(stderr, "chlab bus cmd: %s\n", err.c_str());
    return 1;
  }
  if (!m.subscribe(reply_topic) || !m.publish(cmd_topic, body, false)) {
    std::fprintf(stderr, "chlab bus cmd: publish failed\n");
    return 1;
  }
  double end = now_s() + timeout;
  std::string topic, payload;
  while (now_s() < end) {
    int left = static_cast<int>((end - now_s()) * 1000.0);
    if (left < 1) left = 1;
    if (!m.next(topic, payload, left)) continue;
    if (topic != reply_topic) continue;
    if (payload.find("\"ack\":true") != std::string::npos) continue;
    std::printf("%s\n", payload.c_str());
    return payload.find("\"ok\":true") != std::string::npos ? 0 : 1;
  }
  std::fprintf(stderr, "chlab bus cmd: timeout after %ds waiting for reply on %s\n", timeout,
               reply_topic.c_str());
  return 1;
}

}  // namespace

int bus_main(const std::vector<std::string>& args) {
  if (args.empty() || args[0] == "-h" || args[0] == "--help" || args[0] == "help") {
    std::printf(
        "chlab bus - C++ parity client for the hlab bus (agent is rhlab).\n\n"
        "  chlab bus status [--config P] [--wait MS]\n"
        "  chlab bus watch  [--config P] [--duration S] [filter]\n"
        "  chlab bus cmd <box> <action> [--arg value ...] [--caller NAME] [--timeout S]\n\n"
        "Reads ~/.config/hlab/reader.conf (broker, user, password_file).\n"
        "Same output as rhlab bus; used by tools/parity-bus.sh.\n");
    return 0;
  }
  const std::string& sub = args[0];
  std::vector<std::string> rest(args.begin() + 1, args.end());
  if (sub == "status") return cmd_status(rest);
  if (sub == "watch") return cmd_watch(rest);
  if (sub == "cmd") return cmd_cmd(rest);
  std::fprintf(stderr, "chlab bus: '%s' is not implemented in the C++ client (init|agent|selftest|pub live in rhlab)\n",
               sub.c_str());
  return 2;
}

}  // namespace hlab