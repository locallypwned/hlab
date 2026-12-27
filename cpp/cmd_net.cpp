// cmd_net.cpp - tailnet identity + peer online/offline from tailscale status.
#include <algorithm>

#include "hlab.h"

namespace hlab {
namespace {

// A Peer entry is either a real named peer or one of tailscale's inline
// ingress/service rows, which `tailscale status` also hides.
enum class PeerKind { Named, InlineNode };

struct Peer {
  std::string name;
  bool online = false;
  std::string os;
  std::string ip;
  PeerKind kind = PeerKind::InlineNode;
};

struct NetReading {
  std::optional<std::string> node;
  std::optional<std::string> ip;
  std::optional<std::string> backend;
  std::vector<Peer> peers;
  std::size_t online = 0;
};

std::vector<std::string> string_array(const J* arr) {
  std::vector<std::string> out;
  if (!arr || !arr->is_arr()) return out;
  out.reserve(arr->a.size());
  for (const auto& item : arr->a)
    if (item.is_str()) out.push_back(item.s);
  return out;
}

std::string first_v4(const std::vector<std::string>& ips) {
  for (const auto& ip : ips)
    if (ip.find(':') == std::string::npos) return ip;
  return std::string();
}

NetReading parse_status(const J& raw) {
  NetReading r;
  const J* self = raw.find("Self");
  if (self && self->is_obj()) {
    r.node = self->get_str("HostName");
    auto ips = string_array(self->find("TailscaleIPs"));
    std::string v4 = first_v4(ips);
    if (!v4.empty()) r.ip = v4;
    else if (!ips.empty()) r.ip = ips.front();
  }
  r.backend = raw.get_str("BackendState");

  const J* peers = raw.find("Peer");
  if (peers && peers->is_obj()) {
    r.peers.reserve(peers->o.size());
    for (const auto& kv : peers->o) {
      const J& p = kv.second;
      if (!p.is_obj()) continue;
      std::string dns = p.get_str("DNSName").value_or("");
      Peer peer;
      switch (dns.empty() ? PeerKind::InlineNode : PeerKind::Named) {
        case PeerKind::InlineNode: continue;
        case PeerKind::Named: peer.kind = PeerKind::Named; break;
      }
      std::size_t dot = dns.find('.');
      peer.name = dot == std::string::npos ? dns : dns.substr(0, dot);
      const J* on = p.find("Online");
      peer.online = on && on->truthy();
      // Python: p.get("OS") or "-" - a missing key AND an empty string both
      // render as "-" (tailscale reports OS: "" for a peer that has not
      // reported one), so value_or() alone is not enough.
      const std::string os = p.get_str("OS").value_or("");
      peer.os = os.empty() ? "-" : os;
      auto pips = string_array(p.find("TailscaleIPs"));
      std::string v4 = first_v4(pips);
      peer.ip = v4.empty() ? "-" : v4;
      r.peers.push_back(std::move(peer));
    }
  }
  // Python: sort(key=lambda x: (not x["online"], x["name"])) - online first,
  // then by name; stable for equal keys.
  std::stable_sort(r.peers.begin(), r.peers.end(), [](const Peer& a, const Peer& b) {
    if (a.online != b.online) return a.online;
    return a.name < b.name;
  });
  for (const auto& p : r.peers)
    if (p.online) ++r.online;
  return r;
}

}  // namespace

J cmd_net() {
  auto unavailable = [](const std::string& reason) {
    J d = J::obj();
    d.add("node", J::nul());
    d.add("ip", J::nul());
    d.add("backend", J::nul());
    d.add("peers_total", J::integer(0));
    d.add("peers_online", J::integer(0));
    d.add("peers", J::arr());
    d.add("available", J::boolean(false));
    d.add("error", J::str(reason));
    d.add("skip_reason", J::str(reason));
    return d;
  };
  if (!which("tailscale")) return unavailable("tailscale not found");
  std::string out;
  try {
    out = need({"tailscale", "status", "--json"}, 15);
  } catch (const Fail& e) {
    return unavailable(e.what());
  }
  J raw;
  std::string err;
  if (!parse(out, raw, &err)) {
    return unavailable("tailscale status --json unparsable: " + err);
  }
  if (!raw.is_obj()) {
    return unavailable("tailscale status --json unparsable: not an object");
  }

  NetReading r = parse_status(raw);
  J peers = J::arr();
  for (const auto& peer : r.peers) {
    J o = J::obj();
    o.add("name", J::str(peer.name));
    o.add("online", J::boolean(peer.online));
    o.add("os", J::str(peer.os));
    o.add("ip", J::str(peer.ip));
    peers.push(o);
  }

  J d = J::obj();
  d.add("node", r.node ? J::str(*r.node) : J::nul());
  d.add("ip", r.ip ? J::str(*r.ip) : J::nul());
  d.add("backend", r.backend ? J::str(*r.backend) : J::nul());
  d.add("peers_total", J::integer(static_cast<long long>(r.peers.size())));
  d.add("peers_online", J::integer(static_cast<long long>(r.online)));
  d.add("peers", peers);
  d.add("available", J::boolean(true));
  d.add("error", J::nul());
  d.add("skip_reason", J::nul());
  return d;
}

Lines render_net(const J& d) {
  const J* available = d.find("available");
  if (available && available->t == J::BOOL && !available->b) {
    return {"net: unavailable (" + d.get_str("error").value_or("unknown") + ")"};
  }
  Lines lines;
  const J* node = d.find("node");
  const J* ip = d.find("ip");
  lines.push_back("ip: " + (ip->t == J::STR ? ip->s : std::string("None")));
  lines.push_back("node: " + (node->t == J::STR ? node->s : std::string("None")));
  lines.push_back(sfmt("peers: %lld online / %lld total", d.get_int("peers_online").value_or(0),
                       d.get_int("peers_total").value_or(0)));
  for (const auto& p : d.find("peers")->a) {
    lines.push_back(p.find("name")->s + ": " + (p.find("online")->b ? "online" : "offline"));
  }
  return lines;
}

}  // namespace hlab
