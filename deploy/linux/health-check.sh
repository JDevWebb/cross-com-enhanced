#!/usr/bin/env bash
# Cross-Com health check: flags failed Cross-Com units, a missing or stale (> 3 h) backup
# snapshot, incomplete snapshots, or inactive services via the journal and a failed unit
# (systemctl --failed). Run hourly by cross-com-health.timer.
set -uo pipefail
ROOT="${CROSSCOM_BACKUP_ROOT:-/var/backups/cross-com}"
fail=0
note() {
  logger -t cross-com-health -p daemon.err -- "$*" 2>/dev/null || true
  printf 'cross-com-health: %s\n' "$*" >&2
  fail=1
}

# Failed Cross-Com units (not this check itself; a failure here stays failed until the next good run).
failed=$(systemctl --failed --no-legend --plain 2>/dev/null | awk '{print $1}' | grep -E '^(cross-com|cross-com-coordinator|cross-com-backup)\.service$' || true)
if [ -n "$failed" ]; then note "failed service(s): $(printf '%s' "$failed" | tr '\n' ' ')"; fi

for unit in cross-com cross-com-coordinator; do
  if ! systemctl is-active --quiet "$unit"; then note "$unit is not active"; fi
done

latest=$(find "$ROOT" -mindepth 1 -maxdepth 1 -type d -name '20*' -printf '%f\n' 2>/dev/null | sort | tail -1 || true)
cutoff=$(date -u -d '3 hours ago' +%Y%m%d-%H%M%SZ)
if [ -z "$latest" ]; then
  note "no backup snapshot found in $ROOT"
elif [[ "$latest" < "$cutoff" ]]; then
  note "newest backup snapshot is older than 3 hours (latest $latest, cutoff $cutoff)"
fi

for d in "$ROOT"/20*; do
  [ -d "$d" ] || continue
  if [ ! -s "$d/coordinator.db" ] || [ ! -s "$d/crosscom.db" ]; then
    note "incomplete snapshot ${d##*/}"
  fi
done

if [ "$fail" -eq 0 ]; then
  printf 'cross-com-health: ok (latest snapshot %s)\n' "$latest"
  exit 0
fi
printf 'cross-com-health: FAILED\n'
exit 1
