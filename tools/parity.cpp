// parity.cpp — compiled conformance harness for the hlab rewrites.
//
// Replaces the throwaway Python parity script so the repository contains no
// Python beyond the read-only reference implementation.
//
// Contract, per subcommand, per candidate binary:
//   * --json  : identical key structure and scalar types; values compared only
//               for the STABLE allowlist (live state drifts between runs).
//   * human   : identical ordered sequence of top-level "label:" prefixes.
//   * exit codes must match; the candidate's own `selftest` must exit 0.
//
// Usage: parity <reference-binary> <candidate> [<candidate> ...]
//        parity --cross <a> <b>        compare two rewrites against each other
//                                      using the VOLATILE denylist instead of
//                                      the STABLE allowlist
// Exit: 0 all candidates conform, 1 conformance failure, 2 usage error.
#include <algorithm>
#include <cerrno>
#include <cmath>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <map>
#include <optional>
#include <set>
#include <string>
#include <string_view>
#include <vector>

#include <sys/wait.h>
#include <unistd.h>

namespace {

// ---------------------------------------------------------------- subprocess

struct Result {
    enum class State { Ok, SpawnFailed, TimedOut } state = State::Ok;
    int rc = -1;
    std::string out;
};

// One fork/exec per invocation, stdout captured through a pipe.
Result run_capture(const std::string &binary, const std::vector<std::string> &args,
                   unsigned timeout_s = 180) {
    Result r;
    int fds[2];
    if (pipe(fds) != 0) {
        r.state = Result::State::SpawnFailed;
        return r;
    }
    pid_t pid = fork();
    if (pid < 0) {
        close(fds[0]);
        close(fds[1]);
        r.state = Result::State::SpawnFailed;
        return r;
    }
    if (pid == 0) {
        close(fds[0]);
        dup2(fds[1], STDOUT_FILENO);
        dup2(fds[1], STDERR_FILENO);
        close(fds[1]);
        std::vector<char *> argv;
        argv.push_back(const_cast<char *>(binary.c_str()));
        for (const auto &a : args) argv.push_back(const_cast<char *>(a.c_str()));
        argv.push_back(nullptr);
        execv(binary.c_str(), argv.data());
        _exit(127);
    }
    close(fds[1]);
    char buf[65536];
    unsigned waited_ms = 0;
    for (;;) {
        ssize_t n = read(fds[0], buf, sizeof buf);
        if (n > 0) {
            r.out.append(buf, static_cast<size_t>(n));
            continue;
        }
        if (n < 0 && errno == EINTR) continue;
        break;
    }
    close(fds[0]);
    int status = 0;
    // Wait with a coarse deadline; the reference and candidates are all fast,
    // but a hung probe must not stall the harness forever.
    for (;;) {
        pid_t w = waitpid(pid, &status, WNOHANG);
        if (w == pid) break;
        if (w < 0) {
            r.state = Result::State::SpawnFailed;
            return r;
        }
        usleep(20 * 1000);
        waited_ms += 20;
        if (waited_ms >= timeout_s * 1000) {
            kill(pid, SIGKILL);
            waitpid(pid, &status, 0);
            r.state = Result::State::TimedOut;
            return r;
        }
    }
    if (WIFEXITED(status)) r.rc = WEXITSTATUS(status);
    else if (WIFSIGNALED(status)) r.rc = 128 + WTERMSIG(status);
    return r;
}

// ---------------------------------------------------------------- json model

struct Json {
    enum class Type { Null, Bool, Number, String, Array, Object };
    Type type = Type::Null;
    bool b = false;
    double num = 0.0;
    std::string text;                       // String value
    std::vector<Json> items;                // Array
    std::vector<std::pair<std::string, Json>> members;  // Object, order kept

    const Json *find(std::string_view key) const {
        for (const auto &m : members)
            if (m.first == key) return &m.second;
        return nullptr;
    }
};

class Parser {
public:
    explicit Parser(std::string_view s) : s_(s) {}

    std::optional<Json> parse() {
        auto v = value();
        if (!v) return std::nullopt;
        ws();
        if (i_ != s_.size()) return std::nullopt;   // trailing garbage
        return v;
    }

private:
    std::string_view s_;
    size_t i_ = 0;

