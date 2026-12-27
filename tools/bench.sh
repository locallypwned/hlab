#!/usr/bin/env bash
# bench.sh — per-subcommand wall-clock distribution for each candidate binary.
# Shell only (no Python). Uses bash's $EPOCHREALTIME so the sampler does not
# fork per sample; the timer therefore includes the fork/exec it is measuring.
#
# usage: tools/bench.sh [runs] <binary> <binary> ...
set -u

runs=${RUNS:-10}
if [ "${1:-}" = "" ]; then
  echo "usage: $0 [--runs N] <binary> [<binary> ...]" >&2
  exit 2
fi
if [ "$1" = "--runs" ]; then runs=$2; shift 2; fi

SUBS="status services gpu disks docker models web net ports server units top tools media"

printf '%-10s' 'cmd'
for b in "$@"; do printf '%14s' "$(basename "$b")"; done
printf '\n'

for sub in $SUBS; do
  printf '%-10s' "$sub"
  for b in "$@"; do
    # warm-up discarded: first call pays page-cache and library load
    "./$b" "$sub" >/dev/null 2>&1
    : > /tmp/bench.$$
    for _ in $(seq "$runs"); do
      t0=$EPOCHREALTIME
      "./$b" "$sub" >/dev/null 2>&1
      t1=$EPOCHREALTIME
      awk -v a="$t0" -v b="$t1" 'BEGIN{printf "%.3f\n", (b-a)*1000}' >> /tmp/bench.$$
    done
    # A binary without this subcommand (the Python reference has no `media`)
    # still gets a cell: its cost is the usage-error path, which is the honest
    # number for "this build cannot do it".
    stats=$(sort -n /tmp/bench.$$ | awk -v n="$runs" '
      {v[NR]=$1; s+=$1}
      END{
        med = (n%2) ? v[(n+1)/2] : (v[n/2]+v[n/2+1])/2;
        printf "%7.2f med %7.2f min %7.2f max", med, v[1], v[n]
      }')
    printf '%s' " $stats"
    rm -f /tmp/bench.$$
  done
  printf '\n'
done

# These are dominated by external wall time (journalctl, child processes), so
# they are reported apart from the collector cost above.
for sub in errors selftest; do
  printf '%-10s' "$sub"
  for b in "$@"; do
    "./$b" "$sub" >/dev/null 2>&1
    : > /tmp/bench.$$
    for _ in $(seq "$runs"); do
      t0=$EPOCHREALTIME
      "./$b" "$sub" >/dev/null 2>&1
      t1=$EPOCHREALTIME
      awk -v a="$t0" -v b="$t1" 'BEGIN{printf "%.3f\n", (b-a)*1000}' >> /tmp/bench.$$
    done
    stats=$(sort -n /tmp/bench.$$ | awk -v n="$runs" '
      {v[NR]=$1}
      END{ med = (n%2) ? v[(n+1)/2] : (v[n/2]+v[n/2+1])/2;
           printf "%7.2f med %7.2f min %7.2f max", med, v[1], v[n] }')
    printf '%s' " $stats"
    rm -f /tmp/bench.$$
  done
  printf '\n'
done

echo
echo "n=$runs runs per cell, warm-up discarded, ms. Columns: $(basename "$1") ... "
