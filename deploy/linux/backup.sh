#!/usr/bin/env bash
# Cross-Com: SQLite online backups of the coordinator and server databases, credentials, relay
# keys and config, into /var/backups/cross-com. An optional R2 mirror reuses the host's existing
# /etc/5th-echelon/backup.env credentials (only when that file is readable and rclone is
# installed). Snapshots contain secrets: keep the bucket private; this script sends unencrypted.
# See docs/hosting.md, "Backups".
#
# These environment overrides are for tests and alternate roots:
#   CROSSCOM_BACKUP_ROOT, CROSSCOM_COORD_DIR, CROSSCOM_DATA_DIR, CROSSCOM_CONFIG,
#   CROSSCOM_BACKUP_KEEP, CROSSCOM_BACKUP_ENV
set -euo pipefail
umask 077

BACKUP_ROOT="${CROSSCOM_BACKUP_ROOT:-/var/backups/cross-com}"
COORD_DIR="${CROSSCOM_COORD_DIR:-/var/lib/cross-com-coordinator}"
DATA_DIR="${CROSSCOM_DATA_DIR:-/var/lib/cross-com}"
CONFIG_FILE="${CROSSCOM_CONFIG:-/etc/cross-com.toml}"
KEEP="${CROSSCOM_BACKUP_KEEP:-48}"
BACKUP_ENV="${CROSSCOM_BACKUP_ENV:-/etc/5th-echelon/backup.env}"
HOST_TAG="$(hostname -s 2>/dev/null || echo unknown)"
STAMP="$(date -u +%Y%m%d-%H%M%SZ)"
TMP="$BACKUP_ROOT/.tmp-$STAMP-$$"
DIR="$BACKUP_ROOT/$STAMP"

log() { printf 'backup: %s\n' "$*" >&2; }
cleanup() { rm -rf "$TMP"; }
trap cleanup EXIT

mkdir -p "$BACKUP_ROOT"
chmod 700 "$BACKUP_ROOT"
if [ -e "$DIR" ]; then log "$DIR already exists; not overwriting"; exit 1; fi
install -d -m 700 "$TMP"

# .backup one SQLite DB with a busy timeout and retries, then verify the copy.
backup_db() {
  local src="$1" dst="$2" attempt=1 qdst
  if [ ! -s "$src" ]; then log "$src is missing or empty"; return 1; fi
  qdst="${dst//\'/\'\'}"
  while [ "$attempt" -le 3 ]; do
    rm -f "$dst"
    if sqlite3 -cmd '.timeout 10000' "$src" ".backup '$qdst'"; then
      if [ -s "$dst" ] && [ "$(sqlite3 -cmd '.timeout 5000' "$dst" 'PRAGMA quick_check;' 2>/dev/null)" = "ok" ]; then
        return 0
      fi
      log "verify failed for $dst (attempt $attempt)"
    else
      log "sqlite .backup failed for $src (attempt $attempt)"
    fi
    rm -f "$dst"
    attempt=$((attempt + 1))
    if [ "$attempt" -le 3 ]; then sleep 2; fi
  done
  return 1
}

backup_db "$COORD_DIR/coordinator.db" "$TMP/coordinator.db"
backup_db "$DATA_DIR/crosscom.db" "$TMP/crosscom.db"

for f in "$DATA_DIR/coordinator-credentials" "$DATA_DIR"/relay-*.key; do
  if [ -f "$f" ]; then cp -a "$f" "$TMP/"; fi
done
if [ -f "$CONFIG_FILE" ]; then cp -a "$CONFIG_FILE" "$TMP/cross-com.toml"; fi
chmod 600 "$TMP"/*
mv "$TMP" "$DIR"
log "wrote $DIR"

# Prune: remove incomplete timestamped snapshots and keep the newest KEEP complete ones.
declare -a complete=() sorted=()
for d in "$BACKUP_ROOT"/20*; do
  [ -d "$d" ] || continue
  if [ ! -s "$d/coordinator.db" ] || [ ! -s "$d/crosscom.db" ]; then
    log "removing incomplete snapshot ${d##*/}"
    rm -rf "$d"
    continue
  fi
  complete+=("${d##*/}")
done
if [ "${#complete[@]}" -gt 0 ]; then
  while IFS= read -r name; do
    [ -n "$name" ] && sorted+=("$name")
  done < <(printf '%s\n' "${complete[@]}" | sort)
  while [ "${#sorted[@]}" -gt "$KEEP" ]; do
    log "pruning oldest snapshot ${sorted[0]}"
    rm -rf "${BACKUP_ROOT:?}/${sorted[0]:?}"
    sorted=("${sorted[@]:1}")
  done
fi

# Offsite mirror: sync the snapshot tree to the existing R2 bucket under a Cross-Com-only
# prefix. Failure leaves the local snapshot intact and fails the unit.
if [ -r "$BACKUP_ENV" ] && [ -x /usr/local/bin/rclone ]; then
  # shellcheck disable=SC1090
  . "$BACKUP_ENV"
  for v in BACKUP_R2_ENDPOINT BACKUP_R2_BUCKET BACKUP_R2_ACCESS_KEY_ID BACKUP_R2_SECRET_ACCESS_KEY; do
    if [ -z "${!v:-}" ]; then log "offsite: $v missing in $BACKUP_ENV"; exit 1; fi
  done
  export RCLONE_CONFIG_R2_TYPE=s3 RCLONE_CONFIG_R2_PROVIDER=Cloudflare RCLONE_CONFIG_R2_ENDPOINT="$BACKUP_R2_ENDPOINT" \
    RCLONE_CONFIG_R2_ACCESS_KEY_ID="$BACKUP_R2_ACCESS_KEY_ID" RCLONE_CONFIG_R2_SECRET_ACCESS_KEY="$BACKUP_R2_SECRET_ACCESS_KEY" \
    RCLONE_CONFIG_R2_NO_CHECK_BUCKET=true RCLONE_CONFIG_R2_ACL=private
  remote="R2:${BACKUP_R2_BUCKET}/cross-com/${BACKUP_NAME:-$HOST_TAG}"
  RCLONE=(/usr/local/bin/rclone --config /dev/null --retries 3 --low-level-retries 5)
  if "${RCLONE[@]}" sync --exclude '.tmp-*' "$BACKUP_ROOT" "$remote"; then
    log "offsite mirror synced"
  else
    log "offsite mirror failed; local snapshot is intact"
    exit 1
  fi
else
  log "offsite mirror skipped (no readable $BACKUP_ENV or rclone)"
fi
