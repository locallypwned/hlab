// json.h - minimal ordered JSON value model, writer and parser.
//
// A single J value carries an ordered object (insertion order, like a Python
// dict), an array, and the scalar kinds Python's json module round-trips:
// null, bool, int, float, str.
#pragma once

#include <cstddef>
#include <optional>
#include <string>
#include <utility>
#include <vector>

namespace hlab {

struct J {
  enum Type { NUL, BOOL, INT, FLT, STR, ARR, OBJ };

  Type t = NUL;
  bool b = false;
  long long i = 0;
  double d = 0.0;
  std::string s;
  std::vector<J> a;
  std::vector<std::pair<std::string, J>> o;

  J() = default;

  static J nul() { return J(); }
  static J boolean(bool v) { J j; j.t = BOOL; j.b = v; return j; }
  static J integer(long long v) { J j; j.t = INT; j.i = v; return j; }
  static J flt(double v) { J j; j.t = FLT; j.d = v; return j; }
  static J str(std::string v) { J j; j.t = STR; j.s = std::move(v); return j; }
  static J arr() { J j; j.t = ARR; return j; }
  static J obj() { J j; j.t = OBJ; return j; }

  // object/array construction (keeps insertion order)
  J& add(const std::string& k, J v) {
    o.emplace_back(k, std::move(v));
    return *this;
  }
  J& push(J v) {
    a.push_back(std::move(v));
    return *this;
  }

  bool is_obj() const { return t == OBJ; }
  bool is_arr() const { return t == ARR; }
  bool is_str() const { return t == STR; }
  bool is_num() const { return t == INT || t == FLT; }
  bool is_null() const { return t == NUL; }
  bool truthy() const;  // Python truthiness for the kinds we use

  const J* find(const std::string& key) const;  // OBJ lookup, nullptr if absent
  double as_double() const;                     // INT/FLT -> double
  long long as_int() const;                     // INT/FLT -> long long (trunc)

  // Python `obj.get(key)` style helpers used by the command modules.
  std::optional<std::string> get_str(const std::string& key) const;
  std::optional<long long> get_int(const std::string& key) const;
  const J* get(const std::string& key) const { return find(key); }
};

// Serialise with Python json.dumps(indent=2) layout.
std::string dump(const J& j);

// Parse a complete JSON document. Returns false and fills *err on failure.
bool parse(const std::string& text, J& out, std::string* err = nullptr);

}  // namespace hlab
