// cmd_web.cpp - app-level readiness for configured loopback web services.
//
// Readiness is app specific, so the expectation is an explicit state:
//   StatusUp       endpoint must answer {"status":"UP"}
//   JsonList       endpoint must answer a JSON array
//   PublicInfo     endpoint must answer 200 with ServerName + Version
//   RootPage       endpoint must answer 200, or 401/403 for a login page
#include "hlab.h"

namespace hlab {

namespace {

enum class WebExpect { StatusUp, JsonList, PublicInfo, RootPage };
// Payload verdict per service, kept separate from the transport verdict.
enum class PayloadVerdict { Good, NotUp, Unparsable, NotAList };

WebExpect expect_for(const std::string& kind) {
  if (kind == "status-up") return WebExpect::StatusUp;
  if (kind == "json-list") return WebExpect::JsonList;
  if (kind == "public-info") return WebExpect::PublicInfo;
  return WebExpect::RootPage;
}

struct Reading {
  std::string name;
  std::string port;
  std::string base;
  std::string health_url;
  Http http;
  ProbeState state = ProbeState::TransportError;
  PayloadVerdict verdict = PayloadVerdict::Unparsable;
  std::optional<std::string> detail;
};

// A payload failure is a transport-level failure as far as the aggregate is
// concerned: only ProbeState::Up counts towards all_up.
ProbeState state_of(bool up, const std::optional<std::string>& err) {
  if (up) return ProbeState::Up;
  if (err && err->compare(0, 5, "http ") == 0) return ProbeState::HttpError;
  return ProbeState::TransportError;
}

// The error text the contract asks for on failure: the error name when the
// exchange failed ("ConnectionRefusedError"), else the status as Python's
// HTTPError would render it ("http 503"), else a bare OSError.
std::string http_error_text(const Http& h) {
  if (h.error && !h.error->empty()) return *h.error;
  if (h.status) return "http " + std::to_string(*h.status);
  return "OSError";
}

}  // namespace

bool jellyfin_up(const JellyfinProbe& p) {
  switch (p.state) {
    case JellyfinState::Named:
    case JellyfinState::Unnamed: return true;
    case JellyfinState::HttpError:
    case JellyfinState::TransportError: return false;
  }
  return false;
}

std::string jellyfin_detail(const JellyfinProbe& p) {
  switch (p.state) {
    case JellyfinState::Named: return *p.name + " " + *p.version;
    case JellyfinState::Unnamed: return "http 200";
    case JellyfinState::HttpError:
    case JellyfinState::TransportError: return http_error_text(p.http);
  }
  return http_error_text(p.http);
}

JellyfinProbe classify_jellyfin(Http h) {
  JellyfinProbe p;
  p.http = std::move(h);
  if (!p.http.status) {
    p.state = JellyfinState::TransportError;
    return p;
  }
  if (*p.http.status != 200) {
    p.state = JellyfinState::HttpError;
    return p;
  }
  J parsed;
  if (parse(p.http.body, parsed) && parsed.is_obj()) {
    auto name = parsed.get_str("ServerName");
    auto version = parsed.get_str("Version");
    if (name && version && !name->empty() && !version->empty()) {
      p.name = std::move(name);
      p.version = std::move(version);
      p.state = JellyfinState::Named;
      return p;
    }
  }
  p.state = JellyfinState::Unnamed;  // up, but it will not name itself
  return p;
}

JellyfinProbe probe_jellyfin(const std::string& url, double timeout_s) {
  return classify_jellyfin(http_get(url, timeout_s));
}

J cmd_web() {
  std::vector<WebServiceConfig> services = config_web_services();
  std::vector<Reading> readings;
  readings.reserve(services.size());

  for (const auto& service : services) {
    Reading r;
    r.name = service.endpoint.name;
    r.base = service.endpoint.base;
    r.health_url = service.endpoint.url;
    r.port = std::to_string(service.endpoint.port);

    switch (expect_for(service.kind)) {
      case WebExpect::StatusUp: {
        r.http = http_get(r.health_url, 3.0);
        J parsed;
        const bool status200 = r.http.status && *r.http.status == 200;
        const bool ok = status200 && parse(r.http.body, parsed);
        const bool up = ok && parsed.is_obj() && parsed.get_str("status").value_or("") == "UP";
        r.verdict = up ? PayloadVerdict::Good : PayloadVerdict::NotUp;
        r.detail = "health " + std::string(up ? "UP" : "NOT_UP");
        break;
      }
      case WebExpect::JsonList: {
        r.http = http_get(r.health_url, 3.0);
        J parsed;
        const bool status200 = r.http.status && *r.http.status == 200;
        const bool ok = status200 && parse(r.http.body, parsed);
        if (ok && parsed.is_arr()) {
          std::vector<std::string> names;
          names.reserve(parsed.a.size());
          for (const auto& item : parsed.a) {
            names.push_back(item.is_str() ? item.s : std::string("None"));
          }
          r.verdict = PayloadVerdict::Good;
          r.detail = "providers=" + join(names, ",");
        } else {
          r.verdict = PayloadVerdict::Unparsable;
          r.detail = "unexpected payload";
        }
        break;
      }
      case WebExpect::PublicInfo: {
        JellyfinProbe probe = probe_jellyfin(r.health_url, 3.0);
        r.http = probe.http;
        r.verdict = jellyfin_up(probe) ? PayloadVerdict::Good : PayloadVerdict::NotUp;
        r.detail = jellyfin_detail(probe);
        break;
      }
      case WebExpect::RootPage: {
        r.http = http_get(r.health_url, 3.0);
        const bool up = r.http.status &&
                        (*r.http.status == 200 || *r.http.status == 401 || *r.http.status == 403);
        r.verdict = up ? PayloadVerdict::Good : PayloadVerdict::NotUp;
        if (r.http.status && *r.http.status == 200) r.detail = "reachable";
        else if (r.http.status && (*r.http.status == 401 || *r.http.status == 403)) r.detail = "auth required";
        else r.detail = std::nullopt;
        if (up && r.http.status && *r.http.status != 200) {
          r.http.error = "http " + std::to_string(*r.http.status);
        }
        break;
      }
    }
    readings.push_back(std::move(r));
  }

  std::vector<ProbeState> states;
  states.reserve(readings.size());
  J services_json = J::arr();
  for (std::size_t i = 0; i < readings.size(); ++i) {
    auto& r = readings[i];
    bool up = r.verdict == PayloadVerdict::Good;
    std::optional<std::string> err = r.http.error;
    if (r.http.status && *r.http.status == 200 && !up) err = "unexpected payload";
    if (up) err = std::nullopt;
    states.push_back(state_of(up, r.http.error));

    J row = J::obj();
    row.add("name", J::str(r.name));
    row.add("port", J::str(r.port));
    row.add("base", J::str(r.base));
    row.add("health_url", J::str(r.health_url));
    row.add("kind", J::str(services[i].kind));
    row.add("up", J::boolean(up));
    row.add("http_status", r.http.status ? J::integer(*r.http.status) : J::nul());
    row.add("latency_ms", J::flt(r.http.latency_ms));
    row.add("detail", r.detail ? J::str(*r.detail) : J::nul());
    row.add("error", err ? J::str(*err) : J::nul());
    services_json.push(row);
  }

  J d = J::obj();
  d.add("services", services_json);
  d.add("configured", J::boolean(!services.empty()));
  d.add("all_up", J::boolean(!states.empty() && all_up(states)));
  return d;
}

Lines render_web(const J& d) {
  Lines lines;
  const J* configured = d.find("configured");
  if (configured && configured->t == J::BOOL && !configured->b) {
    lines.push_back("services: not configured");
  }
  for (const auto& s : d.find("services")->a) {
    const bool up = s.find("up")->b;
    const J* detail = s.find("detail");
    const J* err = s.find("error");
    const J* status = s.find("http_status");
    std::string joined = std::string(up ? "up" : "down") + " :" + s.find("port")->s + ", " +
                         s.find("base")->s;
    if (detail->t == J::STR && !detail->s.empty()) joined += ", " + detail->s;
    if (up) {
      joined += sfmt(", %.1f ms", s.find("latency_ms")->as_double());
    } else {
      const std::string reason =
          (err->t == J::STR && !err->s.empty())
              ? err->s
              : "http " + (status->t == J::INT ? std::to_string(status->i) : std::string("None"));
      joined += ", (" + reason + ")";
    }
    lines.push_back(s.find("name")->s + ": " + joined);
  }
  lines.push_back(std::string("all_up: ") + (d.find("all_up")->b ? "yes" : "no"));
  return lines;
}

}  // namespace hlab
