// hlab.h - shared declarations for the C++20 reimplementation of hlab.
//
// One header per concern would only move the same declarations around; this
// file is grouped by concern instead:
//   fmt   - number / duration / percentage formatting (Python-identical)
//   sys   - subprocess capture, /proc + PATH readers, mount detection
//   http  - plain-HTTP GET to 127.0.0.1 with an explicit timeout
//   cmds  - cmd_x() collect + render_x() format pairs, one file each
#pragma once

#include <optional>
#include <stdexcept>
#include <string>
#include <utility>
#include <vector>

#include "json.h"

namespace hlab {

// ------------------------------------------------------------------ errors

// A subcommand could not get its facts (Python: class Fail).
struct Fail : std::runtime_error {
  explicit Fail(const std::string& msg) : std::runtime_error(msg) {}
};

using Lines = std::vector<std::string>;

// ------------------------------------------------------------------ fmt

std::string sfmt(const char* fmt, ...) __attribute__((format(printf, 1, 2)));

double gib(long long nbytes);            // bytes / 1024**3
std::string fmt_dur(double seconds);     // 3d 4h 5m / 4h 5m / 5m 6s
std::string mib_str(long long nbytes);   // "%.0f MiB" or "%.2f GiB"
double py_round(double x, int nd);       // round to nd decimals (half-even)
std::string ut_slice(const std::string& s, std::size_t max_codepoints);
std::string py_list_repr(const std::vector<int>& v);     // "[1, 2]"
std::string py_list_repr(const std::vector<std::string>& v);  // "['/', '/boot']"

// ------------------------------------------------------------------ sys

struct RC {
  int rc = 0;
  std::string out;
  std::string err;
};

// Run a command, capture stdout/stderr separately, never throw on rc != 0.
RC run(const std::vector<std::string>& cmd, int timeout_s = 10);
// Same, but raise Fail() when the command exits non-zero.
std::string need(const std::vector<std::string>& cmd, int timeout_s = 10);

bool which(const std::string& prog);
bool slurp(const std::string& path, std::string& out);  // whole-file read
bool ismount(const std::string& path);                  // Python os.path.ismount
double mono_s();                                        // monotonic seconds
double epoch_s();                                       // wall-clock seconds
std::string exe_path();                                 // /proc/self/exe

bool py_isspace(unsigned char c);
std::string py_strip(const std::string& s);
std::string py_lstrip_set(const std::string& s, const std::string& chars);
std::vector<std::string> splitlines(const std::string& s);
std::vector<std::string> split_ws(const std::string& s);  // Python str.split()
std::vector<std::string> split_ws(const std::string& s, std::size_t maxsplit);
std::string join(const std::vector<std::string>& v, const std::string& sep);
std::string rsplit_last(const std::string& s, char sep);  // s.rsplit(sep, 1)[-1]
std::string strip_chars(const std::string& s, const std::string& chars);
bool starts_with(const std::string& s, const std::string& p);
bool ends_with(const std::string& s, const std::string& p);
std::optional<long long> to_int(const std::string& s);   // Python int(str)
std::optional<double> to_float(const std::string& s);    // Python float(str)
bool is_digits(const std::string& s);

// ------------------------------------------------------------------ http

struct Probe {               // result of a liveness probe (Python _probe)
  bool up = false;
  std::optional<int> http_status;
  double latency_ms = 0.0;
  std::optional<std::string> error;
};

struct Http {                // result of a full GET (Python _get)
  std::optional<int> status;
  std::string body;
  double latency_ms = 0.0;
  std::optional<std::string> error;
};

Probe probe_url(const std::string& url, double timeout_s = 3.0);
Http http_get(const std::string& url, double timeout_s = 3.0);

// Per-endpoint liveness state. Every aggregate (all_up) is derived from a
// vector of these, never re-derived from the JSON.
enum class ProbeState { Up, HttpError, TransportError };
ProbeState probe_state(const Probe& p);
bool all_up(const std::vector<ProbeState>& states);

// Python's str() of an optional int: "None" when absent.
std::string py_str(const std::optional<int>& v);

// ------------------------------------------------------- local configuration
//
// Optional local checks are configured by environment. Host-specific names,
// paths, ports, and URLs are not compiled in.

struct NamedUrl {
  std::string name;
  std::string url;
  std::string base;
  int port = 0;
  std::string path;
};

struct WebServiceConfig {
  NamedUrl endpoint;
  std::string kind;
};

struct ToolConfig {
  std::string name;
  std::string unit;
  int port = 0;
};

std::vector<std::string> config_user_units();
std::vector<std::string> config_system_units();
std::vector<std::string> config_mounts();
std::optional<std::string> config_media_mount();
std::vector<std::pair<std::string, std::string>> config_media_libraries();
std::vector<NamedUrl> config_model_endpoints();
std::vector<WebServiceConfig> config_web_services();
std::optional<NamedUrl> config_jellyfin_url();
std::vector<ToolConfig> config_tools();
std::string config_tool_state_dir();

// ------------------------------------------------------- media-stack probes
//
// Jellyfin's credential-free public-info endpoint is probed by both `web`
// (one configured row) and `media` (identity), so the probe outcome is one
// explicit enumerator. No credential is ever sent.

enum class JellyfinState {
  Named,           // http 200 and the body carries ServerName and Version
  Unnamed,         // http 200, no usable identity in the body
  HttpError,       // answered, but with a non-200 status
  TransportError,  // never answered (refused / timeout / protocol / resolve)
};

struct JellyfinProbe {
  Http http;
  JellyfinState state = JellyfinState::TransportError;
  std::optional<std::string> name;
  std::optional<std::string> version;
};

JellyfinProbe probe_jellyfin(const std::string& url, double timeout_s = 3.0);
JellyfinProbe classify_jellyfin(Http h);  // pure: the state of one response
bool jellyfin_up(const JellyfinProbe& p);                  // state == 200 only
std::string jellyfin_detail(const JellyfinProbe& p);       // "<name> <version>" / "http 200" / error text

// ------------------------------------------------------------------ commands

J cmd_status();
Lines render_status(const J& d);

J cmd_services();
Lines render_services(const J& d);

J gpu_data();          // shared by status and gpu
J cmd_gpu();
Lines render_gpu(const J& d);

J cmd_disks();
Lines render_disks(const J& d);

// One df row for one mount point; shared by `disks` and `media`.
struct MountFacts {
  std::string device, size, used, avail, use_pct, mount;
};

// df -h over the given mount points: rows in df order, header skipped, rows
// with fewer than six fields dropped. Throws Fail when df fails or lists none.
std::vector<MountFacts> df_mounts(const std::vector<std::string>& mounts);

J cmd_media();
Lines render_media(const J& d);

J cmd_docker();
Lines render_docker(const J& d);

J cmd_models();
Lines render_models(const J& d);

J cmd_web();
Lines render_web(const J& d);

J cmd_net();
Lines render_net(const J& d);

J cmd_ports();
Lines render_ports(const J& d);

J cmd_server();
Lines render_server(const J& d);

J cmd_errors();
Lines render_errors(const J& d);

J cmd_units();
Lines render_units(const J& d);

J cmd_top();
Lines render_top(const J& d);

J cmd_tools();
Lines render_tools(const J& d);

J cmd_selftest();
Lines render_selftest(const J& d);

// bus client parity (cmd_bus.cpp): status | watch | cmd. The agent stays rhlab.
int bus_main(const std::vector<std::string>& args);

// command table (main.cpp), shared with selftest
struct CmdDef {
  const char* name;
  J (*collect)();
  Lines (*render)(const J&);
};
const std::vector<CmdDef>& command_table();

extern const char* const kGitVersion;  // "1.3"

}  // namespace hlab
