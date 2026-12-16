#!/usr/bin/env bash
# Installs a Cross-Com relay node (the server in role = "relay") on a Linux machine, beside whatever
# else runs there: its own user, program, settings and unit, and nothing of anyone else's. It never
# touches a web server or its settings (a relay node needs no HTTPS name), and opens no port in a
# firewall unless ufw is active (then one rule, recorded, which --uninstall takes out again).
# Run it as root from a checkout of the release being installed: the release key comes from
# scripts/verify-release.sh. Running it again with the same options changes nothing; with new ones
# it updates the settings (keeping the node's key).
#
#   sudo deploy/linux/install-relay.sh --id seoul --public-ip 203.0.113.10 \
#       --mm 198.51.100.1:21049 --release 0.2.0 \
#       [--coordinator https://coordinator.example --token-file FILE] \
#       [--ports 21032-21047] [--info 127.0.0.1:8091] [--no-firewall] [--force]
#   sudo deploy/linux/install-relay.sh --uninstall [--purge]
#
# --id          the node's name: on the link (the matchmaking server's [[relay_nodes.nodes]] id)
#               and in the network (the coordinator's server id). 1-32 letters, digits, hyphens.
# --public-ip   the machine's public IPv4 address: players reach the relay ports there.
# --mm          the matchmaking server's link address and port (its relay_nodes.link).
# --release     the release to install, checked against the release key.
# --coordinator the network's coordinator, and --token-file a file holding its join token (only
#               needed until the node has joined; the token is taken out of the settings then).
# --ports       the relay ports (UDP), 21032-21047 by default.
# --info        where the node tells the root updater its release (loopback), 127.0.0.1:8091.
# --force       go on below the memory or C library it wants, or over ports in use.
#
# For tests (scripts/relay-node-selftest.sh): --key FILE and --download-base URL point it at a
# test release, --no-systemd installs no unit and starts nothing, --ufw PATH is the ufw to run.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
die() { echo "install-relay: $*" >&2; exit 1; }
say() { echo "install-relay: $*"; }

id=""; public_ip=""; mm=""; release=""; coordinator=""; token_file=""; ports="21032-21047"; info="127.0.0.1:8091"
firewall=1; force=0; uninstall=0; purge=0; key=""; base="https://github.com/JDevWebb/cross-com-enhanced/releases/download"
systemd=1; ufw_bin="$(command -v ufw || true)"
while [ $# -gt 0 ]; do
  case "$1" in
    --id) id="$2"; shift 2;; --public-ip) public_ip="$2"; shift 2;; --mm) mm="$2"; shift 2;;
    --release) release="$2"; shift 2;; --coordinator) coordinator="$2"; shift 2;; --token-file) token_file="$2"; shift 2;;
    --ports) ports="$2"; shift 2;; --info) info="$2"; shift 2;; --no-firewall) firewall=0; shift;;
    --force) force=1; shift;; --uninstall) uninstall=1; shift;; --purge) purge=1; shift;;
    --key) key="$2"; shift 2;; --download-base) base="$2"; shift 2;; --no-systemd) systemd=0; shift;;
    --ufw) ufw_bin="$2"; shift 2;;
    *) die "unknown option $1 (see the top of this script)";;
  esac
done
[ "$(id -u)" -eq 0 ] || die "run it as root"

program_dir=/opt/cross-com; state=/var/lib/cross-com; etc=/etc/cross-com; config=/etc/cross-com.toml
unit=/etc/systemd/system/cross-com.service; rules="$etc/firewall-rules"; marker="Cross-Com relay node"
ASSET=crosscom-server-linux-x86_64

ufw_active() { [ -n "$ufw_bin" ] && [ -x "$ufw_bin" ] && "$ufw_bin" status 2>/dev/null | head -1 | grep -qi 'status: active'; }
is_ours_unit() { [ -f "$unit" ] && grep -q "$marker" "$unit"; }
is_relay_config() { [ -f "$config" ] && grep -Eq '^[[:space:]]*role[[:space:]]*=[[:space:]]*"relay"' "$config"; }

