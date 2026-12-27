// json.cpp - writer + recursive-descent parser for the J value model.
#include "json.h"

#include <charconv>
#include <cmath>
#include <cstdio>
#include <cstdlib>
#include <cstring>

namespace hlab {

bool J::truthy() const {
  switch (t) {
    case NUL: return false;
    case BOOL: return b;
    case INT: return i != 0;
    case FLT: return d != 0.0;
    case STR: return !s.empty();
    case ARR: return !a.empty();
    case OBJ: return !o.empty();
  }
  return false;
}

const J* J::find(const std::string& key) const {
  if (t != OBJ) return nullptr;
  for (const auto& kv : o)
    if (kv.first == key) return &kv.second;
  return nullptr;
}

double J::as_double() const {
  if (t == INT) return static_cast<double>(i);
  if (t == FLT) return d;
  return 0.0;
}

long long J::as_int() const {
  if (t == INT) return i;
  if (t == FLT) return static_cast<long long>(d);
  return 0;
}

std::optional<std::string> J::get_str(const std::string& key) const {
  const J* v = find(key);
  if (!v || v->t != STR) return std::nullopt;
  return v->s;
}

std::optional<long long> J::get_int(const std::string& key) const {
  const J* v = find(key);
  if (!v || !v->is_num()) return std::nullopt;
  return v->as_int();
}

// ------------------------------------------------------------------ writer

namespace {

void escape_into(const std::string& in, std::string& out) {
  out += '"';
  for (unsigned char c : in) {
    switch (c) {
      case '"': out += "\\\""; break;
      case '\\': out += "\\\\"; break;
      case '\n': out += "\\n"; break;
      case '\r': out += "\\r"; break;
      case '\t': out += "\\t"; break;
      case '\b': out += "\\b"; break;
      case '\f': out += "\\f"; break;
      default:
        if (c < 0x20) {
          char buf[8];
          std::snprintf(buf, sizeof buf, "\\u%04x", c);
          out += buf;
        } else {
          out += static_cast<char>(c);
        }
    }
  }
  out += '"';
}

// Python float repr: shortest round-trip, always with a decimal point or an
// exponent so the JSON reads back as a float, never an int.
std::string float_repr(double v) {
  if (std::isnan(v)) return "NaN";
  if (std::isinf(v)) return v < 0 ? "-Infinity" : "Infinity";
  char buf[64];
  auto res = std::to_chars(buf, buf + sizeof buf, v);
  std::string s(buf, res.ptr);
  if (s.find_first_of(".eE") == std::string::npos) s += ".0";
  return s;
}

void dump_into(const J& j, std::string& out, int indent) {
  switch (j.t) {
    case J::NUL: out += "null"; break;
    case J::BOOL: out += j.b ? "true" : "false"; break;
    case J::INT: out += std::to_string(j.i); break;
    case J::FLT: out += float_repr(j.d); break;
    case J::STR: escape_into(j.s, out); break;
    case J::ARR: {
      if (j.a.empty()) { out += "[]"; break; }
      out += "[\n";
      for (std::size_t k = 0; k < j.a.size(); ++k) {
        out.append(static_cast<std::size_t>(indent) + 2, ' ');
        dump_into(j.a[k], out, indent + 2);
        if (k + 1 < j.a.size()) out += ',';
        out += '\n';
      }
      out.append(static_cast<std::size_t>(indent), ' ');
      out += ']';
      break;
    }
    case J::OBJ: {
      if (j.o.empty()) { out += "{}"; break; }
      out += "{\n";
      for (std::size_t k = 0; k < j.o.size(); ++k) {
        out.append(static_cast<std::size_t>(indent) + 2, ' ');
        escape_into(j.o[k].first, out);
        out += ": ";
        dump_into(j.o[k].second, out, indent + 2);
        if (k + 1 < j.o.size()) out += ',';
        out += '\n';
      }
      out.append(static_cast<std::size_t>(indent), ' ');
      out += '}';
      break;
    }
  }
}

// ------------------------------------------------------------------ parser

struct Parser {
  const std::string& src;
  std::size_t pos = 0;
  std::string err;

  explicit Parser(const std::string& s) : src(s) {}

  bool fail(const char* what) {
    if (err.empty()) {
      err = std::string(what) + " at offset " + std::to_string(pos);
    }
    return false;
  }

  void skip_ws() {
    while (pos < src.size()) {
      char c = src[pos];
      if (c == ' ' || c == '\t' || c == '\n' || c == '\r') ++pos;
      else break;
    }
  }

  bool parse_value(J& out) {
    skip_ws();
    if (pos >= src.size()) return fail("unexpected end of input");
    char c = src[pos];
    switch (c) {
      case '{': return parse_object(out);
      case '[': return parse_array(out);
      case '"': {
        std::string s;
        if (!parse_string(s)) return false;
        out = J::str(std::move(s));
        return true;
      }
      case 't':
        if (src.compare(pos, 4, "true") == 0) { pos += 4; out = J::boolean(true); return true; }
        return fail("bad literal");
      case 'f':
        if (src.compare(pos, 5, "false") == 0) { pos += 5; out = J::boolean(false); return true; }
        return fail("bad literal");
      case 'n':
        if (src.compare(pos, 4, "null") == 0) { pos += 4; out = J::nul(); return true; }
        return fail("bad literal");
      default:
        if (c == '-' || c == '+' || (c >= '0' && c <= '9')) return parse_number(out);
        return fail("unexpected character");
    }
  }

