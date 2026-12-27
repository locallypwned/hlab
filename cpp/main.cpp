// main.cpp - argv handling and the top-level subcommand dispatch.
//
// The dispatch is one enumerator per subcommand and a switch with every case
// spelled out: no `default:` that could swallow a newly added enumerator.
#include <signal.h>
#include <string.h>

#include <cstdio>
#include <cstdlib>

#include "hlab.h"

namespace hlab {

const char* const kGitVersion = "1.3";

const std::vector<CmdDef>& command_table() {
  static const std::vector<CmdDef> table = {
      {"status", cmd_status, render_status},
      {"services", cmd_services, render_services},
      {"gpu", cmd_gpu, render_gpu},
      {"disks", cmd_disks, render_disks},
      {"docker", cmd_docker, render_docker},
      {"models", cmd_models, render_models},
      {"web", cmd_web, render_web},
      {"net", cmd_net, render_net},
      {"ports", cmd_ports, render_ports},
      {"server", cmd_server, render_server},
      {"errors", cmd_errors, render_errors},
      {"units", cmd_units, render_units},
      {"top", cmd_top, render_top},
      {"tools", cmd_tools, render_tools},
      {"media", cmd_media, render_media},
  };
  return table;
}

namespace {

// One enumerator per subcommand, plus the three non-collecting verbs.
enum class Subcommand {
  Status,
  Services,
  Gpu,
  Disks,
  Docker,
  Models,
  Web,
  Net,
  Ports,
  Server,
  Errors,
  Units,
  Top,
  Tools,
  Media,
  Selftest,
  Help,
  Version,
  Unknown,
};

Subcommand classify(const std::string& name) {
  static const std::pair<const char*, Subcommand> names[] = {
      {"status", Subcommand::Status},     {"services", Subcommand::Services},
      {"gpu", Subcommand::Gpu},           {"disks", Subcommand::Disks},
      {"docker", Subcommand::Docker},     {"models", Subcommand::Models},
      {"web", Subcommand::Web},           {"net", Subcommand::Net},
      {"ports", Subcommand::Ports},       {"server", Subcommand::Server},
      {"errors", Subcommand::Errors},     {"units", Subcommand::Units},
      {"top", Subcommand::Top},           {"tools", Subcommand::Tools},
      {"media", Subcommand::Media},
      {"selftest", Subcommand::Selftest}, {"-h", Subcommand::Help},
      {"--help", Subcommand::Help},       {"help", Subcommand::Help},
      {"-V", Subcommand::Version},        {"--version", Subcommand::Version},
      {"version", Subcommand::Version},
  };
  for (const auto& kv : names)
    if (name == kv.first) return kv.second;
  return Subcommand::Unknown;
}

const CmdDef* find_command(const std::string& name) {
  for (const auto& def : command_table())
    if (name == def.name) return &def;
  return nullptr;
}

void usage() {
  std::printf(
      "hlab - read-only homelab inspector.\n"
      "\n"
      "Every subcommand emits either `key: value` lines (human/default) or a single\n"
      "JSON object (--json). Read-only: this program never mutates system state.\n");
  std::printf("\nsubcommands: ");
  const auto& table = command_table();
  for (std::size_t i = 0; i < table.size(); ++i) {
    if (i) std::printf(", ");
    std::printf("%s", table[i].name);
  }
  std::printf(", selftest\n");
  std::printf(
      "\nlocal inspector environment (all optional):\n"
      "  HLAB_USER_UNITS=unit-a.service,unit-b.service\n"
      "  HLAB_SYSTEM_UNITS=docker.service,ssh.service\n"
      "  HLAB_MOUNTS=/,/boot,/mnt/data       (unset: / only; empty: none)\n"
      "  HLAB_MEDIA_MOUNT=/mnt/media\n"
      "  HLAB_MEDIA_LIBRARIES=Movies=/mnt/media/Movies;TV Shows=/mnt/media/TV Shows\n"
      "  HLAB_JELLYFIN_URL=http://127.0.0.1:8096\n"
      "  HLAB_WEB_SERVICES=name=http://127.0.0.1:8080/health|status-up\n"
      "  HLAB_MODEL_ENDPOINTS=name=http://127.0.0.1:8080/health\n"
      "  HLAB_TOOLS=name=unit.service:8080\n"
      "  HLAB_TOOL_STATE_DIR=/absolute/path\n");
}

void emit(const J& data, const Lines& lines, bool as_json) {
  if (as_json) {
    const std::string text = dump(data);
    std::fwrite(text.data(), 1, text.size(), stdout);
    std::fputc('\n', stdout);
    return;
  }
  std::string text = join(lines, "\n");
  std::fwrite(text.data(), 1, text.size(), stdout);
  std::fputc('\n', stdout);
}

int run_selftest(bool as_json) {
  double t0 = mono_s();
  J data = cmd_selftest();
  double wall = (mono_s() - t0) * 1000.0;
  Lines lines = render_selftest(data);
  lines.push_back(sfmt("wall_ms: %.0f", wall));
  emit(data, lines, as_json);
  return data.find("ok")->truthy() ? 0 : 1;
}

}  // namespace
}  // namespace hlab

int main(int argc, char** argv) {
  using namespace hlab;

  ::signal(SIGPIPE, SIG_IGN);

  bool as_json = false;
  std::vector<std::string> args;
  args.reserve(static_cast<std::size_t>(argc));
  for (int i = 1; i < argc; ++i) {
    std::string a = argv[i];
    if (a == "--json") as_json = true;
    else args.push_back(std::move(a));
  }

  if (args.empty()) {
    usage();
    return 2;
  }

  const std::string name = args[0];
  if (name == "bus") return bus_main(std::vector<std::string>(args.begin() + 1, args.end()));
  const bool want_wall = false;  // internal --time flag of the reference

  switch (classify(name)) {
    case Subcommand::Help:
      usage();
      return 0;
    case Subcommand::Version:
      std::printf("hlab %s\n", kGitVersion);
      return 0;
    case Subcommand::Selftest:
      try {
        return run_selftest(as_json);
      } catch (const Fail& e) {
        std::fprintf(stderr, "hlab selftest: %s\n", e.what());
        return 1;
      }
    case Subcommand::Unknown:
      std::fprintf(stderr, "hlab: unknown subcommand '%s'\n", name.c_str());
      return 2;
    case Subcommand::Status:
    case Subcommand::Services:
    case Subcommand::Gpu:
    case Subcommand::Disks:
    case Subcommand::Docker:
    case Subcommand::Models:
    case Subcommand::Web:
    case Subcommand::Net:
    case Subcommand::Ports:
    case Subcommand::Server:
    case Subcommand::Errors:
    case Subcommand::Units:
    case Subcommand::Top:
    case Subcommand::Tools:
    case Subcommand::Media: {
      const CmdDef* def = find_command(name);
      if (!def) {
        std::fprintf(stderr, "hlab: unknown subcommand '%s'\n", name.c_str());
        return 2;
      }
      double t0 = mono_s();
      J data;
      try {
        data = def->collect();
      } catch (const Fail& e) {
        std::fprintf(stderr, "hlab %s: %s\n", name.c_str(), e.what());
        return 1;
      }
      const double wall = (mono_s() - t0) * 1000.0;
      if (as_json && want_wall) data.add("wall_ms", J::flt(py_round(wall, 2)));
      if (as_json) {
        emit(data, {}, true);
      } else {
        emit(data, def->render(data), false);
      }
      return 0;
    }
  }
  std::fprintf(stderr, "hlab: unhandled subcommand\n");
  return 2;
}