# --- Uninstalling: only what this script put there. ---
if [ "$uninstall" -eq 1 ]; then
  if [ "$systemd" -eq 1 ] && command -v systemctl >/dev/null; then
    is_ours_unit && systemctl disable --now cross-com.service 2>/dev/null || true
    systemctl disable --now cross-com-update.path 2>/dev/null || true
  fi
  if is_ours_unit; then rm -f "$unit"; fi
  rm -f /etc/systemd/system/cross-com-update.service /etc/systemd/system/cross-com-update.path
  [ "$systemd" -eq 1 ] && command -v systemctl >/dev/null && systemctl daemon-reload || true
  if [ -f "$rules" ]; then
    while read -r rule; do
      [ -n "$rule" ] || continue
      if [ -n "$ufw_bin" ] && [ -x "$ufw_bin" ]; then "$ufw_bin" delete allow "$rule" >/dev/null 2>&1 || true; fi
      say "took out the firewall rule $rule"
    done <"$rules"
    rm -f "$rules"
  fi
  rm -rf "$program_dir"
  if is_relay_config; then rm -f "$config"; fi
  if [ "$purge" -eq 1 ]; then
    rm -rf "$state" /var/lib/cross-com-update "$etc"
    getent passwd crosscom >/dev/null && userdel crosscom 2>/dev/null || true
    say "uninstalled, with its key, membership and user"
  else
    say "uninstalled; its key and membership are kept in $state (--purge takes them too)"
  fi
  exit 0
fi