  bool parse_number(J& out) {
    std::size_t start = pos;
    if (pos < src.size() && (src[pos] == '-' || src[pos] == '+')) ++pos;
    bool is_float = false;
    while (pos < src.size() && src[pos] >= '0' && src[pos] <= '9') ++pos;
    if (pos < src.size() && src[pos] == '.') {
      is_float = true;
      ++pos;
      while (pos < src.size() && src[pos] >= '0' && src[pos] <= '9') ++pos;
    }
    if (pos < src.size() && (src[pos] == 'e' || src[pos] == 'E')) {
      is_float = true;
      ++pos;
      if (pos < src.size() && (src[pos] == '-' || src[pos] == '+')) ++pos;
      while (pos < src.size() && src[pos] >= '0' && src[pos] <= '9') ++pos;
    }
    std::string tok = src.substr(start, pos - start);
    if (tok.empty()) return fail("bad number");
    if (!is_float) {
      errno = 0;
      char* endp = nullptr;
      long long v = std::strtoll(tok.c_str(), &endp, 10);
      if (errno == 0 && endp && *endp == '\0') {
        out = J::integer(v);
        return true;
      }
    }
    out = J::flt(std::strtod(tok.c_str(), nullptr));
    return true;
  }

  static void append_utf8(std::string& out, unsigned cp) {
    if (cp < 0x80) {
      out += static_cast<char>(cp);
    } else if (cp < 0x800) {
      out += static_cast<char>(0xC0 | (cp >> 6));
      out += static_cast<char>(0x80 | (cp & 0x3F));
    } else if (cp < 0x10000) {
      out += static_cast<char>(0xE0 | (cp >> 12));
      out += static_cast<char>(0x80 | ((cp >> 6) & 0x3F));
      out += static_cast<char>(0x80 | (cp & 0x3F));
    } else {
      out += static_cast<char>(0xF0 | (cp >> 18));
      out += static_cast<char>(0x80 | ((cp >> 12) & 0x3F));
      out += static_cast<char>(0x80 | ((cp >> 6) & 0x3F));
      out += static_cast<char>(0x80 | (cp & 0x3F));
    }
  }

  bool parse_hex4(unsigned& out) {
    if (pos + 4 > src.size()) return fail("short \\u escape");
    unsigned v = 0;
    for (int k = 0; k < 4; ++k) {
      char c = src[pos++];
      v <<= 4;
      if (c >= '0' && c <= '9') v |= static_cast<unsigned>(c - '0');
      else if (c >= 'a' && c <= 'f') v |= static_cast<unsigned>(c - 'a' + 10);
      else if (c >= 'A' && c <= 'F') v |= static_cast<unsigned>(c - 'A' + 10);
      else return fail("bad \\u escape");
    }
    out = v;
    return true;
  }

  bool parse_string(std::string& out) {
    if (pos >= src.size() || src[pos] != '"') return fail("expected string");
    ++pos;
    out.clear();
    while (true) {
      if (pos >= src.size()) return fail("unterminated string");
      unsigned char c = static_cast<unsigned char>(src[pos]);
      if (c == '"') { ++pos; return true; }
      if (c == '\\') {
        ++pos;
        if (pos >= src.size()) return fail("bad escape");
        char e = src[pos++];
        switch (e) {
          case '"': out += '"'; break;
          case '\\': out += '\\'; break;
          case '/': out += '/'; break;
          case 'b': out += '\b'; break;
          case 'f': out += '\f'; break;
          case 'n': out += '\n'; break;
          case 'r': out += '\r'; break;
          case 't': out += '\t'; break;
          case 'u': {
            unsigned cp = 0;
            if (!parse_hex4(cp)) return false;
            if (cp >= 0xD800 && cp <= 0xDBFF && pos + 1 < src.size() &&
                src[pos] == '\\' && src[pos + 1] == 'u') {
              pos += 2;
              unsigned lo = 0;
              if (!parse_hex4(lo)) return false;
              cp = 0x10000 + ((cp - 0xD800) << 10) + (lo - 0xDC00);
            }
            append_utf8(out, cp);
            break;
          }
          default: return fail("bad escape");
        }
        continue;
      }
      out += static_cast<char>(c);
      ++pos;
    }
  }

  bool parse_array(J& out) {
    ++pos;  // '['
    out = J::arr();
    skip_ws();
    if (pos < src.size() && src[pos] == ']') { ++pos; return true; }
    while (true) {
      J v;
      if (!parse_value(v)) return false;
      out.a.push_back(std::move(v));
      skip_ws();
      if (pos >= src.size()) return fail("unterminated array");
      if (src[pos] == ',') { ++pos; continue; }
      if (src[pos] == ']') { ++pos; return true; }
      return fail("expected , or ]");
    }
  }

  bool parse_object(J& out) {
    ++pos;  // '{'
    out = J::obj();
    skip_ws();
    if (pos < src.size() && src[pos] == '}') { ++pos; return true; }
    while (true) {
      skip_ws();
      std::string key;
      if (!parse_string(key)) return false;
      skip_ws();
      if (pos >= src.size() || src[pos] != ':') return fail("expected :");
      ++pos;
      J v;
      if (!parse_value(v)) return false;
      out.o.emplace_back(std::move(key), std::move(v));
      skip_ws();
      if (pos >= src.size()) return fail("unterminated object");
      if (src[pos] == ',') { ++pos; continue; }
      if (src[pos] == '}') { ++pos; return true; }
      return fail("expected , or }");
    }
  }
};

}  // namespace

std::string dump(const J& j) {
  std::string out;
  out.reserve(256);
  dump_into(j, out, 0);
  return out;
}

bool parse(const std::string& text, J& out, std::string* err) {
  Parser p(text);
  if (!p.parse_value(out)) {
    if (err) *err = p.err;
    return false;
  }
  p.skip_ws();
  if (p.pos != text.size()) {
    if (err) *err = "trailing data at offset " + std::to_string(p.pos);
    return false;
  }
  return true;
}

}  // namespace hlab
