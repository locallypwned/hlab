#!/usr/bin/env bash
# parity-bus.sh — prove the bus client behaves the same on every box.
#
# Run ON the box under test (it uses that box's own reader config), or pass a
# jump: this script never SSHes anywhere itself.
#
#   EXPECT=box1,box2,box3,box4 ./parity-bus.sh
#   CHLAB=/path/to/chlab        # optional: also compare the C++ client
#
# Checks, each printed as PASS/FAIL:
#   1. status: every EXPECT box present and online, age bounded
#   2. status parity: chlab and rhlab agree on the box set and state
#   3. watch: one retained/published message arrives inside --duration
#   4. cmd refusal: an off-list action refuses with a named error, exit 1
#   5. cmd refusal parity: chlab and rhlab produce the same error name
# Exit 0 only if every check passes. Nothing is written anywhere.
set -uo pipefail

EXPECT=${EXPECT:-}
MAX_AGE=${MAX_AGE:-120}
DUR=${DUR:-4}
CHLAB=${CHLAB:-}
RHLAB=${RHLAB:-rhlab}
BOX=${BOX:-$(hostname | tr 'A-Z' 'a-z' | tr -c 'a-z0-9\n' '-')}
# BOX is the agent's topic name. It defaults to this host's hostname; set BOX=
# when the agent publishes under a different short name (the reader config's
# own `box` key is not the agent's name).
BOX=${BOX%-}
fails=0

pass() { printf 'PASS  %s\n' "$*"; }
fail() { printf 'FAIL  %s\n' "$*"; fails=$((fails + 1)); }

norm() { sed -E 's/age=[0-9]+s/age=Ns/; s/age=unknown/age=Ns/' | LC_ALL=C sort; }

command -v "$RHLAB" >/dev/null || { echo "FAIL  rhlab not on PATH"; exit 1; }

# 1. status
st=$("$RHLAB" bus status 2>&1) || { echo "FAIL  rhlab bus status: $st"; exit 1; }
printf '%s\n' "$st" | sed 's/^/      /'
if [ -n "$EXPECT" ]; then
  for b in ${EXPECT//,/ }; do
    line=$(printf '%s\n' "$st" | awk -v b="$b" '$1==b')
    if [ -z "$line" ]; then fail "status: $b absent"; continue; fi
    state=$(printf '%s' "$line" | awk '{print $2}')
    age=$(printf '%s' "$line" | sed -nE 's/.*age=([0-9]+)s.*/\1/p')
    if [ "$state" != online ]; then fail "status: $b state=$state"; continue; fi
    if [ -n "$age" ] && [ "$age" -gt "$MAX_AGE" ]; then fail "status: $b age=${age}s > ${MAX_AGE}s"; continue; fi
    pass "status: $b online age=${age:-?}s"
  done
fi

# 2. status parity with the C++ client
if [ -n "$CHLAB" ] && [ -x "$CHLAB" ]; then
  cst=$("$CHLAB" bus status 2>&1)
  a=$(printf '%s\n' "$st" | norm)
  b=$(printf '%s\n' "$cst" | norm)
  if [ "$a" = "$b" ]; then
    pass "status parity: chlab == rhlab"
  else
    fail "status parity: clients disagree"
    diff <(printf '%s\n' "$a") <(printf '%s\n' "$b") | sed 's/^/      /'
  fi
fi

# 3. watch delivers inside the window
w=$("$RHLAB" bus watch --duration "$DUR" 'hlab/+/telemetry/cpu' 2>&1)
n=$(printf '%s\n' "$w" | grep -c 'telemetry/cpu' || true)
if [ "$n" -ge 1 ]; then pass "watch: $n cpu message(s) in ${DUR}s"; else fail "watch: nothing arrived in ${DUR}s"; fi

# 4. off-list refusal on this box (never a real action)
ref=$("$RHLAB" bus cmd "$BOX" reboot --reason parity 2>&1); rc=$?
if [ "$rc" -eq 1 ] && printf '%s' "$ref" | grep -q '"error":"not-allowed"'; then
  pass "cmd: off-list 'reboot' refused (not-allowed, exit 1)"
else
  fail "cmd: off-list refusal wrong (rc=$rc): $ref"
fi
# and a listed-on-the-protocol-but-absent action must refuse too (no write path)
ref2=$("$RHLAB" bus cmd "$BOX" fan-duty --pct 40 2>&1); rc2=$?
if [ "$rc2" -eq 1 ] && printf '%s' "$ref2" | grep -q '"error":"not-allowed"'; then
  pass "cmd: unimplemented 'fan-duty' refused (not-allowed, exit 1)"
else
  fail "cmd: fan-duty not refused (rc=$rc2): $ref2"
fi

# 5. refusal parity
if [ -n "$CHLAB" ] && [ -x "$CHLAB" ]; then
  cref=$("$CHLAB" bus cmd "$BOX" reboot --reason parity 2>&1); crc=$?
  ae=$(printf '%s' "$ref" | sed -nE 's/.*"error":"([^"]+)".*/\1/p')
  be=$(printf '%s' "$cref" | sed -nE 's/.*"error":"([^"]+)".*/\1/p')
  if [ "$crc" -eq "$rc" ] && [ "$ae" = "$be" ] && [ -n "$ae" ]; then
    pass "refusal parity: chlab == rhlab ($ae, exit $crc)"
  else
    fail "refusal parity: chlab($crc,$be) != rhlab($rc,$ae)"
  fi
fi

echo
if [ "$fails" -eq 0 ]; then
  echo "PARITY PASS on $BOX ($(date -u +%FT%TZ))"
  exit 0
fi
echo "PARITY FAIL on $BOX: $fails check(s)"
exit 1