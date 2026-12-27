// sys.cpp - subprocess capture, /proc + PATH readers, mount detection,
// and the string helpers that mirror Python's str methods.
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#include <cstdlib>
#include <limits>

#include "hlab.h"

namespace hlab {

// ------------------------------------------------------------------ process

RC run(const std::vector<std::string>& cmd, int timeout_s) {
  RC res;
  if (cmd.empty()) {
    res.rc = 127;
    res.err = "not found: ";
    return res;
  }

  int outp[2] = {-1, -1}, errp[2] = {-1, -1}, exp[2] = {-1, -1};
  if (pipe(outp) != 0 || pipe(errp) != 0 || pipe2(exp, O_CLOEXEC) != 0) {
    res.rc = 127;
    res.err = std::string("pipe failed: ") + strerror(errno);
    return res;
  }

  pid_t pid = fork();
  if (pid < 0) {
    for (int fd : {outp[0], outp[1], errp[0], errp[1], exp[0], exp[1]}) close(fd);
    res.rc = 127;
    res.err = std::string("fork failed: ") + strerror(errno);
    return res;
  }
  if (pid == 0) {
    close(outp[0]);
    close(errp[0]);
    close(exp[0]);
    dup2(outp[1], STDOUT_FILENO);
    dup2(errp[1], STDERR_FILENO);
    close(outp[1]);
    close(errp[1]);
    std::vector<char*> argv;
    argv.reserve(cmd.size() + 1);
    for (const auto& s : cmd) argv.push_back(const_cast<char*>(s.c_str()));
    argv.push_back(nullptr);
    execvp(argv[0], argv.data());
    int e = errno;
    ssize_t ignored = write(exp[1], &e, sizeof e);
    (void)ignored;
    _exit(127);
  }

  close(outp[1]);
  close(errp[1]);
  close(exp[1]);

  int exec_errno = 0;
  ssize_t got = read(exp[0], &exec_errno, sizeof exec_errno);
  close(exp[0]);
  if (got == static_cast<ssize_t>(sizeof exec_errno)) {
    // exec failed: no output, Python reports FileNotFoundError as rc 127
    close(outp[0]);
    close(errp[0]);
    int status = 0;
    waitpid(pid, &status, 0);
    res.rc = 127;
    res.err = "not found: " + cmd[0];
    return res;
  }

  fcntl(outp[0], F_SETFL, O_NONBLOCK);
  fcntl(errp[0], F_SETFL, O_NONBLOCK);

  double deadline = mono_s() + static_cast<double>(timeout_s);
  bool timed_out = false;
  bool out_open = true, err_open = true;
  char buf[65536];

  while (out_open || err_open) {
    struct pollfd fds[2];
    int nfds = 0;
    if (out_open) { fds[nfds].fd = outp[0]; fds[nfds].events = POLLIN; fds[nfds].revents = 0; ++nfds; }
    if (err_open) { fds[nfds].fd = errp[0]; fds[nfds].events = POLLIN; fds[nfds].revents = 0; ++nfds; }
    double remaining = deadline - mono_s();
    if (remaining <= 0) { timed_out = true; break; }
    int wait_ms = static_cast<int>(remaining * 1000.0) + 1;
    int pr = poll(fds, static_cast<nfds_t>(nfds), wait_ms);
    if (pr < 0) {
      if (errno == EINTR) continue;
      break;
    }
    if (pr == 0) { timed_out = true; break; }
    for (int k = 0; k < nfds; ++k) {
      if (!(fds[k].revents & (POLLIN | POLLHUP | POLLERR))) continue;
      bool is_out = fds[k].fd == outp[0];
      while (true) {
        ssize_t n = read(fds[k].fd, buf, sizeof buf);
        if (n > 0) {
          (is_out ? res.out : res.err).append(buf, static_cast<std::size_t>(n));
          continue;
        }
        if (n == 0) {
          if (is_out) out_open = false; else err_open = false;
        } else if (errno == EAGAIN || errno == EWOULDBLOCK) {
          // no more data right now
        } else if (errno == EINTR) {
          continue;
        } else {
          if (is_out) out_open = false; else err_open = false;
        }
        break;
      }
    }
  }

  if (out_open) close(outp[0]);
  if (err_open) close(errp[0]);

  if (timed_out) {
    kill(pid, SIGKILL);
    int status = 0;
    waitpid(pid, &status, 0);
    res.out.clear();
    res.err = "timeout: " + join(cmd, " ");
    res.rc = 124;
    return res;
  }

  int status = 0;
  while (waitpid(pid, &status, 0) < 0 && errno == EINTR) {
  }
  if (WIFEXITED(status)) res.rc = WEXITSTATUS(status);
  else if (WIFSIGNALED(status)) res.rc = -WTERMSIG(status);
  else res.rc = 1;
  return res;
}

std::string need(const std::vector<std::string>& cmd, int timeout_s) {
  RC r = run(cmd, timeout_s);
  if (r.rc != 0) {
    std::string text = py_strip(r.err.empty() ? r.out : r.err);
    auto lines = splitlines(text);
    std::string first = lines.empty() ? std::string("no output") : lines[0];
    throw Fail(sfmt("%s failed (rc=%d): %s", join(cmd, " ").c_str(), r.rc, first.c_str()));
  }
  return r.out;
}

bool which(const std::string& prog) {
  if (prog.find('/') != std::string::npos) {
    struct stat st;
    return stat(prog.c_str(), &st) == 0 && access(prog.c_str(), X_OK) == 0;
  }
  const char* path = getenv("PATH");
  if (!path) path = "/usr/local/bin:/usr/bin:/bin";
  std::vector<std::string> dirs;
  std::string cur;
  for (const char* p = path;; ++p) {
    if (*p == ':' || *p == '\0') {
      dirs.push_back(cur.empty() ? std::string(".") : cur);
      cur.clear();
      if (*p == '\0') break;
    } else {
      cur += *p;
    }
  }
  for (const auto& d : dirs) {
    std::string full = d + "/" + prog;
    struct stat st;
    if (stat(full.c_str(), &st) == 0 && S_ISREG(st.st_mode) && access(full.c_str(), X_OK) == 0) {
      return true;
    }
  }
  return false;
}

bool slurp(const std::string& path, std::string& out) {
  int fd = open(path.c_str(), O_RDONLY);
  if (fd < 0) return false;
  out.clear();
  char buf[65536];
  while (true) {
    ssize_t n = read(fd, buf, sizeof buf);
    if (n > 0) {
      out.append(buf, static_cast<std::size_t>(n));
      continue;
    }
    if (n == 0) break;
    if (errno == EINTR) continue;
    close(fd);
    return false;
  }
  close(fd);
  return true;
}

// Mirror of Python's genericpath.ismount().
bool ismount(const std::string& path) {
  struct stat s1;
  if (lstat(path.c_str(), &s1) != 0) return false;
  if (S_ISLNK(s1.st_mode)) return false;
  std::string parent = path + "/..";
  char* rp = realpath(parent.c_str(), nullptr);
  if (!rp) return false;
  struct stat s2;
  int rc = lstat(rp, &s2);
  std::free(rp);
  if (rc != 0) return false;
  if (s1.st_dev != s2.st_dev) return true;
  return s1.st_ino == s2.st_ino;
}

double mono_s() {
  struct timespec ts;
  clock_gettime(CLOCK_MONOTONIC, &ts);
  return static_cast<double>(ts.tv_sec) + static_cast<double>(ts.tv_nsec) / 1e9;
}

double epoch_s() {
  struct timespec ts;
  clock_gettime(CLOCK_REALTIME, &ts);
  return static_cast<double>(ts.tv_sec) + static_cast<double>(ts.tv_nsec) / 1e9;
}

std::string exe_path() {
  char buf[4096];
  ssize_t n = readlink("/proc/self/exe", buf, sizeof buf - 1);
  if (n <= 0) return std::string();
  buf[n] = '\0';
  return std::string(buf);
}

// ------------------------------------------------------------------ strings

bool py_isspace(unsigned char c) {
  return c == ' ' || c == '\t' || c == '\n' || c == '\r' || c == '\f' || c == '\v';
}

std::string py_strip(const std::string& s) {
  std::size_t b = 0, e = s.size();
  while (b < e && py_isspace(static_cast<unsigned char>(s[b]))) ++b;
  while (e > b && py_isspace(static_cast<unsigned char>(s[e - 1]))) --e;
  return s.substr(b, e - b);
}

// Python str.lstrip("<set>") for the sets we use: "●*" (a character set, so the
// UTF-8 bullet counts as one character to strip).
std::string py_lstrip_set(const std::string& s, const std::string& chars) {
  std::size_t i = 0;
  while (i < s.size()) {
    bool matched = false;
    for (std::size_t k = 0; k < chars.size();) {
      unsigned char c = static_cast<unsigned char>(chars[k]);
      std::size_t len = 1;
      if (c >= 0xF0) len = 4;
      else if (c >= 0xE0) len = 3;
      else if (c >= 0xC0) len = 2;
      if (s.compare(i, len, chars, k, len) == 0) {
        i += len;
        matched = true;
        break;
      }
      k += len;
    }
    if (!matched) break;
  }
  return s.substr(i);
}

std::string strip_chars(const std::string& s, const std::string& chars) {
  std::size_t b = 0, e = s.size();
  while (b < e && chars.find(s[b]) != std::string::npos) ++b;
  while (e > b && chars.find(s[e - 1]) != std::string::npos) --e;
  return s.substr(b, e - b);
}

std::vector<std::string> splitlines(const std::string& s) {
  std::vector<std::string> out;
  std::size_t i = 0, start = 0;
  while (i < s.size()) {
    char c = s[i];
    if (c == '\n' || c == '\r') {
      out.push_back(s.substr(start, i - start));
      if (c == '\r' && i + 1 < s.size() && s[i + 1] == '\n') ++i;
      ++i;
      start = i;
      continue;
    }
    ++i;
  }
  if (start < s.size()) out.push_back(s.substr(start));
  return out;
}

std::vector<std::string> split_ws(const std::string& s) {
  return split_ws(s, std::numeric_limits<std::size_t>::max());
}

std::vector<std::string> split_ws(const std::string& s, std::size_t maxsplit) {
  std::vector<std::string> out;
  std::size_t i = 0;
  while (true) {
    while (i < s.size() && py_isspace(static_cast<unsigned char>(s[i]))) ++i;
    if (i >= s.size()) break;
    if (out.size() == maxsplit) {
      out.push_back(s.substr(i));
      break;
    }
    std::size_t start = i;
    while (i < s.size() && !py_isspace(static_cast<unsigned char>(s[i]))) ++i;
    out.push_back(s.substr(start, i - start));
  }
  return out;
}

std::string join(const std::vector<std::string>& v, const std::string& sep) {
  std::string out;
  for (std::size_t i = 0; i < v.size(); ++i) {
    if (i) out += sep;
    out += v[i];
  }
  return out;
}

std::string rsplit_last(const std::string& s, char sep) {
  std::size_t pos = s.rfind(sep);
  if (pos == std::string::npos) return s;
  return s.substr(pos + 1);
}

bool starts_with(const std::string& s, const std::string& p) {
  return s.size() >= p.size() && s.compare(0, p.size(), p) == 0;
}

bool ends_with(const std::string& s, const std::string& p) {
  return s.size() >= p.size() && s.compare(s.size() - p.size(), p.size(), p) == 0;
}

bool is_digits(const std::string& s) {
  if (s.empty()) return false;
  for (unsigned char c : s)
    if (c < '0' || c > '9') return false;
  return true;
}

std::optional<long long> to_int(const std::string& raw) {
  std::string s = py_strip(raw);
  if (s.empty()) return std::nullopt;
  errno = 0;
  char* endp = nullptr;
  long long v = std::strtoll(s.c_str(), &endp, 10);
  if (errno != 0 || endp == s.c_str() || *endp != '\0') return std::nullopt;
  return v;
}

std::optional<double> to_float(const std::string& raw) {
  std::string s = py_strip(raw);
  if (s.empty()) return std::nullopt;
  errno = 0;
  char* endp = nullptr;
  double v = std::strtod(s.c_str(), &endp);
  if (endp == s.c_str() || *endp != '\0') return std::nullopt;
  return v;
}

}  // namespace hlab
