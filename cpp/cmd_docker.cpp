// cmd_docker.cpp - docker ps: name, status, image per running container.
#include "hlab.h"

namespace hlab {
namespace {

// A ps row carries exactly three tab separated fields.
enum class DockerRow { Ok, TooFewFields, BlankLine };

struct Container {
  std::string name, status, image;
};

struct DockerReading {
  DockerRow state = DockerRow::BlankLine;
  Container row;
};

DockerReading parse_row(const std::string& line) {
  DockerReading r;
  std::vector<std::string> f;
  std::size_t pos = 0;
  while (true) {
    std::size_t tab = line.find('\t', pos);
    if (tab == std::string::npos) {
      f.push_back(line.substr(pos));
      break;
    }
    f.push_back(line.substr(pos, tab - pos));
    pos = tab + 1;
  }
  if (py_strip(line).empty()) {
    r.state = DockerRow::BlankLine;
    return r;
  }
  switch (f.size() < 3 ? DockerRow::TooFewFields : DockerRow::Ok) {
    case DockerRow::TooFewFields: return r;
    case DockerRow::BlankLine:
    case DockerRow::Ok: break;
  }
  r.row.name = f[0];
  r.row.status = f[1];
  r.row.image = f[2];
  r.state = DockerRow::Ok;
  return r;
}

}  // namespace

J cmd_docker() {
  auto unavailable = [](const std::string& reason) {
    J d = J::obj();
    d.add("count", J::integer(0));
    d.add("containers", J::arr());
    d.add("available", J::boolean(false));
    d.add("error", J::str(reason));
    d.add("skip_reason", J::str(reason));
    return d;
  };
  if (!which("docker")) return unavailable("docker not found");
  std::string out;
  try {
    out = need({"docker", "ps", "--format", "{{.Names}}\t{{.Status}}\t{{.Image}}"}, 15);
  } catch (const Fail& e) {
    return unavailable(e.what());
  }

  std::vector<Container> rows;
  for (const auto& line : splitlines(py_strip(out))) {
    DockerReading r = parse_row(line);
    switch (r.state) {
      case DockerRow::BlankLine:
      case DockerRow::TooFewFields: continue;
      case DockerRow::Ok: break;
    }
    rows.push_back(r.row);
  }

  J containers = J::arr();
  for (const auto& c : rows) {
    J o = J::obj();
    o.add("name", J::str(c.name));
    o.add("status", J::str(c.status));
    o.add("image", J::str(c.image));
    containers.push(o);
  }

  J d = J::obj();
  d.add("count", J::integer(static_cast<long long>(rows.size())));
  d.add("containers", containers);
  d.add("available", J::boolean(true));
  d.add("error", J::nul());
  d.add("skip_reason", J::nul());
  return d;
}

Lines render_docker(const J& d) {
  const J* available = d.find("available");
  if (available && available->t == J::BOOL && !available->b) {
    return {"docker: unavailable (" + d.get_str("error").value_or("unknown") + ")"};
  }
  Lines lines;
  const J* containers = d.find("containers");
  if (containers->a.empty()) {
    lines.push_back("containers: 0");
    return lines;
  }
  lines.push_back(sfmt("count: %lld", d.get_int("count").value_or(0)));
  for (const auto& c : containers->a) {
    lines.push_back(c.find("name")->s + ": " + c.find("status")->s + " | " +
                    c.find("image")->s);
  }
  return lines;
}

}  // namespace hlab
