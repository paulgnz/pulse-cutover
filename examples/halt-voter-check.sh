#!/usr/bin/env bash
# halt_ceremony.voter_check_cmd example (docs/HALT-CEREMONY.md): exit 0 only when the voter unit is running AND started
# after its config file was last written, i.e. it has read the values the agent just wrote (the voter reads its config
# only at start). Usage: halt-voter-check.sh <voter config> [unit]   (default unit: xpr-cutover-voter)
set -euo pipefail
CONFIG="$1"
UNIT="${2:-xpr-cutover-voter}"
systemctl is-active --quiet "$UNIT" || { echo "$UNIT is not active"; exit 1; }
STARTED=$(systemctl show -p ExecMainStartTimestamp --value "$UNIT")
[ -n "$STARTED" ] || { echo "$UNIT has no start time"; exit 1; }
STARTED_AT=$(date -d "$STARTED" +%s)
WRITTEN_AT=$(stat -c %Y "$CONFIG")
[ "$STARTED_AT" -ge "$WRITTEN_AT" ] || { echo "$UNIT started before $CONFIG was written"; exit 1; }
# The voter keeps running only with a valid config: give it a moment, then check again.
sleep 2
systemctl is-active --quiet "$UNIT" || { echo "$UNIT stopped after start (see journalctl -u $UNIT)"; exit 1; }
echo "$UNIT running with the current config"
