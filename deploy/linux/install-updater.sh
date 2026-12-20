#!/usr/bin/env bash
# Installs the Cross-Com server's root updater (deploy/linux/update.sh.in) with its systemd units,
# for a server installed as /opt/cross-com/crosscom-server run by cross-com.service (docs/hosting.md).
# It carries the release key from scripts/verify-release.sh into the updater, so run it from a
# checkout of the release you trust.
#
#   sudo deploy/linux/install-updater.sh --config /etc/cross-com.toml [--release 0.1.9]
#
# The updater asks the server's /api/info to learn that the new release came up: --config names the
# server's settings (for its http_port and listen_ip), or give the address with --health-url.
# --release says which release runs now (it's read from `crosscom-server --version` if omitted);
# the updater does nothing while it doesn't know. The other options are for tests: --root DIR puts
# everything under DIR, --key FILE and --download-base URL point it at a test release,
# --health-url, --health-wait, --systemctl, --no-systemd.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
root=""; key=""; base="https://github.com/JDevWebb/cross-com-enhanced/releases/download"
health=""; config=""; wait=90; systemctl_bin="$(command -v systemctl || echo /bin/systemctl)"; systemd=1; release=""
while [ $# -gt 0 ]; do
  case "$1" in
    --root) root="$2"; shift 2;; --key) key="$2"; shift 2;; --download-base) base="$2"; shift 2;;
    --health-url) health="$2"; shift 2;; --config) config="$2"; shift 2;; --health-wait) wait="$2"; shift 2;;
    --systemctl) systemctl_bin="$2"; shift 2;; --no-systemd) systemd=0; shift;; --release) release="$2"; shift 2;;
    *) echo "install-updater: unknown option $1" >&2; exit 2;;
  esac
done
if [ -z "$health" ]; then
  [ -n "$config" ] && [ -r "$config" ] || { echo "install-updater: say how to ask the server it came up: --config FILE (its settings) or --health-url ADDRESS" >&2; exit 2; }
  port="$(sed -n 's/^[[:space:]]*http_port[[:space:]]*=[[:space:]]*\([0-9][0-9]*\).*$/\1/p' "$config" | head -1)"
  host="$(sed -n 's/^[[:space:]]*listen_ip[[:space:]]*=[[:space:]]*"\([^"]*\)".*$/\1/p' "$config" | head -1)"
  case "$host" in ""|0.0.0.0) host=127.0.0.1;; esac
  health="http://$host:${port:-80}/api/info"
  echo "install-updater: the server is asked at $health"
fi
[ "$(id -u)" -eq 0 ] || [ -n "$root" ] || { echo "install-updater: run it as root" >&2; exit 1; }

if [ -n "$key" ]; then pem="$(cat "$key")"
else pem="$(awk '/-----BEGIN PUBLIC KEY-----/{p=1} p{print} /-----END PUBLIC KEY-----/{exit}' "$here/../../scripts/verify-release.sh")"; fi
case "$pem" in "-----BEGIN PUBLIC KEY-----"*"-----END PUBLIC KEY-----") ;; *) echo "install-updater: no release key found" >&2; exit 1;; esac

program="$root/opt/cross-com"; state="$root/var/lib/cross-com"; status="$root/var/lib/cross-com-update"; etc="$root/etc/cross-com"
[ -x "$program/crosscom-server" ] || { echo "install-updater: no server at $program/crosscom-server" >&2; exit 1; }
install -d -m 755 "$status" "$etc"
if [ -z "$release" ]; then release="$("$program/crosscom-server" --version 2>/dev/null | grep -Eo '[0-9]+\.[0-9]+\.[0-9]+' | head -1 || true)"; fi
[[ "$release" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || { echo "install-updater: which release runs now? (--release 0.1.9)" >&2; exit 1; }
[ -s "$program/release" ] || echo "$release" >"$program/release"
[ -s "$etc/min-release" ] || echo "$release" >"$etc/min-release"

text="$(cat "$here/update.sh.in")"
sub() { text="${text//@$1@/$2}"; }
sub PROGRAM_DIR "$program"; sub STATE_DIR "$state"; sub STATUS_DIR "$status"; sub ETC_DIR "$etc"
sub NEEDRESTART_DIR "$root/etc/needrestart/conf.d"
sub SERVICE "cross-com.service"; sub HEALTH_URL "$health"; sub DOWNLOAD_BASE "$base"; sub ASSET "crosscom-server-linux-x86_64"
sub SYSTEMCTL "$systemctl_bin"; sub HEALTH_WAIT "$wait"
text="${text//@RELEASE_KEY_PEM@/$pem}"
printf '%s\n' "$text" >"$program/update.sh.new"; chmod 755 "$program/update.sh.new"; mv -f "$program/update.sh.new" "$program/update.sh"

if [ "$systemd" -eq 1 ]; then
  install -m 644 "$here/cross-com-update.service" "$here/cross-com-update.path" "$root/etc/systemd/system/"
  systemctl daemon-reload
  systemctl enable --now cross-com-update.path
fi
echo "install-updater: installed; the server runs $release."
