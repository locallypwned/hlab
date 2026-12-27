// cmd_server.cpp - llama-server processes (pgrep) + /health and /props probes.
#include <algorithm>

#include "hlab.h"

namespace hlab {
namespace {

// A pgrep line is "<pid> <argv...>"; anything shorter ends in Short.
enum class ProcRow { Ok, Short, BadPid };
// Where a --port/-m/-c/--alias scan stands.
enum class ArgvScan { Searching, Found };

struct LlamaProc {
  long long pid = 0;
  long long port = 8080;
  std::string model;
  std::string ctx;
  std::string alias;
};

struct ProcReading {
  ProcRow state = ProcRow::Short;
  LlamaProc proc;
};

// Python _argv_flag: first token equal to a flag wins (value = next token), or
// the "--flag=value" form.
std::optional<std::string> argv_flag(const std::vector<std::string>& argv,
                                     const std::vector<std::string>& flags) {
  for (std::size_t i = 0; i < argv.size(); ++i) {
    for (const auto& fl : flags) {
      if (argv[i] == fl && i + 1 < argv.size()) return argv[i + 1];
      if (starts_with(argv[i], fl + "=")) {
        std::size_t eq = argv[i].find('=');
        return argv[i].substr(eq + 1);
      }
    }
  }
  return std::nullopt;
}

ProcReading parse_proc_line(const std::string& line) {
  ProcReading r;
  auto parts = split_ws(line, 1);
  if (parts.size() < 2) {
    r.state = ProcRow::Short;
    return r;
  }
  auto pid = to_int(parts[0]);
  if (!pid) {
    r.state = ProcRow::BadPid;
    return r;
  }
  r.proc.pid = *pid;
  auto argv = split_ws(parts[1]);
  auto port = argv_flag(argv, {"--port"});
  ArgvScan scan = ArgvScan::Searching;
  switch (scan) {
    case ArgvScan::Searching:
      if (port && is_digits(*port)) r.proc.port = std::stoll(*port);
      else r.proc.port = 8080;
      break;
    case ArgvScan::Found: break;
  }
  r.proc.model = argv_flag(argv, {"-m", "--model"}).value_or("-");
  r.proc.ctx = argv_flag(argv, {"-c", "--ctx-size"}).value_or("-");
  r.proc.alias = argv_flag(argv, {"--alias"}).value_or("-");
  r.state = ProcRow::Ok;
  return r;
}

std::vector<LlamaProc> llama_procs() {
  std::vector<LlamaProc> procs;
  RC rc = run({"pgrep", "-x", "-a", "llama-server"}, 5);
  if (rc.rc != 0) return procs;
  for (const auto& line : splitlines(py_strip(rc.out))) {
    ProcReading r = parse_proc_line(line);
    switch (r.state) {
      case ProcRow::Short:
      case ProcRow::BadPid: continue;
      case ProcRow::Ok: break;
    }
    procs.push_back(std::move(r.proc));
  }
  return procs;
}

// /props -> alias, model path, n_ctx, total_slots; std::nullopt when the
// endpoint answers nothing usable.
struct Props {
  std::string alias = "-";
  std::string model = "-";
  std::optional<long long> n_ctx;
  std::optional<long long> slots;
};

std::optional<Props> fetch_props(int port) {
  Http h = http_get(sfmt("http://127.0.0.1:%d/props", port), 2.0);
  if (h.error || !h.status || *h.status != 200) return std::nullopt;
  J d;
  if (!parse(h.body, d) || !d.is_obj()) return std::nullopt;
  Props p;
  p.alias = d.get_str("model_alias").value_or("-");
  p.model = d.get_str("model_path").value_or("-");
  const J* gen = d.find("default_generation_settings");
  if (gen && gen->is_obj()) p.n_ctx = gen->get_int("n_ctx");
  p.slots = d.get_int("total_slots");
  return p;
}

}  // namespace

J cmd_server() {
  std::vector<LlamaProc> procs = llama_procs();

  std::vector<int> ports;
  for (const auto& endpoint : config_model_endpoints()) ports.push_back(endpoint.port);
  for (const auto& tool : config_tools()) ports.push_back(tool.port);
  for (const auto& p : procs) ports.push_back(static_cast<int>(p.port));
  std::sort(ports.begin(), ports.end());
  ports.erase(std::unique(ports.begin(), ports.end()), ports.end());

  std::vector<ProbeState> states;
  states.reserve(ports.size());

  J endpoints = J::arr();
  for (int port : ports) {
    Probe h = probe_url(sfmt("http://127.0.0.1:%d/health", port), 2.0);
    ProbeState st = probe_state(h);
    std::optional<Props> props;
    if (st == ProbeState::Up) props = fetch_props(port);
    states.push_back(st);

    J e = J::obj();
    e.add("port", J::integer(port));
    e.add("up", J::boolean(st == ProbeState::Up));
    e.add("http_status", h.http_status ? J::integer(*h.http_status) : J::nul());
    e.add("latency_ms", J::flt(h.latency_ms));
    e.add("error", h.error ? J::str(*h.error) : J::nul());
    e.add("alias", props ? J::str(props->alias) : J::nul());
    e.add("model", props ? J::str(props->model) : J::nul());
    e.add("n_ctx", (props && props->n_ctx) ? J::integer(*props->n_ctx) : J::nul());
    e.add("slots", (props && props->slots) ? J::integer(*props->slots) : J::nul());
    endpoints.push(e);
  }

  J processes = J::arr();
  for (const auto& p : procs) {
    J o = J::obj();
    o.add("pid", J::integer(p.pid));
    o.add("port", J::integer(p.port));
    o.add("model", J::str(p.model));
    o.add("ctx", J::str(p.ctx));
    o.add("alias", J::str(p.alias));
    processes.push(o);
  }

  J d = J::obj();
  d.add("running", J::integer(static_cast<long long>(procs.size())));
  d.add("processes", processes);
  d.add("endpoints", endpoints);
  d.add("configured", J::boolean(!ports.empty()));
  d.add("all_up", J::boolean(!states.empty() && all_up(states)));
  return d;
}

Lines render_server(const J& d) {
  Lines lines;
  lines.push_back(sfmt("llama-server procs: %lld", d.get_int("running").value_or(0)));
  const J* configured = d.find("configured");
  if (configured && configured->t == J::BOOL && !configured->b) {
    lines.push_back("endpoints: not configured");
  }
  for (const auto& p : d.find("processes")->a) {
    lines.push_back(sfmt("pid %lld: port %lld, %s, ctx %s, alias %s", p.find("pid")->i,
                         p.find("port")->i, rsplit_last(p.find("model")->s, '/').c_str(),
                         p.find("ctx")->s.c_str(), p.find("alias")->s.c_str()));
  }
  for (const auto& e : d.find("endpoints")->a) {
    if (e.find("up")->b) {
      const J* ctx = e.find("n_ctx");
      const J* slots = e.find("slots");
      const J* alias = e.find("alias");
      lines.push_back(sfmt("%lld: up, %s, ctx %s, %s slots, %.1f ms", e.find("port")->i,
                           (alias->t == J::STR && !alias->s.empty()) ? alias->s.c_str() : "-",
                           ctx->t == J::INT ? std::to_string(ctx->i).c_str() : "-",
                           slots->t == J::INT ? std::to_string(slots->i).c_str() : "-",
                           e.find("latency_ms")->as_double()));
    } else {
      const J* err = e.find("error");
      const J* status = e.find("http_status");
      const std::string reason =
          (err->t == J::STR && !err->s.empty())
              ? err->s
              : "http " + (status->t == J::INT ? std::to_string(status->i) : std::string("None"));
      lines.push_back(sfmt("%lld: down (%s)", e.find("port")->i, reason.c_str()));
    }
  }
  return lines;
}

}  // namespace hlab