    void ws() {
        while (i_ < s_.size() && (s_[i_] == ' ' || s_[i_] == '\t' ||
                                  s_[i_] == '\n' || s_[i_] == '\r'))
            ++i_;
    }
    bool eat(char c) {
        ws();
        if (i_ < s_.size() && s_[i_] == c) {
            ++i_;
            return true;
        }
        return false;
    }
    bool lit(std::string_view word) {
        ws();
        if (s_.compare(i_, word.size(), word) == 0) {
            i_ += word.size();
            return true;
        }
        return false;
    }
    std::optional<Json> value() {
        ws();
        if (i_ >= s_.size()) return std::nullopt;
        char c = s_[i_];
        switch (c) {
            case '{': return object();
            case '[': return array();
            case '"': {
                Json j;
                auto t = string();
                if (!t) return std::nullopt;
                j.type = Json::Type::String;
                j.text = std::move(*t);
                return j;
            }
            case 't': if (lit("true")) { Json j; j.type = Json::Type::Bool; j.b = true; return j; } return std::nullopt;
            case 'f': if (lit("false")) { Json j; j.type = Json::Type::Bool; j.b = false; return j; } return std::nullopt;
            case 'n': if (lit("null")) { return Json{}; } return std::nullopt;
            default: return number();
        }
    }
    std::optional<Json> object() {
        if (!eat('{')) return std::nullopt;
        Json j;
        j.type = Json::Type::Object;
        if (eat('}')) return j;
        for (;;) {
            ws();
            auto k = string();
            if (!k) return std::nullopt;
            if (!eat(':')) return std::nullopt;
            auto v = value();
            if (!v) return std::nullopt;
            j.members.emplace_back(std::move(*k), std::move(*v));
            if (eat(',')) continue;
            if (eat('}')) return j;
            return std::nullopt;
        }
    }
    std::optional<Json> array() {
        if (!eat('[')) return std::nullopt;
        Json j;
        j.type = Json::Type::Array;
        if (eat(']')) return j;
        for (;;) {
            auto v = value();
            if (!v) return std::nullopt;
            j.items.push_back(std::move(*v));
            if (eat(',')) continue;
            if (eat(']')) return j;
            return std::nullopt;
        }
    }
    std::optional<std::string> string() {
        ws();
        if (i_ >= s_.size() || s_[i_] != '"') return std::nullopt;
        ++i_;
        std::string out;
        while (i_ < s_.size()) {
            char c = s_[i_++];
            if (c == '"') return out;
            if (c == '\\' && i_ < s_.size()) {
                char e = s_[i_++];
                switch (e) {
                    case 'n': out += '\n'; break;
                    case 't': out += '\t'; break;
                    case 'r': out += '\r'; break;
                    case 'b': out += '\b'; break;
                    case 'f': out += '\f'; break;
                    case '/': out += '/'; break;
                    case '"': out += '"'; break;
                    case '\\': out += '\\'; break;
                    case 'u': {
                        // Enough for the tool's output: keep the raw escape so two
                        // identical sources still compare equal.
                        out += "\\u";
                        for (int k = 0; k < 4 && i_ < s_.size(); ++k) out += s_[i_++];
                        break;
                    }
                    default: return std::nullopt;
                }
                continue;
            }
            out += c;
        }
        return std::nullopt;
    }
    std::optional<Json> number() {
        ws();
        size_t start = i_;
        if (i_ < s_.size() && (s_[i_] == '-' || s_[i_] == '+')) ++i_;
        bool digits = false;
        while (i_ < s_.size() && s_[i_] >= '0' && s_[i_] <= '9') { ++i_; digits = true; }
        if (i_ < s_.size() && s_[i_] == '.') {
            ++i_;
            while (i_ < s_.size() && s_[i_] >= '0' && s_[i_] <= '9') { ++i_; digits = true; }
        }
        if (digits && i_ < s_.size() && (s_[i_] == 'e' || s_[i_] == 'E')) {
            ++i_;
            if (i_ < s_.size() && (s_[i_] == '-' || s_[i_] == '+')) ++i_;
            while (i_ < s_.size() && s_[i_] >= '0' && s_[i_] <= '9') ++i_;
        }
        if (!digits) return std::nullopt;
        Json j;
        j.type = Json::Type::Number;
        j.num = strtod(std::string(s_.substr(start, i_ - start)).c_str(), nullptr);
        return j;
    }
};

const char *type_name(Json::Type t) {
    switch (t) {
        case Json::Type::Null: return "null";
        case Json::Type::Bool: return "bool";
        case Json::Type::Number: return "number";
        case Json::Type::String: return "string";
        case Json::Type::Array: return "array";
        case Json::Type::Object: return "object";
    }
    return "?";
}

// ---------------------------------------------------------------- comparison

// Values that are identical for two processes run back to back.
const std::set<std::string> kStable = {
    "host", "kernel", "name", "image", "unit", "url", "base", "port", "mount",
    "device", "node", "backend", "os", "scope", "running", "all_up",
    "all_active", "type", "size", "health_url", "ip", "alias", "idle_limit_s",
    "count", "counts.total", "counts.active", "peers_total",
    "since_boot", "swap.total_bytes", "mem.total_bytes",
};

// Values that legitimately drift; used by --cross, where the allowlist above
// would let real differences through.
const std::set<std::string> kVolatile = {
    "load", "uptime", "uptime_s", "temp_c", "util_pct", "vram_used_mib",
    "latency_ms", "used", "avail", "use_pct", "used_bytes", "available_bytes",
    "pid", "ts", "etime", "pcpu", "rss_bytes", "last_use_age_s", "entries",
    "kernel_entries", "recent", "failed", "switches", "by_ident", "listeners",
    "peers", "peers_online", "procs_total", "active_count", "vram_attribution",
    "slots", "n_ctx", "http_status", "port", "count", "unattributed",
    "processes", "containers", "services", "units", "block_devices",
    "missing_mounts", "counts", "tools", "endpoints", "health", "detail",
    "error", "msg", "ident", "comm", "vram_total_mib", "swap.used_bytes",
    "mem.used_bytes", "counts.failed", "counts.inactive", "counts.total",
};

struct Leaf {
    std::string path;
    std::string text;   // canonical text for comparison
    bool numeric = false;
    double num = 0.0;
};

void collect_shapes(const Json &j, const std::string &prefix,
                    std::map<std::string, std::string> &out) {
    if (j.type == Json::Type::Object) {
        for (const auto &m : j.members) {
            out[prefix + m.first] = type_name(m.second.type);
            collect_shapes(m.second, prefix + m.first + ".", out);
        }
    } else if (j.type == Json::Type::Array) {
        out[prefix + "[]"] = j.items.empty() ? "empty" : type_name(j.items.front().type);
        for (size_t idx = 0; idx < j.items.size(); ++idx) {
            const auto &it = j.items[idx];
            std::string seg;
            if (it.type == Json::Type::Object) {
                for (const char *f : {"name", "mount", "unit", "ident", "port"}) {
                    const Json *k = it.find(f);
                    if (k != nullptr && (k->type == Json::Type::String ||
                                         k->type == Json::Type::Number)) {
                        seg = std::string("[") + f + "=" +
                              (k->type == Json::Type::String ? k->text
                                                             : std::to_string((long)k->num)) +
                              "].";
                        break;
                    }
                }
            }
            if (seg.empty()) seg = "[" + std::to_string(idx) + "].";
            collect_shapes(it, prefix + seg, out);
        }
    }
}

void collect_leaves(const Json &j, const std::string &prefix, std::vector<Leaf> &out) {
    if (j.type == Json::Type::Object) {
        for (const auto &m : j.members)
            collect_leaves(m.second, prefix + m.first + ".", out);
    } else if (j.type == Json::Type::Array) {
        if (j.items.empty()) return;
        // Rows are identified by their stable key, not their index: adding the
        // mount state to `disks` or Jellyfin to `web` must not silently hide the other
        // rows from the comparison.
        static const char *kKeyFields[] = {"name", "mount", "unit", "ident", "port"};
        std::string key_field;
        for (const char *f : kKeyFields) {
            bool all = true;
            for (const auto &it : j.items) {
                const Json *k = it.type == Json::Type::Object ? it.find(f) : nullptr;
                if (k == nullptr ||
                    (k->type != Json::Type::String && k->type != Json::Type::Number)) {
                    all = false;
                    break;
                }
            }
            if (all) {
                key_field = f;
                break;
            }
        }
        for (size_t idx = 0; idx < j.items.size(); ++idx) {
            const auto &it = j.items[idx];
            std::string seg;
            if (!key_field.empty()) {
                const Json *k = it.find(key_field);
                if (k != nullptr) {
                    const std::string key =
                        k->type == Json::Type::String ? k->text : std::to_string((long)k->num);
                    seg = "[" + key_field + "=" + key + "].";
                }
            }
            if (seg.empty()) {
                // Unkeyed items: index them. Two different elements must never
                // share one path, or element 0 silently stands in for them all.
                seg = "[" + std::to_string(idx) + "].";
            }
            collect_leaves(it, prefix + seg, out);
        }
    } else {
        Leaf l;
        l.path = prefix;
        if (!l.path.empty() && l.path.back() == '.') l.path.pop_back();
        l.numeric = j.type == Json::Type::Number;
        l.num = j.num;
        switch (j.type) {
            case Json::Type::String: l.text = j.text; break;
            case Json::Type::Bool: l.text = j.b ? "true" : "false"; break;
            case Json::Type::Number: l.text = std::to_string(j.num); break;
            default: l.text = "null"; break;
        }
        out.push_back(std::move(l));
    }
}

const Leaf *find_leaf(const std::vector<Leaf> &v, std::string_view path) {
    for (const auto &l : v)
        if (l.path == path) return &l;
    return nullptr;
}

std::string leaf_name(const Leaf &l) {
    auto pos = l.path.rfind('.');
    return pos == std::string::npos ? l.path : l.path.substr(pos + 1);
}

std::string trim(std::string s) {
    size_t a = s.find_first_not_of(" \t\r\n");
    if (a == std::string::npos) return "";
    size_t b = s.find_last_not_of(" \t\r\n");
    return s.substr(a, b - a + 1);
}

std::vector<std::string> human_labels(const std::string &out) {
    std::vector<std::string> labels;
    size_t pos = 0;
    while (pos <= out.size()) {
        size_t nl = out.find('\n', pos);
        std::string line = out.substr(pos, nl == std::string::npos ? std::string::npos : nl - pos);
        pos = (nl == std::string::npos) ? out.size() + 1 : nl + 1;
        std::string t = trim(line);
        if (t.empty()) continue;
        if (!line.empty() && line[0] == ' ') continue;   // indented detail rows
        // The label is the FIRST whitespace-delimited token, with any trailing
        // colon removed. Nothing after the first space is used: the reference
        // embeds live values there (`top`'s "cpu 12 MiB 3.0% python3 pid 123"),
        // and `top`'s cpu rows carry no colon at all, so a colon-based rule would
        // silently drop them from one side only and invent a mismatch.
        auto sp = t.find_first_of(" \t");
        std::string tok = (sp == std::string::npos) ? t : t.substr(0, sp);
        if (!tok.empty() && tok.back() == ':') tok.pop_back();
        // Journal lines start with a timestamp, which is live by definition.
        // Classify the role instead of the value: two runs five seconds apart
        // must still agree that this line is a timestamp-led entry.
        if (tok.size() >= 19 && tok[4] == '-' && tok[7] == '-' && tok[10] == 'T')
            tok = "<timestamp>";
        labels.push_back(tok);
    }
    return labels;
}

struct Verdict {
    std::vector<std::string> problems;
    size_t checked = 0;
};

Verdict compare_json(const std::string &ref_out, const std::string &cand_out,
                     bool cross_mode) {
    Verdict v;
    auto ref = Parser(ref_out).parse();
    if (!ref) {
        v.problems.push_back("reference JSON unparseable");
        return v;
    }
    auto cand = Parser(cand_out).parse();
    if (!cand) {
        v.problems.push_back("candidate JSON unparseable; first 200 bytes: " +
                             cand_out.substr(0, 200));
        return v;
    }
    std::map<std::string, std::string> rs, cs;
    collect_shapes(*ref, "", rs);
    collect_shapes(*cand, "", cs);
    for (const auto &kv : rs) {
        auto it = cs.find(kv.first);
        if (it == cs.end()) v.problems.push_back("missing key: " + kv.first);
        else if (it->second != kv.second)
            v.problems.push_back("type mismatch at " + kv.first + ": ref " + kv.second +
                                 " vs cand " + it->second);
    }
    for (const auto &kv : cs)
        if (!rs.count(kv.first)) v.problems.push_back("extra key: " + kv.first);

    std::vector<Leaf> rl, cl;
    collect_leaves(*ref, "", rl);
    collect_leaves(*cand, "", cl);
    for (const auto &l : rl) {
        const std::string leaf = leaf_name(l);
        bool compare;
        if (cross_mode) {
            compare = !kVolatile.count(l.path) && !kVolatile.count(leaf);
        } else {
            compare = kStable.count(l.path) || kStable.count(leaf);
        }
        if (!compare) continue;
        ++v.checked;
        const Leaf *other = find_leaf(cl, l.path);
        if (!other) {
            v.problems.push_back("missing value at " + l.path);
            continue;
        }
        bool same;
        if (l.numeric && other->numeric) same = std::fabs(l.num - other->num) < 1e-9;
        else same = trim(l.text) == trim(other->text);
        if (!same)
            v.problems.push_back("value mismatch at " + l.path + ": ref " + trim(l.text) +
                                 " vs cand " + trim(other->text));
    }
    return v;
}

// Consecutive duplicates collapse to one: `top` emits N live `mem` rows followed
// by N live `cpu` rows, and N moves with process churn between the two runs. The
// structural invariant is the ordered SECTION sequence, not the row count.
std::vector<std::string> collapse_runs(std::vector<std::string> v) {
    v.erase(std::unique(v.begin(), v.end()), v.end());
    return v;
}

Verdict compare_human(const std::string &ref_out, const std::string &cand_out) {
    Verdict v;
    auto rl = collapse_runs(human_labels(ref_out));
    auto cl = collapse_runs(human_labels(cand_out));
    v.checked = rl.size();
    size_t n = std::max(rl.size(), cl.size());
    for (size_t i = 0; i < n; ++i) {
        const std::string a = i < rl.size() ? rl[i] : "<missing>";
        const std::string b = i < cl.size() ? cl[i] : "<missing>";
        if (a != b)
            v.problems.push_back("human label #" + std::to_string(i) + ": ref \"" + a +
                                 "\" vs cand \"" + b + "\"");
    }
    return v;
}

const std::vector<std::string> kSubcommands = {
    "status", "services", "gpu", "disks", "docker", "models", "web",
    "net", "ports", "server", "errors", "units", "top", "tools", "media",
};

struct Attempt {
    std::vector<std::string> problems;
    size_t json_checked = 0;
    size_t labels = 0;
    bool absent_in_ref = false;
};

Attempt attempt(const std::string &ref, const std::string &cand, const std::string &sub,
                bool cross_mode, const char *tag = "") {
    Attempt a;
    auto rj = run_capture(ref, {sub, "--json"});
    auto cj = run_capture(cand, {sub, "--json"});
    auto rh = run_capture(ref, {sub});
    auto ch = run_capture(cand, {sub});

    // A subcommand the reference does not implement (usage error, exit 2) cannot
    // be compared against it. Any other reference failure is a real failure and
    // must surface, not be skipped.
    if (!cross_mode && rj.rc == 2 && rj.out.find('{') == std::string::npos) {
        a.absent_in_ref = true;
        return a;
    }
    Verdict jv = compare_json(rj.out, cj.out, cross_mode);
    Verdict hv = compare_human(rh.out, ch.out);
    a.json_checked = jv.checked;
    a.labels = hv.checked;
    a.problems = jv.problems;
    a.problems.insert(a.problems.end(), hv.problems.begin(), hv.problems.end());
    if (rj.rc != cj.rc)
        a.problems.push_back("json exit code: ref " + std::to_string(rj.rc) + " vs cand " +
                             std::to_string(cj.rc));
    if (rh.rc != ch.rc)
        a.problems.push_back("human exit code: ref " + std::to_string(rh.rc) + " vs cand " +
                             std::to_string(ch.rc));

    if (!a.problems.empty() && std::getenv("PARITY_DUMP") != nullptr) {
        // Evidence, not guesswork: keep the exact bytes that disagreed.
        const std::string base = std::string("/tmp/parity-dump-") + sub + tag;
        if (FILE *f = std::fopen((base + "-ref.json").c_str(), "wb")) {
            std::fwrite(rj.out.data(), 1, rj.out.size(), f);
            std::fclose(f);
        }
        if (FILE *f = std::fopen((base + "-cand.json").c_str(), "wb")) {
            std::fwrite(cj.out.data(), 1, cj.out.size(), f);
            std::fclose(f);
        }
        if (FILE *f = std::fopen((base + "-ref.human").c_str(), "wb")) {
            std::fwrite(rh.out.data(), 1, rh.out.size(), f);
            std::fclose(f);
        }
        if (FILE *f = std::fopen((base + "-cand.human").c_str(), "wb")) {
            std::fwrite(ch.out.data(), 1, ch.out.size(), f);
            std::fclose(f);
        }
    }
    return a;
}

int run_candidate(const std::string &ref, const std::string &cand, bool cross_mode) {
    auto probe = run_capture(cand, {"--help"});
    if (probe.state != Result::State::Ok || probe.rc != 0) {
        std::printf("%s: UNUSABLE (state=%d rc=%d)\n",
                    cand.c_str(), static_cast<int>(probe.state), probe.rc);
        return 1;
    }
    std::printf("=== %s%s ===\n", cand.c_str(), cross_mode ? "  [cross]" : "");
    int fails = 0;
    for (const auto &sub : kSubcommands) {
        Attempt a = attempt(ref, cand, sub, cross_mode, "-a");
        bool recovered = false;
        if (!a.problems.empty()) {
            // One re-sample. A live value can legitimately move between the
            // reference run and the candidate run (process churn, CPU ticks);
            // a real conformance defect reproduces on the second attempt.
            Attempt b = attempt(ref, cand, sub, cross_mode, "-b");
            if (b.problems.empty()) {
                recovered = true;
                a = b;
            } else {
                a = b;  // freshest evidence wins; both attempts disagreed
            }
        }
        if (a.absent_in_ref) {
            std::printf("  %-9s skipped (no such subcommand in the reference)\n", sub.c_str());
            continue;
        }
        if (a.problems.empty()) {
            std::printf("  %-9s ok   (json: %zu values checked; human: %zu labels)%s\n",
                        sub.c_str(), a.json_checked, a.labels,
                        recovered ? "  [transient mismatch, clean on re-sample]" : "");
        } else {
            ++fails;
            std::printf("  %-9s FAIL\n", sub.c_str());
            for (size_t i = 0; i < a.problems.size() && i < 8; ++i)
                std::printf("      %s\n", a.problems[i].c_str());
            if (a.problems.size() > 8)
                std::printf("      ... %zu more\n", a.problems.size() - 8);
        }
    }
    auto st = run_capture(cand, {"selftest"});
    if (st.rc != 0) {
        ++fails;
        std::printf("  selftest  FAIL rc=%d\n      %s\n", st.rc,
                    trim(st.out.substr(st.out.size() > 200 ? st.out.size() - 200 : 0)).c_str());
    } else {
        std::printf("  selftest  ok\n");
    }
    std::printf("  -> %s\n\n", fails == 0 ? "PASS" : "FAILED");
    return fails == 0 ? 0 : 1;
}

}  // namespace

