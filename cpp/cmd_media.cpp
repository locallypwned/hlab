// cmd_media.cpp - configured media mount, library entry counts, and the
// optional Jellyfin credential-free public identity.
//
// Entry counting is exactly one readdir pass per directory. NFS fills d_type
// with DT_UNKNOWN, and only those entries cost a stat() - statting every entry
// would turn a directory listing into thousands of round trips.
#include <dirent.h>
#include <sys/stat.h>

#include "hlab.h"

namespace hlab {
namespace {

enum class MountState { Mounted, Missing, NotConfigured };
enum class LibraryState { Counted, Absent };
// Every row that feeds all_up.
enum class ComponentState { Up, Down };

struct LibraryReading {
  std::string name;
  std::string path;
  LibraryState state = LibraryState::Absent;
  long long entries = 0;
};

// d_type is only a hint. DT_UNKNOWN means the filesystem (NFS here) did not
// say, which is the one case where an entry costs a stat().
enum class EntryKind { Known, Unknown };

EntryKind entry_kind(unsigned char d_type) {
  switch (d_type) {
    case DT_UNKNOWN: return EntryKind::Unknown;
    case DT_REG:
    case DT_DIR:
    case DT_LNK:
    case DT_FIFO:
    case DT_SOCK:
    case DT_CHR:
    case DT_BLK: return EntryKind::Known;
  }
  return EntryKind::Known;  // any other DT_* is still an entry we counted
}

// Immediate non-hidden entries, files and directories alike, from one readdir
// pass. opendir() failing (missing path, no permission) is `entries: null`.
LibraryReading count_entries(const std::pair<std::string, std::string>& lib) {
  LibraryReading r;
  r.name = lib.first;
  r.path = lib.second;

  DIR* dir = opendir(lib.second.c_str());
  if (dir == nullptr) {
    r.state = LibraryState::Absent;
    return r;
  }
  long long n = 0;
  while (const struct dirent* e = readdir(dir)) {
    if (e->d_name[0] == '.') continue;  // "." , ".." and every hidden name
    switch (entry_kind(e->d_type)) {
      case EntryKind::Known:
        ++n;
        break;
      case EntryKind::Unknown: {
        struct stat st;
        const std::string full = lib.second + "/" + e->d_name;
        if (stat(full.c_str(), &st) == 0) ++n;  // an entry gone mid-listing is not counted
        break;
      }
    }
  }
  closedir(dir);
  r.state = LibraryState::Counted;
  r.entries = n;
  return r;
}

ComponentState component_of(MountState s) {
  switch (s) {
    case MountState::Mounted: return ComponentState::Up;
    case MountState::Missing:
    case MountState::NotConfigured: return ComponentState::Down;
  }
  return ComponentState::Down;
}

ComponentState component_of(const JellyfinProbe& p) {
  switch (p.state) {
    case JellyfinState::Named:
    case JellyfinState::Unnamed: return ComponentState::Up;
    case JellyfinState::HttpError:
    case JellyfinState::TransportError: return ComponentState::Down;
  }
  return ComponentState::Down;
}

// all_up is a fold over the component states, never re-derived from the JSON.
bool fold_all_up(const std::vector<ComponentState>& parts) {
  if (parts.empty()) return false;
  for (ComponentState s : parts) {
    switch (s) {
      case ComponentState::Up: break;
      case ComponentState::Down: return false;
    }
  }
  return true;
}

}  // namespace

J cmd_media() {
  std::optional<std::string> media_mount = config_media_mount();
  std::vector<std::pair<std::string, std::string>> libraries = config_media_libraries();
  std::optional<NamedUrl> jellyfin_endpoint = config_jellyfin_url();

  MountState mount = !media_mount ? MountState::NotConfigured
                                : (ismount(*media_mount) ? MountState::Mounted : MountState::Missing);
  std::optional<MountFacts> mount_row;
  if (mount == MountState::Mounted) {
    try {
      std::vector<MountFacts> rows = df_mounts({*media_mount});
      if (!rows.empty()) mount_row = rows.front();
    } catch (const Fail&) {
      mount = MountState::Missing;
    }
  }

  std::vector<LibraryReading> libs;
  libs.reserve(libraries.size());
  for (const auto& library : libraries) libs.push_back(count_entries(library));

  std::optional<JellyfinProbe> jf;
  if (jellyfin_endpoint) jf = probe_jellyfin(jellyfin_endpoint->url, 3.0);

  std::vector<ComponentState> parts;
  if (media_mount) parts.push_back(component_of(mount));
  if (jf) parts.push_back(component_of(*jf));

  J mount_j = J::obj();
  mount_j.add("configured", J::boolean(media_mount.has_value()));
  mount_j.add("mount", media_mount ? J::str(*media_mount) : J::nul());
  mount_j.add("size", mount_row ? J::str(mount_row->size) : J::nul());
  mount_j.add("used", mount_row ? J::str(mount_row->used) : J::nul());
  mount_j.add("avail", mount_row ? J::str(mount_row->avail) : J::nul());
  mount_j.add("use_pct", mount_row ? J::str(mount_row->use_pct) : J::nul());

  J libraries_json = J::arr();
  for (const auto& library : libs) {
    J row = J::obj();
    row.add("name", J::str(library.name));
    row.add("path", J::str(library.path));
    switch (library.state) {
      case LibraryState::Counted: row.add("entries", J::integer(library.entries)); break;
      case LibraryState::Absent: row.add("entries", J::nul()); break;
    }
    libraries_json.push(row);
  }

  J jellyfin = J::obj();
  jellyfin.add("configured", J::boolean(jellyfin_endpoint.has_value()));
  if (jf) {
    const bool jf_up = jellyfin_up(*jf);
    jellyfin.add("up", J::boolean(jf_up));
    jellyfin.add("name", jf->name ? J::str(*jf->name) : J::nul());
    jellyfin.add("version", jf->version ? J::str(*jf->version) : J::nul());
    jellyfin.add("error", jf_up ? J::nul() : J::str(jellyfin_detail(*jf)));
    jellyfin.add("url", J::str(jellyfin_endpoint->url));
  } else {
    jellyfin.add("up", J::boolean(false));
    jellyfin.add("name", J::nul());
    jellyfin.add("version", J::nul());
    jellyfin.add("error", J::str("not configured"));
    jellyfin.add("url", J::nul());
  }

  J d = J::obj();
  d.add("mount", mount_j);
  d.add("libraries", libraries_json);
  d.add("jellyfin", jellyfin);
  d.add("configured", J::boolean(media_mount.has_value() || jellyfin_endpoint.has_value() ||
                                   !libraries.empty()));
  d.add("all_up", J::boolean(fold_all_up(parts)));
  return d;
}

Lines render_media(const J& d) {
  Lines lines;

  const J* mount = d.find("mount");
  const J* used = mount->find("used");
  const J* size = mount->find("size");
  const J* avail = mount->find("avail");
  const J* pct = mount->find("use_pct");
  const bool mounted = used->t == J::STR && size->t == J::STR && avail->t == J::STR &&
                       pct->t == J::STR;
  const J* mount_configured = mount->find("configured");
  if (mount_configured && mount_configured->t == J::BOOL && !mount_configured->b) {
    lines.push_back("mount: not configured");
  } else if (mounted) {
    lines.push_back("mount: " + used->s + " used / " + size->s + ", " + avail->s + " avail, " +
                    pct->s);
  } else {
    lines.push_back("mount: missing");
  }

  for (const auto& l : d.find("libraries")->a) {
    const J* entries = l.find("entries");
    const std::string name = l.find("name")->s;
    lines.push_back(entries->t == J::INT ? name + ": " + std::to_string(entries->i) + " entries"
                                         : name + ": missing");
  }

  const J* jf = d.find("jellyfin");
  const J* jf_configured = jf->find("configured");
  if (jf_configured && jf_configured->t == J::BOOL && !jf_configured->b) {
    lines.push_back("jellyfin: not configured");
    lines.push_back(std::string("all_up: ") + (d.find("all_up")->b ? "yes" : "no"));
    return lines;
  }
  const bool jf_up = jf->find("up")->b;
  const J* jf_name = jf->find("name");
  const J* jf_version = jf->find("version");
  const J* jf_error = jf->find("error");
  std::string jline = std::string("jellyfin: ") + (jf_up ? "up" : "down");
  if (jf_up) {
    if (jf_name->t == J::STR && jf_version->t == J::STR)
      jline += " " + jf_name->s + " " + jf_version->s;
  } else if (jf_error->t == J::STR && !jf_error->s.empty()) {
    jline += " " + jf_error->s;
  }
  lines.push_back(jline);

  lines.push_back(std::string("all_up: ") + (d.find("all_up")->b ? "yes" : "no"));
  return lines;
}

}  // namespace hlab
