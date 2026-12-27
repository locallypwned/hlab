// cmd_models.cpp - HTTP health probes for configured model endpoints.
#include "hlab.h"

namespace hlab {
namespace {

struct EndpointReading {
  std::string name;
  std::string url;
  Probe probe;
  ProbeState state = ProbeState::TransportError;
};

}  // namespace

J cmd_models() {
  std::vector<NamedUrl> endpoints = config_model_endpoints();
  std::vector<EndpointReading> readings;
  readings.reserve(endpoints.size());

  for (const auto& endpoint : endpoints) {
    EndpointReading r;
    r.name = endpoint.name;
    r.url = endpoint.url;
    r.probe = probe_url(r.url, 3.0);
    r.state = probe_state(r.probe);
    readings.push_back(std::move(r));
  }

  std::vector<ProbeState> states;
  states.reserve(readings.size());
  J endpoints_json = J::arr();
  for (const auto& r : readings) {
    states.push_back(r.state);
    J e = J::obj();
    e.add("up", J::boolean(r.state == ProbeState::Up));
    e.add("http_status", r.probe.http_status ? J::integer(*r.probe.http_status) : J::nul());
    e.add("latency_ms", J::flt(r.probe.latency_ms));
    e.add("error", r.probe.error ? J::str(*r.probe.error) : J::nul());
    e.add("name", J::str(r.name));
    e.add("url", J::str(r.url));
    endpoints_json.push(e);
  }

  J d = J::obj();
  d.add("endpoints", endpoints_json);
  d.add("configured", J::boolean(!endpoints.empty()));
  d.add("all_up", J::boolean(!states.empty() && all_up(states)));
  return d;
}

Lines render_models(const J& d) {
  Lines lines;
  const J* configured = d.find("configured");
  if (configured && configured->t == J::BOOL && !configured->b) {
    lines.push_back("endpoints: not configured");
  }
  for (const auto& e : d.find("endpoints")->a) {
    const bool up = e.find("up")->b;
    const J* err = e.find("error");
    const J* status = e.find("http_status");
    const std::string status_text =
        status->t == J::INT ? std::to_string(status->i) : std::string("None");
    std::string extra;
    if (!up) {
      const std::string reason =
          (err->t == J::STR && !err->s.empty()) ? err->s : ("http " + status_text);
      extra = " (" + reason + ")";
    }
    lines.push_back(sfmt("%s: %s, %.1f ms, http %s%s", e.find("name")->s.c_str(),
                         up ? "up" : "down", e.find("latency_ms")->as_double(),
                         status_text.c_str(), extra.c_str()));
  }
  lines.push_back(std::string("all_up: ") + (d.find("all_up")->b ? "yes" : "no"));
  return lines;
}

}  // namespace hlab