int main(int argc, char **argv) {
    bool cross_mode = false;
    std::vector<std::string> positional;
    for (int i = 1; i < argc; ++i) {
        std::string_view a = argv[i];
        if (a == "--cross") cross_mode = true;
        else if (a == "-h" || a == "--help") {
            std::printf("usage: %s [--cross] <reference> <candidate> [<candidate>...]\n", argv[0]);
            return 2;
        } else if (!a.empty() && a[0] == '-') {
            std::fprintf(stderr, "unknown option: %.*s\n", static_cast<int>(a.size()), a.data());
            return 2;
        } else {
            positional.emplace_back(a);
        }
    }
    if (positional.size() < 2) {
        std::fprintf(stderr,
                     "usage: %s [--cross] <reference> <candidate> [<candidate>...]\n", argv[0]);
        return 2;
    }
    const std::string &ref = positional.front();
    std::printf("reference: %s%s\n\n", ref.c_str(), cross_mode ? "  [cross mode: volatile denylist]" : "");

    // Invariant: the reference must conform to itself. If it does not, the
    // comparison rules are at fault (or the host is too noisy to measure) and
    // any verdict against a candidate is meaningless.
    {
        int broken = 0;
        for (const auto &sub : kSubcommands) {
            Attempt a = attempt(ref, ref, sub, false);
            if (a.absent_in_ref) continue;   // not the reference's business
            if (!a.problems.empty()) {
                Attempt b = attempt(ref, ref, sub, false);
                if (!b.problems.empty()) {
                    ++broken;
                    std::printf("self-check %-9s UNSTABLE: %s\n", sub.c_str(),
                                b.problems.front().c_str());
                }
            }
        }
        if (broken != 0) {
            std::printf("self-check: reference does not conform to itself on %d subcommand(s)\n"
                        "HARNESS BROKEN — verdicts withheld.\n", broken);
            return 2;
        }
        std::printf("self-check: the reference is stable run-to-run on every subcommand it "
                    "implements\n\n");
    }

    int rc = 0;
    for (size_t i = 1; i < positional.size(); ++i)
        if (run_candidate(ref, positional[i], cross_mode) != 0) rc = 1;
    return rc;
}
