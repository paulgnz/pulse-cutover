#!/usr/bin/env bash
# halt_ceremony.voter_check_cmd example (docs/HALT-CEREMONY.md):
#   halt-voter-check.sh --config <voter config> [--genesis <migration genesis>] [--phase checkpoint|platform] [--unit U]
# Exit 0 only when:
#   - the voter unit (default xpr-cutover-voter) is active and started after its config was last written (the voter
#     reads its config only at start), and is still running two seconds later;
#   - with --genesis: the unit's user can read the migration genesis the agent wrote (ProtectHome hides /root and /home),
#     and it carries migration_schedule_sha256 (the upstream voter refuses to sign a genesis without the schedule pin);
#   - with --phase platform: its log since that start shows none of the lines after which the voter never signs: the
#     known upstream defect "producer pause unverified: true", and the refusals of the pinned genesis ("does not hash to
#     the migration genesis's migration_schedule_sha256", "carries no migration_schedule_sha256", "did not derive").
#     The agent separately waits for the voter's out_file and checks its body and signature.
# Written against the upstream halt ceremony (PR #129) at b0663ba.
# Timezone-independent: the unit's start time is read in UTC.
set -euo pipefail
CONFIG="" GENESIS="" PHASE="" UNIT="xpr-cutover-voter"
while [ $# -gt 0 ]; do
  case "$1" in
    --config) CONFIG="$2"; shift 2;;
    --genesis) GENESIS="$2"; shift 2;;
    --phase) PHASE="$2"; shift 2;;
    --unit) UNIT="$2"; shift 2;;
    *) echo "unknown argument $1" >&2; exit 2;;
  esac
done
[ -n "$CONFIG" ] || { echo "--config is required" >&2; exit 2; }
systemctl is-active --quiet "$UNIT" || { echo "$UNIT is not active"; exit 1; }
STARTED=$(TZ=UTC systemctl show -p ExecMainStartTimestamp --value "$UNIT")
[ -n "$STARTED" ] || { echo "$UNIT has no start time"; exit 1; }
STARTED_AT=$(TZ=UTC date -d "$STARTED" +%s)
WRITTEN_AT=$(stat -c %Y "$CONFIG")
[ "$STARTED_AT" -ge "$WRITTEN_AT" ] || { echo "$UNIT started before $CONFIG was written"; exit 1; }
if [ -n "$GENESIS" ]; then
  VOTER_USER=$(systemctl show -p User --value "$UNIT")
  runuser -u "${VOTER_USER:-root}" -- test -r "$GENESIS" \
    || { echo "$UNIT's user ${VOTER_USER:-root} cannot read $GENESIS (not under /root or /home; check the directory modes)"; exit 1; }
  grep -Eq '"migration_schedule_sha256"[[:space:]]*:[[:space:]]*"[0-9a-fA-F]{64}"' "$GENESIS" \
    || { echo "$GENESIS carries no migration_schedule_sha256: the voter refuses to sign it"; exit 1; }
fi
sleep 2
systemctl is-active --quiet "$UNIT" || { echo "$UNIT stopped after start (see journalctl -u $UNIT)"; exit 1; }
if [ "$PHASE" = "platform" ]; then
  LOG=$(journalctl -u "$UNIT" --since "@$STARTED_AT" --no-pager -o cat 2>/dev/null || true)
  if printf '%s\n' "$LOG" | grep -q 'producer pause unverified: true'; then
    echo "$UNIT runs but cannot sign: its log shows 'producer pause unverified: true' (known upstream voter defect)"
    exit 1
  fi
  if printf '%s\n' "$LOG" | grep -Eq "does not hash to the migration genesis's migration_schedule_sha256|carries no migration_schedule_sha256|did not derive"; then
    echo "$UNIT refuses to sign the migration genesis (schedule pin or checkpoint): see journalctl -u $UNIT"
    exit 1
  fi
fi
echo "$UNIT running with the current config"
