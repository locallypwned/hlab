// http.cpp - plain-HTTP GET to a 127.0.0.1 port with one explicit deadline.
//
// The request lifecycle is an explicit state machine (HttpState) walked by a
// single loop with one deadline, instead of scattered timeouts: connect, send,
// headers, body, done. Every failure lands in a named terminal state that
// carries the error name Python reports (type(reason).__name__).
#include <errno.h>
#include <fcntl.h>
#include <netdb.h>
#include <netinet/in.h>
#include <netinet/tcp.h>
#include <poll.h>
#include <string.h>
#include <sys/socket.h>
#include <unistd.h>

#include <cstdlib>

#include "hlab.h"

namespace hlab {
namespace {

enum class HttpState {
  Connect,      // connect() in flight, waiting for writability
  Send,         // request bytes being written
  Headers,      // reading until CRLFCRLF
  Body,         // reading body bytes (length / chunked / until EOF)
  Done,         // terminal: response fully captured
  Refused,      // terminal: ECONNREFUSED -> "ConnectionRefusedError"
  Unreachable,  // terminal: other connect error (EHOSTUNREACH ...)
  Timeout,      // terminal: deadline expired -> "TimeoutError"
  Protocol,     // terminal: malformed status line / header block
  Resolve,      // terminal: name resolution failed -> "gaierror"
  BadUrl,       // terminal: unsupported scheme / no port
};

const char* state_error_name(HttpState st) {
  switch (st) {
    case HttpState::Refused: return "ConnectionRefusedError";
    case HttpState::Unreachable: return "OSError";
    case HttpState::Timeout: return "TimeoutError";
    case HttpState::Protocol: return "RemoteDisconnected";
    case HttpState::Resolve: return "gaierror";
    case HttpState::BadUrl: return "InvalidURL";
    case HttpState::Connect:
    case HttpState::Send:
    case HttpState::Headers:
    case HttpState::Body:
    case HttpState::Done: return "";
  }
  return "";
}

struct ParsedUrl {
  std::string host;
  int port = 0;
  std::string path;
  bool ok = false;
};

ParsedUrl parse_url(const std::string& url) {
  ParsedUrl u;
  const std::string scheme = "http://";
  if (url.compare(0, scheme.size(), scheme) != 0) return u;
  std::string rest = url.substr(scheme.size());
  std::size_t slash = rest.find('/');
  std::string hostport = slash == std::string::npos ? rest : rest.substr(0, slash);
  u.path = slash == std::string::npos ? "/" : rest.substr(slash);
  std::size_t colon = hostport.rfind(':');
  if (colon == std::string::npos) return u;
  u.host = hostport.substr(0, colon);
  auto p = to_int(hostport.substr(colon + 1));
  if (!p || u.host.empty() || *p <= 0 || *p > 65535) return u;
  u.port = static_cast<int>(*p);
  u.ok = true;
  return u;
}

struct Raw {
  HttpState state = HttpState::Connect;
  std::optional<int> status;
  std::string body;
  std::string error;  // error name, empty when state == Done
};

// Case-insensitive header search inside the header block.
bool header_value(const std::string& headers, const std::string& name, std::string& out) {
  std::size_t pos = 0;
  while (pos < headers.size()) {
    std::size_t eol = headers.find("\r\n", pos);
    if (eol == std::string::npos) eol = headers.size();
    std::string line = headers.substr(pos, eol - pos);
    std::size_t colon = line.find(':');
    if (colon != std::string::npos) {
      std::string key = line.substr(0, colon);
      bool match = key.size() == name.size();
      for (std::size_t i = 0; match && i < key.size(); ++i) {
        char a = key[i];
        char b = name[i];
        if (a >= 'A' && a <= 'Z') a = static_cast<char>(a - 'A' + 'a');
        if (b >= 'A' && b <= 'Z') b = static_cast<char>(b - 'A' + 'a');
        if (a != b) match = false;
      }
      if (match) {
        std::string v = line.substr(colon + 1);
        // trim
        std::size_t b = 0, e = v.size();
        while (b < e && (v[b] == ' ' || v[b] == '\t')) ++b;
        while (e > b && (v[e - 1] == ' ' || v[e - 1] == '\t' || v[e - 1] == '\r')) --e;
        out = v.substr(b, e - b);
        return true;
      }
    }
    pos = eol + 2;
  }
  return false;
}

// Decode a chunked body; returns false when the terminator was not seen.
bool dechunk(const std::string& in, std::string& out) {
  std::size_t pos = 0;
  out.clear();
  while (true) {
    std::size_t eol = in.find("\r\n", pos);
    if (eol == std::string::npos) return false;
    std::string sizeline = in.substr(pos, eol - pos);
    std::size_t semi = sizeline.find(';');
    if (semi != std::string::npos) sizeline = sizeline.substr(0, semi);
    sizeline = py_strip(sizeline);
    if (sizeline.empty()) return false;
    unsigned long long n = 0;
    for (char c : sizeline) {
      int v;
      if (c >= '0' && c <= '9') v = c - '0';
      else if (c >= 'a' && c <= 'f') v = c - 'a' + 10;
      else if (c >= 'A' && c <= 'F') v = c - 'A' + 10;
      else return false;
      n = n * 16 + static_cast<unsigned long long>(v);
    }
    pos = eol + 2;
    if (n == 0) return true;  // last chunk; trailers are irrelevant here
    if (pos + n > in.size()) return false;
    out.append(in, pos, static_cast<std::size_t>(n));
    pos += static_cast<std::size_t>(n);
    if (in.compare(pos, 2, "\r\n") != 0) return false;
    pos += 2;
  }
}

// Walk the request lifecycle. One deadline for the whole exchange.
Raw fetch(const std::string& url, double timeout_s, std::size_t max_body) {
  Raw raw;
  ParsedUrl u = parse_url(url);
  if (!u.ok) {
    raw.state = HttpState::BadUrl;
    raw.error = state_error_name(raw.state);
    return raw;
  }

  struct addrinfo hints;
  memset(&hints, 0, sizeof hints);
  hints.ai_family = AF_INET;
  hints.ai_socktype = SOCK_STREAM;
  struct addrinfo* ai = nullptr;
  std::string port_s = std::to_string(u.port);
  if (getaddrinfo(u.host.c_str(), port_s.c_str(), &hints, &ai) != 0 || !ai) {
    raw.state = HttpState::Resolve;
    raw.error = state_error_name(raw.state);
    return raw;
  }

  int fd = socket(ai->ai_family, ai->ai_socktype, ai->ai_protocol);
  if (fd < 0) {
    freeaddrinfo(ai);
    raw.state = HttpState::Unreachable;
    raw.error = state_error_name(raw.state);
    return raw;
  }
  fcntl(fd, F_SETFL, O_NONBLOCK);
  int one = 1;
  setsockopt(fd, IPPROTO_TCP, TCP_NODELAY, &one, sizeof one);

  const double deadline = mono_s() + timeout_s;
  HttpState st = HttpState::Connect;

  if (connect(fd, ai->ai_addr, ai->ai_addrlen) == 0) {
    st = HttpState::Send;  // connected immediately, no poll needed
  } else if (errno != EINPROGRESS) {
    int e = errno;
    freeaddrinfo(ai);
    close(fd);
    raw.state = (e == ECONNREFUSED) ? HttpState::Refused : HttpState::Unreachable;
    raw.error = state_error_name(raw.state);
    return raw;
  }
  freeaddrinfo(ai);

  std::string request = "GET " + u.path + " HTTP/1.1\r\nHost: " + u.host + ":" + port_s +
                        "\r\nAccept-Encoding: identity\r\nConnection: close\r\n\r\n";
  std::size_t sent = 0;
  std::string buf;
  buf.reserve(4096);
  std::size_t header_end = std::string::npos;
  bool chunked = false;
  bool have_length = false;
  std::size_t content_length = 0;

  while (true) {
    switch (st) {
      case HttpState::Connect: {
        struct pollfd p = {fd, POLLOUT, 0};
        double remaining = deadline - mono_s();
        if (remaining <= 0) { st = HttpState::Timeout; break; }
        int pr = poll(&p, 1, static_cast<int>(remaining * 1000.0) + 1);
        if (pr < 0) {
          if (errno == EINTR) break;
          st = HttpState::Unreachable;
          break;
        }
        if (pr == 0) { st = HttpState::Timeout; break; }
        int soerr = 0;
        socklen_t slen = sizeof soerr;
        getsockopt(fd, SOL_SOCKET, SO_ERROR, &soerr, &slen);
        if (soerr == 0) {
          st = HttpState::Send;
        } else if (soerr == ECONNREFUSED) {
          st = HttpState::Refused;
        } else if (soerr == ETIMEDOUT) {
          st = HttpState::Timeout;
        } else {
          st = HttpState::Unreachable;
        }
        break;
      }
      case HttpState::Send: {
        struct pollfd p = {fd, POLLOUT, 0};
        double remaining = deadline - mono_s();
        if (remaining <= 0) { st = HttpState::Timeout; break; }
        int pr = poll(&p, 1, static_cast<int>(remaining * 1000.0) + 1);
        if (pr < 0) {
          if (errno == EINTR) break;
          st = HttpState::Unreachable;
          break;
        }
        if (pr == 0) { st = HttpState::Timeout; break; }
        ssize_t n = write(fd, request.data() + sent, request.size() - sent);
        if (n > 0) {
          sent += static_cast<std::size_t>(n);
          if (sent == request.size()) st = HttpState::Headers;
        } else if (n < 0 && (errno == EAGAIN || errno == EWOULDBLOCK || errno == EINTR)) {
          // retry on the next poll
        } else {
          st = HttpState::Unreachable;
        }
        break;
      }
      case HttpState::Headers:
      case HttpState::Body: {
        double remaining = deadline - mono_s();
        if (remaining <= 0) { st = HttpState::Timeout; break; }
        struct pollfd p = {fd, POLLIN, 0};
        int pr = poll(&p, 1, static_cast<int>(remaining * 1000.0) + 1);
        if (pr < 0) {
          if (errno == EINTR) break;
          st = HttpState::Unreachable;
          break;
        }
        if (pr == 0) { st = HttpState::Timeout; break; }
        char chunk[8192];
        ssize_t n = read(fd, chunk, sizeof chunk);
        if (n > 0) {
          buf.append(chunk, static_cast<std::size_t>(n));
          if (st == HttpState::Headers) {
            header_end = buf.find("\r\n\r\n");
            if (header_end == std::string::npos) break;  // keep reading headers
            std::string head = buf.substr(0, header_end + 2);
            std::size_t first_eol = head.find("\r\n");
            std::string status_line = head.substr(0, first_eol == std::string::npos ? head.size() : first_eol);
            std::size_t sp = status_line.find(' ');
            if (status_line.compare(0, 5, "HTTP/") != 0 || sp == std::string::npos) {
              st = HttpState::Protocol;
              break;
            }
            auto code = to_int(status_line.substr(sp + 1, 3));
            if (!code) {
              st = HttpState::Protocol;
              break;
            }
            raw.status = static_cast<int>(*code);
            std::string te, cl;
            chunked = header_value(head, "Transfer-Encoding", te) && te.find("chunked") != std::string::npos;
            have_length = header_value(head, "Content-Length", cl) && to_int(cl).has_value();
            if (have_length) content_length = static_cast<std::size_t>(*to_int(cl));
            st = HttpState::Body;  // body bytes start at header_end + 4
          }
          if (st == HttpState::Body) {
            std::size_t body_start = header_end + 4;
            std::size_t have = buf.size() > body_start ? buf.size() - body_start : 0;
            if (chunked) {
              std::string decoded;
              if (dechunk(buf.substr(body_start), decoded)) {
                raw.body = std::move(decoded);
                st = HttpState::Done;
              }
            } else if (have_length) {
              if (have >= content_length) {
                raw.body = buf.substr(body_start, content_length);
                st = HttpState::Done;
              }
            } else if (have >= max_body) {
              raw.body = buf.substr(body_start, max_body);
              st = HttpState::Done;
            }
          }
        } else if (n == 0) {
          // EOF: whatever arrived is the body
          if (st == HttpState::Headers) {
            st = HttpState::Protocol;
          } else {
            std::size_t body_start = header_end + 4;
            std::string rawbody = buf.size() > body_start ? buf.substr(body_start) : std::string();
            if (chunked) {
              std::string decoded;
              if (dechunk(rawbody, decoded)) raw.body = std::move(decoded);
              else raw.body = std::move(rawbody);
            } else {
              if (have_length && rawbody.size() > content_length) rawbody.resize(content_length);
              raw.body = std::move(rawbody);
            }
            st = HttpState::Done;
          }
        } else if (errno == EAGAIN || errno == EWOULDBLOCK || errno == EINTR) {
          // wait again
        } else {
          st = HttpState::Unreachable;
        }
        break;
      }
      case HttpState::Done:
      case HttpState::Refused:
      case HttpState::Unreachable:
      case HttpState::Timeout:
      case HttpState::Protocol:
      case HttpState::Resolve:
      case HttpState::BadUrl:
        close(fd);
        raw.state = st;
        if (st != HttpState::Done) raw.error = state_error_name(st);
        if (raw.body.size() > max_body) raw.body.resize(max_body);
        return raw;
    }
  }
}

// urllib.py raises HTTPError for status >= 400; below that the response is
// returned as-is (up is then decided by the caller comparing with 200).
bool is_http_error_status(int status) { return status >= 400; }

}  // namespace

Probe probe_url(const std::string& url, double timeout_s) {
  double t0 = mono_s();
  Raw raw = fetch(url, timeout_s, 64);
  double ms = (mono_s() - t0) * 1000.0;
  Probe p;
  p.latency_ms = py_round(ms, 2);
  switch (raw.state) {
    case HttpState::Done: {
      p.http_status = raw.status;
      if (raw.status && is_http_error_status(*raw.status)) {
        p.up = false;
        p.error = "http " + std::to_string(*raw.status);
      } else {
        p.up = raw.status.has_value() && *raw.status == 200;
      }
      return p;
    }
    case HttpState::Refused:
    case HttpState::Unreachable:
    case HttpState::Timeout:
    case HttpState::Protocol:
    case HttpState::Resolve:
    case HttpState::BadUrl:
    case HttpState::Connect:
    case HttpState::Send:
    case HttpState::Headers:
    case HttpState::Body:
      p.up = false;
      p.error = raw.error.empty() ? std::string("OSError") : raw.error;
      return p;
  }
  p.error = std::string("OSError");
  return p;
}

Http http_get(const std::string& url, double timeout_s) {
  double t0 = mono_s();
  Raw raw = fetch(url, timeout_s, 8192);
  double ms = (mono_s() - t0) * 1000.0;
  Http h;
  h.latency_ms = py_round(ms, 2);
  switch (raw.state) {
    case HttpState::Done: {
      h.status = raw.status;
      if (raw.status && is_http_error_status(*raw.status)) {
        h.error = "http " + std::to_string(*raw.status);
      } else {
        h.body = std::move(raw.body);
      }
      return h;
    }
    case HttpState::Refused:
    case HttpState::Unreachable:
    case HttpState::Timeout:
    case HttpState::Protocol:
    case HttpState::Resolve:
    case HttpState::BadUrl:
    case HttpState::Connect:
    case HttpState::Send:
    case HttpState::Headers:
    case HttpState::Body:
      h.error = raw.error.empty() ? std::string("OSError") : raw.error;
      return h;
  }
  h.error = std::string("OSError");
  return h;
}

ProbeState probe_state(const Probe& p) {
  if (p.up) return ProbeState::Up;
  if (p.error && p.error->compare(0, 5, "http ") == 0) return ProbeState::HttpError;
  return ProbeState::TransportError;
}

bool all_up(const std::vector<ProbeState>& states) {
  for (ProbeState s : states)
    if (s != ProbeState::Up) return false;
  return true;
}

std::string py_str(const std::optional<int>& v) {
  return v ? std::to_string(*v) : std::string("None");
}

}  // namespace hlab
