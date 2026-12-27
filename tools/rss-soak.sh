#!/bin/sh
# RSS soak sampler for the hlab agent. Run ON the box that hosts the agent:
#   ssh <box> 'sh -s' < tools/rss-soak.sh
# Env: AGENT_USER (default rhlab), SAMPLES (default 40), INTERVAL_S (default 15).
# Prints k=v lines to stdout only; writes nothing to disk. 40 samples at 15 s is
# 10 minutes; a 24 h soak is SAMPLES=5760 INTERVAL_S=15.
AGENT_USER=${AGENT_USER:-rhlab}
SAMPLES=${SAMPLES:-40}
INTERVAL_S=${INTERVAL_S:-15}
P=$(pgrep -u "$AGENT_USER" -f 'rhlab bus agent' | head -1)
[ -n "$P" ] || { echo "no agent process for user $AGENT_USER" >&2; exit 1; }
echo "pid=$P user=$AGENT_USER samples=$SAMPLES interval_s=$INTERVAL_S"
i=0
while [ "$i" -lt "$SAMPLES" ]; do
  echo "$(date +%s) rss_kb=$(awk '/VmRSS/{print $2}' /proc/$P/status) hwm_kb=$(awk '/VmHWM/{print $2}' /proc/$P/status) threads=$(awk '/Threads/{print $2}' /proc/$P/status)"
  sleep "$INTERVAL_S"
  i=$((i + 1))
done
echo soak-done