# --- What's asked for. ---
[[ "$id" =~ ^[A-Za-z0-9-]{1,32}$ ]] || die "--id is 1-32 letters, digits and hyphens"
[[ "$public_ip" =~ ^([0-9]{1,3}\.){3}[0-9]{1,3}$ ]] || die "--public-ip is the machine's public IPv4 address"
[[ "$mm" =~ ^([0-9]{1,3}\.){3}[0-9]{1,3}:[0-9]{1,5}$ ]] || die "--mm is the matchmaking server's link address and port, such as 198.51.100.1:21049"
[[ "$release" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || die "--release is the release to install, such as 0.2.0"
[[ "$ports" =~ ^([0-9]{1,5})-([0-9]{1,5})$ ]] || die "--ports is a range such as 21032-21047"
first=${BASH_REMATCH[1]}; last=${BASH_REMATCH[2]}
[ "$first" -ge 1024 ] && [ "$last" -le 65535 ] && [ "$first" -le "$last" ] && [ $((last - first)) -lt 256 ] || die "--ports: 1024-65535, at most 256 ports"
[[ "$info" =~ ^127\.[0-9]+\.[0-9]+\.[0-9]+:([0-9]{1,5})$ ]] || die "--info is an address and port on this machine's loopback, such as 127.0.0.1:8091"
info_port=${BASH_REMATCH[1]}
if [ -n "$coordinator" ]; then
  [[ "$coordinator" =~ ^https://[^/@?#[:space:]]+(/[^?#[:space:]]*[^/?#[:space:]])?$ || "$coordinator" =~ ^http://(127\.0\.0\.1|localhost|\[::1\])(:[0-9]+)?$ ]] \
    || die "--coordinator is https://… (or http://127.0.0.1…), with no trailing slash"
fi
token=""
if [ -n "$token_file" ]; then
  [ -n "$coordinator" ] || die "--token-file needs --coordinator"
  token="$(tr -d '[:space:]' <"$token_file")"
  [[ "$token" =~ ^[0-9a-f]{64}$ ]] || die "$token_file doesn't hold a join token (64 hex digits)"
fi

# --- Will it fit here? ---
problem() { if [ "$force" -eq 1 ]; then say "warning: $* (going on: --force)"; else die "$* (--force to go on anyway)"; fi; }
glibc="$(ldd --version 2>/dev/null | head -1 | grep -Eo '[0-9]+\.[0-9]+$' || true)"
if [ -z "$glibc" ] || [ "$(printf '%s\n2.35\n' "$glibc" | sort -V | head -1)" != 2.35 ]; then
  problem "the release is built for the GNU C library 2.35 or newer; this machine has ${glibc:-none}"
fi
available_mb=$(( $(awk '/^MemAvailable:/ {print $2}' /proc/meminfo) / 1024 ))
[ "$available_mb" -ge 300 ] || problem "only ${available_mb} MB of memory is available; a relay node wants 300 MB free beside what runs here"
running_ours() { grep -qx crosscom-server /proc/[0-9]*/comm 2>/dev/null; }
if ! running_ours && command -v ss >/dev/null; then
  busy="$(ss -Hlun 2>/dev/null | awk '{print $4}' | sed -E 's/.*:([0-9]+)$/\1/' | awk -v a="$first" -v b="$last" '$1>=a && $1<=b' | sort -un | tr '\n' ' ')"
  [ -z "$busy" ] || problem "UDP port(s) $busy of $ports are in use by another program"
  if ss -Hltn 2>/dev/null | awk '{print $4}' | grep -Eq "^127\.0\.0\.1:$info_port$|^\*:$info_port$|^0\.0\.0\.0:$info_port$"; then
    problem "TCP $info is in use by another program (--info another port)"
  fi
fi
if [ -f "$config" ] && ! is_relay_config; then
  die "$config is the settings of a full Cross-Com server, not a relay node: this machine runs one already"
fi

# --- The release: its checksums signed by the release key, then the program. ---
if [ -n "$key" ]; then pem="$(cat "$key")"
else pem="$(awk '/-----BEGIN PUBLIC KEY-----/{p=1; sub(/^.*-----BEGIN/, "-----BEGIN")} p{sub(/-----END PUBLIC KEY-----.*$/, "-----END PUBLIC KEY-----"); print} /-----END PUBLIC KEY-----/{exit}' "$here/../../scripts/verify-release.sh")"; fi
case "$pem" in "-----BEGIN PUBLIC KEY-----"*"-----END PUBLIC KEY-----") ;; *) die "no release key found";; esac
work="$(mktemp -d)"; trap 'rm -rf "$work"' EXIT
get() { curl -fsSL --proto '=https,file' --max-time 300 --max-filesize "$3" -o "$work/$2" "$base/v$release/$1" 2>/dev/null; }
get SHA256SUMS SHA256SUMS 1048576 && get SHA256SUMS.sig SHA256SUMS.sig 4096 || die "couldn't download release $release's checksums"
printf '%s\n' "$pem" >"$work/release.pem"
{ printf 'cross-com/release/v1\n%s\n' "$release"; cat "$work/SHA256SUMS"; } >"$work/signed"
tr -d '[:space:]' <"$work/SHA256SUMS.sig" | openssl base64 -d -A >"$work/signature" 2>/dev/null || die "the release's signature isn't readable"
openssl pkeyutl -verify -pubin -inkey "$work/release.pem" -rawin -in "$work/signed" -sigfile "$work/signature" >/dev/null 2>&1 \
  || die "SHA256SUMS isn't signed by the release key for $release"
want="$(awk -v n="$ASSET" '$2==n {print $1}' "$work/SHA256SUMS" | head -1)"
[[ "$want" =~ ^[0-9a-f]{64}$ ]] || die "release $release lists no $ASSET"
if [ -f "$program_dir/crosscom-server" ] && [ "$(sha256sum "$program_dir/crosscom-server" | cut -d' ' -f1)" = "$want" ]; then
  say "release $release is installed already"
  program_changed=0
else
  get "$ASSET" program 134217728 || die "couldn't download $ASSET"
  [ "$(sha256sum "$work/program" | cut -d' ' -f1)" = "$want" ] || die "$ASSET doesn't match the signed SHA256SUMS: not installed"
  install -d -m 755 "$program_dir"
  install -m 755 "$work/program" "$program_dir/crosscom-server.new"
  mv -f "$program_dir/crosscom-server.new" "$program_dir/crosscom-server"
  say "installed release $release in $program_dir"
  program_changed=1
fi
echo "$release" >"$program_dir/release.new"; mv -f "$program_dir/release.new" "$program_dir/release"

# --- Its user, folder and link key (made once: the matchmaking server holds the same). ---
if ! getent passwd crosscom >/dev/null; then
  useradd --system --user-group --home-dir "$state" --no-create-home --shell /usr/sbin/nologin crosscom
  say "made the user crosscom"
fi
install -d -o crosscom -g crosscom -m 700 "$state"
install -d -m 755 "$etc"
link_key="$state/relay-link.key"
if [ ! -s "$link_key" ]; then
  (umask 077; head -c 32 /dev/urandom | od -An -tx1 | tr -d ' \n' >"$link_key")
  say "made the relay link's key, $link_key"
fi
chown crosscom:crosscom "$link_key"; chmod 600 "$link_key"
key_hex="$(tr -d '[:space:]' <"$link_key")"
[[ "$key_hex" =~ ^[0-9a-f]{64}$ ]] || die "$link_key isn't a key of 64 hex digits: move it away to make a new one (and give the matchmaking server the new one)"

# --- The settings. The join token goes in only until the node has joined. ---
credentials="$state/coordinator-credentials"
{
  echo "# A Cross-Com relay node, written by install-relay.sh (run it again to change these)."
  echo "role = \"relay\""
  echo "public_address = \"$public_ip\""
  echo "relay_ports = \"$ports\""
  echo "# Only its folder is used: a relay node keeps no database."
  echo "database = \"$state/crosscom.db\""
  echo "log_level = \"info\""
  echo "auto_update = true"
  echo "update_dir = \"$state\""
  if [ -n "$coordinator" ]; then
    echo "coordinator = \"$coordinator\""
    echo "server_id = \"$id\""
    if [ -n "$token" ] && [ ! -s "$credentials" ]; then echo "coordinator_token = \"$token\""; fi
  fi
  echo
  echo "[relay_role]"
  echo "mm_address = \"$mm\""
  echo "node_id = \"$id\""
  echo "key_file = \"relay-link.key\""
  echo "info_address = \"$info\""
} >"$work/config"
if [ -f "$config" ] && cmp -s "$work/config" "$config"; then
  config_changed=0
else
  [ -f "$config" ] && cp -p "$config" "$config.before-$(date +%Y%m%d%H%M%S)"
  install -m 640 -o root -g crosscom "$work/config" "$config.new"; mv -f "$config.new" "$config"
  say "wrote $config"
  config_changed=1
fi
chown root:crosscom "$config"; chmod 640 "$config"
if [ -n "$coordinator" ] && [ ! -s "$credentials" ] && [ -z "$token" ]; then
  say "warning: no --token-file, and the node hasn't joined $coordinator: it can't report in until it has a token"
fi

# --- A needrestart run mustn't restart the server: a restart drops every match and bypasses the
# coordinator rollout's wait-until-empty guarantee. ---
needrestart_conf=/etc/needrestart/conf.d/50-cross-com.conf
if [ -d /etc/needrestart/conf.d ]; then
  if [ ! -f "$needrestart_conf" ]; then
    cat >"$needrestart_conf" <<'EOF'
# Cross-Com: don't let an unattended OS library upgrade restart the server; a restart drops
# matches and bypasses the coordinator's rollout. Take the update at the next planned restart.
$nrconf{override_rc}{qr(^cross-com)} = 0;
EOF
    chmod 644 "$needrestart_conf"
    say "wrote $needrestart_conf: needrestart won't restart cross-com"
  elif ! grep -q 'override_rc.*cross-com' "$needrestart_conf"; then
    say "warning: $needrestart_conf exists but doesn't keep needrestart off Cross-Com; not changed"
  fi
fi

# --- The unit, and the root updater (which waits for /api/info at --info after an update). ---
if [ "$systemd" -eq 1 ]; then
  command -v systemctl >/dev/null || die "no systemd here: --no-systemd, and start $program_dir/crosscom-server --config $config as crosscom yourself"
  if [ -f "$unit" ] && ! is_ours_unit; then die "$unit is another Cross-Com server's unit: this machine runs one already"; fi
  if ! cmp -s "$here/cross-com-relay.service" "$unit"; then
    install -d -m 755 "$(dirname "$unit")"
    install -m 644 "$here/cross-com-relay.service" "$unit"
    systemctl daemon-reload
    config_changed=1
  fi
  systemctl enable cross-com.service >/dev/null 2>&1
fi
updater=("$here/install-updater.sh" --health-url "http://$info/api/info" --release "$release")
[ -z "$key" ] || updater+=(--key "$key")
updater+=(--download-base "$base")
[ "$systemd" -eq 1 ] || updater+=(--no-systemd)
"${updater[@]}" >/dev/null || die "the root updater couldn't be installed"
say "root updater installed: it checks a release against the release key, and waits for http://$info/api/info"

# --- The firewall: ufw only when it's active, and only our one rule. ---
rule="$first:$last/udp"
if [ "$firewall" -eq 0 ]; then
  say "firewall left alone (--no-firewall): players must reach UDP $ports"
elif ufw_active; then
  if ! grep -qx "$rule" "$rules" 2>/dev/null; then
    "$ufw_bin" allow "$rule" comment 'cross-com relay' >/dev/null
    echo "$rule" >>"$rules"
    say "ufw: allowed UDP $ports (recorded in $rules; --uninstall takes it out)"
  else
    say "ufw: UDP $ports is allowed already"
  fi
else
  say "ufw isn't active here, so no firewall was changed. Players must reach UDP $ports: open it in the"
  say "provider's firewall, or in this machine's own firewall in a table of its own, for example:"
  echo "    nft add table inet crosscom"
  echo "    nft add chain inet crosscom input '{ type filter hook input priority 0; policy accept; }'"
  echo "    nft add rule inet crosscom input udp dport $first-$last accept"
  say "(a table of its own never changes anyone else's rules; only needed if the machine's firewall drops by default)"
fi

# --- Started, or restarted when something changed. ---
if [ "$systemd" -eq 1 ]; then
  if [ "$program_changed" -eq 1 ] || [ "$config_changed" -eq 1 ] || ! systemctl is-active --quiet cross-com.service; then
    systemctl restart cross-com.service
    say "started cross-com.service"
  fi
  if [ -n "$token" ] && [ ! -s "$credentials" ]; then
    say "waiting for the node to join $coordinator…"
    for _ in $(seq 1 60); do [ -s "$credentials" ] && break; sleep 1; done
  fi
fi
# Joined: the token has done its work, and comes out of the settings (it changes nothing running).
if [ -s "$credentials" ] && grep -q '^coordinator_token' "$config"; then
  sed -i '/^coordinator_token[[:space:]]*=/d' "$config"
  say "joined the network: the join token is out of $config"
elif [ -n "$token" ] && [ ! -s "$credentials" ]; then
  say "the node hasn't joined yet (see journalctl -u cross-com); run this again once it has, to take the token out"
fi

cat <<EOF

The matchmaking server's operator adds this node to its settings (/etc/cross-com.toml there) and
restarts it. The key is secret: pass it on over SSH only.

[[relay_nodes.nodes]]
id = "$id"
address = "$public_ip"
ports = "$ports"
key = "$key_hex"
# countries = ["KR"]    # whose players it's the home of (docs/hosting.md, "Relay nodes")

The matchmaking server's link port must take UDP from $public_ip.
EOF
if [ -n "$coordinator" ]; then
  cat <<EOF

On the coordinator's machine, its admin says what the node is:

  crosscom-coordinator --db DB set-role $id relay
  crosscom-coordinator --db DB pin-ip $id $public_ip
  crosscom-coordinator --db DB set-ports $id $ports
  crosscom-coordinator --db DB set-region $id REGION
  crosscom-coordinator --db DB enable $id      (once a test match went through it)
EOF
fi
