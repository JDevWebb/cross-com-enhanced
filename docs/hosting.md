# Hosting a Cross-Com server

The server is one program with three ports. Run it on a machine your players can reach: a Linux
PC at home with the ports forwarded, a cheap VPS, a Windows PC, or a machine on the LAN or VPN
you play over.

**The quickest way is the launcher's Host screen** (0.1.3 and later): it runs the server built
into it on your PC while the launcher is open, asks your router to forward its ports, checks it
from outside and gives your friends a join code. The
[wiki](https://github.com/JDevWebb/cross-com-enhanced/wiki/Hosting-from-the-Launcher) has it
step by step. This page is for running the server on its own.

| Port | Protocol | What for |
|---|---|---|
| 80 | TCP | The online config the game asks for first (on port 80, or the port a [join code](#https-of-its-own-join-codes) names); the API; and the server's own HTTPS, when it has it there |
| 443 | TCP | [HTTPS with Caddy](#https-with-caddy) for a server by domain: the launcher's and the client's API calls (sign-in, sign-up, logs, router reports, the overlay's reads) |
| 21030 | UDP | Sign-in |
| 21031 | UDP | Everything else: profiles, matchmaking, friends |
| 21032-21047 | UDP | [The relay](#the-relay): matches between players whose games can't reach each other |

Matches themselves are hosted by a player's game, peer to peer; the server only introduces the
players, and has their games punch through their routers. The client asks each player's router
to forward the game's port too, when it can (see [Connection records](#connection-records)).
Players whose games can't reach each other play through [the relay](#the-relay) instead.

Players must reach the server at its own address, not through a NAT that changes where their
packets seem to come from: the server tells players each other's addresses as it sees them.
Docker Desktop on macOS and Windows does that rewriting, so host on Linux (or on a VM's bridged
network), or run the [Windows build](#on-windows) on Windows, for games between different PCs.

## With Docker (recommended)

You need Docker with the compose plugin. In a copy of this repository, write the settings to
`docker/.env` (compose reads it for every command; it isn't committed):

```sh
cat > docker/.env <<END
CROSSCOM_PUBLIC_ADDRESS=203.0.113.10
CROSSCOM_SIGNUP=true
CROSSCOM_SIGNUP_CODE=$(openssl rand -base64 12)
END
docker compose -f docker/compose.yaml up -d
```

`CROSSCOM_PUBLIC_ADDRESS` is the address players connect to: the machine's public IP, or its
address on your LAN or VPN. A host name works too; the server looks it up as it starts.

The database and the optional settings file live in the `data` volume. The server runs as its own
user on a read-only image, with no capabilities; compose lets that user bind port 80.

Logs: `docker compose -f docker/compose.yaml logs -f`.

### Settings

In `docker/.env` (or the environment):

| Variable | Default | |
|---|---|---|
| `CROSSCOM_PUBLIC_ADDRESS` | (required) | The address players connect to |
| `CROSSCOM_SIGNUP` | `false` | `true` lets players make their own accounts |
| `CROSSCOM_SIGNUP_CODE` | (none) | A code players must give to sign up: at least 12 random characters |
| `CROSSCOM_LOG_LEVEL` | `info` | `error`, `warning`, `info`, `debug` or `trace` |
| `CROSSCOM_DOMAIN` | (none) | The server's domain, for [HTTPS](#https-with-caddy) (`compose.https.yaml` only) |
| `CROSSCOM_TRUSTED_PROXIES` | (none) | Reverse proxies in front of port 80, by address or network, separated by commas (`compose.https.yaml` sets it) |
| `CROSSCOM_ACCEPT_LOGS` | `true` | `false` turns [players' logs](#players-logs) off |
| `CROSSCOM_LOGS_MAX_MB` | `2048` | The most players' logs may take in all, in MiB; past it the oldest go |
| `CROSSCOM_LOGS_KEEP_DAYS` | `30` | Days players' logs are kept |
| `CROSSCOM_MIN_CLIENT_VERSION` | the server's release | The oldest Cross-Com release whose launcher and game client [may sign in](#older-clients), or `off` |
| `CROSSCOM_RELAY_PORTS` | the 16 after the secure port | UDP ports [the relay](#the-relay) uses (`21032-21047`), one per player it carries at once, or `off` |
| `CROSSCOM_RELAY_ALL` | `false` | `true` puts every player's matches through [the relay](#the-relay) |

Everything else can go in `crosscom-server.toml` in the volume (see below); the environment wins
over the file.

## HTTPS with Caddy

The launcher and the client DLL use the server's API over HTTPS: players signing in and making
accounts (which hands back the game token the game signs in with), players' logs, the client's
router reports, and the overlay's reads. They fall back to plain HTTP only for a server set up by
a private IP address (`10.x`, `172.16-31.x`, `192.168.x`, `100.64-127.x` as Tailscale uses,
`26.x` as Radmin VPN uses when this PC is on Radmin VPN too,
`fc00::/7`, link-local, or this machine) where nothing answers on port 443 at all. A server set up by name or by a public address is only spoken to over HTTPS,
whatever its name points at, and so is one whose HTTPS answers but fails (a certificate that
isn't valid): they refuse and say the server needs HTTPS. So a server on the internet needs
HTTPS (a domain and Caddy, below), and a LAN or VPN server without a domain is set up in the
launcher by its IP address.

`docker/compose.https.yaml` puts [Caddy](https://caddyserver.com) in front of the server's port
80. Caddy gets a certificate from Let's Encrypt and renews it by itself. You need:

- a domain (or a subdomain; a free dynamic DNS name works) with a DNS `A` record pointing at the
  machine's public IP;
- TCP ports 80 and 443 open or forwarded to the machine, as well as UDP 21030 to 21047 (the
  last 16 are [the relay's](#the-relay));
- Docker Compose 2.24.4 or later.

Add the domain to `docker/.env` and start both files together:

```sh
echo CROSSCOM_DOMAIN=play.example.org >> docker/.env
docker compose -f docker/compose.yaml -f docker/compose.https.yaml up -d
```

Use the same two `-f` files for every other compose command (`logs`, `exec`, `down`). Players set
up the launcher with the domain: its certificate is for that name.

What stays on plain HTTP, on port 80, and why:

- `GET /OnlineConfigService.svc/GetOnlineConfig`: the game asks for it there and can't use HTTPS.
- `GET /api/...` (the server's info, news and other read-only answers), for websites and tools
  that read them; Cross-Com's own launcher and overlay read them over HTTPS. None carries
  anything secret.

Everything else on port 80, notably `POST /accounts`, `POST /api/key-login`, `POST /api/logs` and the
router reports (`POST /api/forward`, `/api/reach`), is redirected to
`https://` the domain. Certificates' challenges are answered on port 80 too. The UDP ports aren't
proxied; the game's own sign-in goes there as before.

Caddy's address on the compose network is fixed (`172.31.80.10`), and the server trusts it alone
(`CROSSCOM_TRUSTED_PROXIES`): from it, the server counts each request as coming from the rightmost
`X-Forwarded-For` address, so the sign-in and sign-up limits count each player rather than Caddy,
and it refuses sign-ins and sign-ups unless `X-Forwarded-Proto` says HTTPS. From any other address those
headers are ignored. If `172.31.80.0/24` is already used on the machine, change the subnet,
Caddy's address and `CROSSCOM_TRUSTED_PROXIES` in `compose.https.yaml` together.

**IPv6.** The compose network has no IPv6, so when a player reaches ports 80 or 443 over IPv6,
Docker passes the connection on to Caddy from the network's gateway (`172.31.80.1`), and Caddy
can only name that: every IPv6 player looks like one client, sharing its limits, and the
launcher's connection test can't tell where to send its packet (the server refuses it rather
than send it to the gateway). Either publish Caddy's ports for IPv4 only (`"0.0.0.0:80:80/tcp"`,
`"0.0.0.0:443:443/tcp"`, `"0.0.0.0:443:443/udp"` in `compose.https.yaml`; give the domain no
`AAAA` record), or give the `https` network IPv6 (`enable_ipv6: true` and an IPv6 subnet under
its `ipam`), so Caddy sees players' own addresses.

Caddy runs from the official image, pinned by digest, on a read-only filesystem with only the
capability to bind ports 80 and 443. Its certificates live in the `caddy_data` volume; keep it,
or Let's Encrypt's rate limits may bite after a few rebuilds.

Without a domain (a server only on a LAN or VPN), leave `compose.https.yaml` out: the server
answers everything on port 80 as before.

With a reverse proxy of your own instead, have it set `X-Forwarded-For` (appending the client's
address on the right) and `X-Forwarded-Proto`, keep the plain-HTTP paths above on port 80 (with
bodies of 4 MiB allowed on `POST /api/logs`), and name it in `trusted_proxies`.

### Sharing a machine with another game's server

One machine can host this server and another game's server built the same way, such as
[5th Echelon Enhanced](https://github.com/JDevWebb/5th-echelon-enhanced) for Splinter Cell:
Blacklist. Their game ports differ (UDP 21030 and 21031 here, 21126 to 21128 there); what they
share is TCP 80 and 443, where both games ask for their online config, at the same path. One
Caddy holds both ports and tells the games apart: Future Soldier's request carries its own config
ID (`23ad683803a0457cabce83f905811dbc`), so it comes here and every other goes to the other
server. Launchers, overlays and tools ask by domain, one per server.

You need:

- two domains (or subdomains) pointing at the machine: one for each server;
- the other server's HTTP side (its online config and API) moved off port 80, to port 8080 on
  this machine by default, and set to trust Caddy (`172.31.80.10`, or the `172.31.80.0/24`
  network) for `X-Forwarded-For`. In 5th Echelon Enhanced that's `[public] proxies`, and
  `require_tls_for_credentials` keeps its passwords on HTTPS. Don't run its own Caddy as well;
- in `docker/.env`: `CROSSCOM_DOMAIN`, `OTHER_DOMAIN` (the other server's domain) and, if it
  isn't on port 8080 of this machine, `OTHER_UPSTREAM` (`host:port`, as Caddy reaches it).

Then start this server with all three files:

```sh
docker compose -f docker/compose.yaml -f docker/compose.https.yaml -f docker/compose.shared.yaml up -d
```

Players of this game set the server up by its domain, not the machine's address: the game finds
its online config either way, but the launcher and the overlay ask by name, and an address alone
would reach the other server's API (the launcher and the overlay say so when it does). Caddy's
rules are in `docker/Caddyfile.shared`.

## Without Docker

Build with the pinned toolchain (`rustup` picks it from `rust-toolchain.toml`):

```sh
cargo build --release -p crosscom-server
```

Then write `crosscom-server.toml` next to where you run it:

```toml
public_address = "203.0.113.10"
database = "crosscom.db"
log_level = "info"
# signup = true
# signup_code = "at least 12 random characters"
# trusted_proxies = ["127.0.0.1"]   # a reverse proxy on this machine, giving HTTPS
# accept_logs = true                 # players' logs (see below)
# logs_dir = "logs"
# logs_max_mb = 2048
# logs_keep_days = 30
# min_client_version = "0.1.4"       # older launchers and clients refused (see below); "off" for any
# reason_trace = true                # false: players' games don't trace the code that ends a lobby (the launcher passes it on)
# relay_ports = "21032-21047"        # the relay (see below); "off" for none
# relay_all = false                  # every player's matches through the relay
```

`reason_trace = false` turns off the game-side trace of which AI-library code ends a lobby for
every player (the launcher passes the setting on). It is on (`true`) by default; turn it back on
temporarily when diagnosing why lobbies or matches end.

and run `target/release/crosscom-server --config crosscom-server.toml`. Port 80 needs root or, on
Linux, `sudo setcap cap_net_bind_service=+ep target/release/crosscom-server`.

## On Windows

Each release has `crosscom-server-windows-x86_64.exe` (0.1.3 and later): the same server, one
file, nothing to install. Put it in a folder of its own with `crosscom-server.toml` beside it, let
it through Windows Firewall (`New-NetFirewallRule -DisplayName "Cross-Com server" -Direction
Inbound -Program "C:\CrossCom\crosscom-server-windows-x86_64.exe" -Action Allow -Profile Any`,
as administrator) and run it from that folder. Port 80 needs no administrator on Windows, but
Windows' own web server (HTTP.sys: IIS and the like) may hold it. Task Scheduler runs it at startup;
the [wiki](https://github.com/JDevWebb/cross-com-enhanced/wiki/Windows-Dedicated-Server) has it
step by step.

## HTTPS of its own (join codes)

A server without a domain can still have HTTPS: with `https_port` set (`CROSSCOM_HTTPS_PORT`), it
makes a certificate of its own the first time it starts (`https-certificate.der` and its key
`https-key.der`, beside the database) and serves HTTPS on that port. With `https_port` the same as
`http_port`, both are on one port: a connection starting with TLS's handshake (its first byte,
`0x16`) is HTTPS, any other plain HTTP. One port is all a router has to forward then, whatever
number it gives it outside.

No certificate authority vouches for it, so players set up with a **join code**:
`ADDRESS[:PORT]#FINGERPRINT`, the address and port they reach the server at (`:80` left out) and
the certificate's SHA-256 in hex, which the server logs as it starts (`HTTPS on the HTTP port 80
too, certificate ...`). Their launcher keeps both (`server` and `server_certificate` in the game's
`crosscom.toml`) and talks to that server over HTTPS taking that certificate alone, on its web
port, never falling back to plain HTTP. The client sends the game's online config request to the
code's port too (the game asks for port 80; the client's lookup answers with the code's).

The HTTPS side passes each request on to the HTTP side from `127.0.0.2`, which the server then
trusts as a proxy (as Caddy): `X-Forwarded-For` names the client, and sign-ins through it count
as HTTPS. So `https_port` needs `listen_ip` to be `0.0.0.0` or `127.0.0.1`.

**Players on the server's own network.** A server whose `public_address` is a public one gives
players on this machine, its network or a VPN its own address there (in the online config, and
for the secure server after sign-in): sent to the public address, they'd go out through the router
and back in, which many routers don't do, and their sign-in ticket (bound to the address it was
issued to) would be refused. For everyone else, players on its network are at its public
address. `answer_as_reached = true` does the first for a server whose `public_address` is a
private one too (one for its network and VPN alone); leave it off in Docker, where the server's
own address is its container's.

**A VPN whose addresses look public.** Radmin VPN gives its members addresses in `26.0.0.0/8`,
which is public address space. The server takes a player at such an address for one on its VPN
when its own address towards them is in that range too, and answers them as it does its own
network.

**A game on the server's own PC** (the host playing on the server the launcher runs) signs in
from `127.0.0.1` or one of the PC's own addresses. The server gives other players that game at
the server's address as each of them reaches it, on the game's own port (UDP 2346), and never at
`127.0.0.1`. The address echo tells that game the PC's address on its VPN (or the public
address, for a server on the internet) instead of where the server sees it, and the relay knows
it by any of the PC's addresses. The client opens the game's socket for other players on every
adapter (the game asks for one address alone), unless `peer_address` is set.

## News

The game shows news in its main menu (the Ghost Feed on the right) and on its Community Messages
screen. Put it in `news.toml` next to the database (or the file `news = "..."` names in
`crosscom-server.toml`); the server reads it each time a player signs in, so there's no restart:

```toml
[[news]]
title = "Double XP weekend"          # up to 60 characters
body = "All weekend, every ranked match."   # up to 500 bytes
date = 2026-11-20                    # shown as the date; today if left out
shows = "multiplayer"                # or "campaign" or "guerrilla"
```

The first item without `shows` appears in every view; others without it only under Community
Messages. The game takes up to 14. With no `news.toml`, players see a short welcome.

## Accounts

**Players have no passwords.** Each player's launcher makes an identity the first time it runs: an
Ed25519 key it keeps (encrypted for the Windows user), whose public half is the player's global
id. A player's account on a server belongs to their identity: the launcher makes it by signing its
name, and signs in by signing the server's name and the time, and the server answers a game token
that the launcher gives the game in place of a password (the game's own sign-in is readable on the
wire, so the token is good for this game on this server and nothing else). A player moves to
another PC by moving their identity (the launcher's Settings). A name is letters, digits, `-`,
`_` and `.`, up to 32; it's what others see in game.

**Made by players**, when sign-up is on: the launcher does it, as `POST /accounts` with
`{"name", "global_id", "time", "host", "signature", "code"}`, the signature the identity's over the
name, the server's name as the player set it up (it must be the name the request reached this
server by) and the time (within 5 minutes of the server's clock). It answers `201` with the
account's ID, name and a game token, or an error with `{"error": "..."}`: `403` without the right
code, `401` for a signature that doesn't match, `409` if the name is taken or the identity has an
account already (saying which), `400` for a name the game can't use or a time that's off, `429`
after too many tries (10 a day from one address; 200 sign-ups an hour in all, counting only those
with the right code).

If you leave sign-up open without a code, anyone who can reach the server can make accounts. The
server refuses a code shorter than 12 characters; make it random (`openssl rand -base64 12`), not a
word.

**Made by you** (test players, bots): these have a password instead, which the game signs in with
(set it as `password` in that copy's `crosscom.toml`; the launcher only makes identity accounts):

```sh
docker compose -f docker/compose.yaml exec server /app/crosscom-server \
  --config /srv/crosscom/crosscom-server.toml add-account NAME
```

It asks for the password and reads one line (shown as you type it). Or pipe it in, with `-T` so
Docker passes stdin on: `docker compose -f docker/compose.yaml exec -T server /app/crosscom-server
--config /srv/crosscom/crosscom-server.toml add-account NAME < password.txt` (`-` in the
password's place means the same). Giving the password on the command line (`add-account NAME
PASSWORD`) still works, but it's then in your shell's history and, while it runs, the machine's
process list.

(Without Docker: `crosscom-server --config crosscom-server.toml add-account NAME`.)

You can also add an account (or give an existing one a known password) straight in the `accounts`
table, with any SQLite client, while the server is stopped. Put the password in `password` and
leave `password_hash` empty (NULL):

```sql
-- For a new account: use the next free PID, at least 1048576 (0x100000).
INSERT INTO accounts (pid, name, password) VALUES (1048576, 'Kozak', 'hunter2');
```

On its first successful sign-in the server checks `password`, replaces it with an Argon2 hash in
`password_hash` and clears `password`. Until then the password is in the database in plain text.
A row with both `password` and `password_hash` set is refused, and the server logs why the sign-in
failed.

## The launcher's API

Always on, on port 80 next to the online config. The launcher uses it; so can a website or a bot.

`GET /api/info` gives the server's version, how many players are signed in to it and have played
in the last 24 hours, the lobbies waiting for players, and the news (as the game shows it: the
first 14 items, cut the same way; the date is today's for an item without one):

```json
{"name": "Cross-Com Enhanced", "game": "ghost-recon-future-soldier", "version": "0.1.6", "players_online": 3, "players_today": 8,
 "waiting": [{"kind": "Quick Match", "mode": "Conflict", "players": 1}], "news": [
  {"title": "Double XP weekend", "body": "All weekend, every ranked match.", "date": "2026-11-20", "shows": "multiplayer"}
], "udp_ports": [21030, 21031]}
```

`game` says which game the server is for: the launcher and the overlay check it, and say so
when an address reaches another game's server (on a machine that hosts both, see above).
`shows` is `null`, `"multiplayer"`, `"campaign"` or `"guerrilla"`. A player counts from their
sign-in until their game disconnects, or a minute after it stops answering. `waiting` lists the
lobbies a Quick Match or squad match search would find (matchmade, with a public slot free, and
its host's game heard from in the last minute), oldest first and at most 20: what kind, the mode when the lobby says it, and how many are in it,
never who. A lobby a player needs DLC packs to join also has `packs`, their numbers (`[1, 3]`:
Arctic Strike and Khyber Strike): its host's packs, since the game refuses a lobby whose host
has a pack it hasn't, and its mode's (Stockade, Takeover). The overlay tells players in the
game's menus when one starts waiting, or that one is waiting they can't join and which pack it
needs, and the launcher shows it on Play. `udp_ports` are the
sign-in ports, which clients' connection tests ask (see [Connection records](#connection-records)).
A server whose `public_address` is a public one also gives it as `public_address`: a client
that set the server up by an address on its own network (the host's own game, at `127.0.0.1`)
then still forwards its game's port for the players on the internet.

The `POST`s (`/api/key-login`, `/accounts`, the router reports) take JSON only, sent as
`Content-Type: application/json` (`415` otherwise), and none from a web page: one carrying an
`Origin` header, or a browser's `Sec-Fetch-Site` other than `same-origin` or `none`, is refused
(`403`). Otherwise any website a player opened could have their browser post here in their
name; a script, a bot or `curl` sends neither header. The HTTP side answers 64 connections at
once, 4 from one address (behind Caddy, from one player), keeping the last 8 for the game's
online config.

`POST /api/key-login` with `{"global_id", "time", "host", "signature"}` signs a player's identity
in (the signature over the server's name, as the request reached it, and the time): `200 {"pid":
..., "name": ..., "token": ...}` with a new game token, `404` when the identity has no account here
(only its holder can learn that), `401` when the signature doesn't match, was made for another
server, or was used already (each goes through once), `400` for a time more than 5 minutes off.
Failed tries count with the game's own sign-in: after 10 in 15 minutes from one address, or for
one identity, it answers `429`. Like sign-up, it goes over HTTPS when the server has it; through a
trusted proxy, both answer `403` to a request that didn't come over HTTPS.

`POST /api/signed-in` with `{"account": ..., "token": ...}` (the account's game token) answers
`200 {"signed_in": true | false}`: whether that account's game is signed in now. The overlay asks
before it says the game signed in. Only the token's own account is answered (`401` otherwise),
over HTTPS only, as the router reports are.

`POST /api/check-host` with `{"web_port": 8080, "udp_ports": [21030, 21031]}` checks a server
hosted at the caller's own address from outside, as a host's launcher asks the community server
to: the web port for `/api/info` (a Cross-Com server says `game` there), and each UDP port for the
address echo every Cross-Com server answers. It answers `{"address": ..., "web": "ok" | "no
answer" | "another server", "udp": [{"port": ..., "answers": true}]}`. Only the caller's own
address, only a public IPv4 one (`400` otherwise), up to 4 UDP ports, 3 checks a minute from an
address (`429`).

`POST /api/import-progress` with `{"global_id", "time", "host", "rows", "signature"}` brings a
player's progress from another server into their account here (see
[Progress from other servers](#progress-from-other-servers)): `rows` in hex, signed by their
identity like a key sign-in. `200 {"rows": ...}` with how many were taken, `404` without an
account here, `409` when the account has brought progress over before, `422` for numbers no game
could have, `401` for a signature that doesn't match. Over HTTPS only, as sign-ins are.

`GET /api/leaderboard?mode=conflict` ranks every player who has played that mode (`all`,
`conflict`, `decoy`, `saboteur`, `siege`, `stockade` or `takeover`; `all` without one), from
the numbers the game saves after each match: most wins first, then kills, then objectives, at
most 100. The in-game overlay shows it.

```json
{"mode": "conflict", "modes": ["all", "conflict", ...], "rows": [
  {"rank": 1, "name": "Kozak", "wins": 3, "losses": 1, "kills": 9, "deaths": 2, "objectives": 1, "seconds": 1140}
]}
```

## Players' logs

After each game, the player's client sends its log (`crosscom.log`, what the client DLLs did:
signing in, the overlay, anything that failed) to the server, so when something breaks you can
read what happened on their PC without asking them for files.

**What and when.** Each run of the game has its own log: as the game starts, the last run's
`crosscom.log` moves to `logs\crosscom-<date>-<time>.log` in the game's folder (the 20 newest are
kept). The launcher sends the run that just ended as soon as a game it started exits (with the
game's exit code), and any others still waiting as it starts. A game started without the launcher
sends the earlier runs itself, over HTTPS, a little after it signs in. Each run is sent once;
it's then renamed `*.sent.log`, and the player keeps it.

**What's taken out first.** Before a log leaves the PC, the client takes out the Windows user
name (wherever it appears, and the folder name in `C:\Users\<name>`) and what the game signs in
with (its game token, or an operator account's password), should either be in it; both become
`<user>` and `<password>`. The account name stays: the server
knows it. A log over 2 MiB is cut to its first 256 KiB and its last 1.75 MiB. The copies on the
player's PC aren't changed.

**PunkBuster's logs.** If a PunkBuster log was written during the run, the last 64 KiB of the
newest client log (`pbcl.log`) and of the newest file in `svlogs` (a host's server log) are added
to the report, each under a heading naming the file. PunkBuster records there why it kicked a
player. The client replaces every IPv4 address (and port) with `<ip>` and every 32-digit player ID
with `<guid>`, and the CD key with `<cd key>`. Player names, slot numbers and times stay, so a
kick can be matched to a player in the other logs.

**Who may send.** `POST /api/logs` is only taken from an address the account it names
(`X-Crosscom-Account`) signed in to the game from in the last 24 hours (IPv4 exactly, IPv6 by its
/64; behind Caddy, the player's own address), otherwise `403`. Where the player plays from stands
in for a sign-in, so strangers can't fill your disk. Through Caddy
it's only taken over HTTPS (`403` otherwise). On
top of that: 20 an hour from one address (`429`), 4 MiB at most (`413`, refused from the
`Content-Length` before the body is read), 4 at once in all and 2 from one account, each given 10
seconds plus a second for every 32 KiB (a minute at most) and cut off after 10 seconds without a
byte. Never from a web page (`403` with an `Origin` header). The same run sent twice gets the
same report.

**Where they're kept.** In `logs_dir` (`logs` beside the database: `/srv/crosscom/logs` in the
Docker volume), a folder a day: `<YYYY-MM-DD>/<report id>-<account>.log`, with a `.json` beside it
holding what the client said (account, client and launcher versions, DX11 or DX9, Windows
version, the run's file name, the game's exit code: the launcher knows it on Windows, or why
there isn't one (`X-Crosscom-Exit-Reason`: `no_launcher`, `relaunch_timeout`, `still_open`)),
the client's address and when it came. Optional diagnostic fields are the display adapter and
driver version (`gpu`), loaded third-party module basenames (`mods`: `.asi` modules and DLLs
from outside the game and Windows folders, names only) and the newest game WER summary from
the last day (`wer`: event type, application/module names and versions, exception code and
offset; no paths). The log body may end with a labelled, redacted section holding the last
8 KiB of the launcher's `launcher.log`, attached when the run was sent. `logs list` shows a crash's code in hex with what it
means (`0xC0000005 (crash: access violation)`), and an unknown code as `- (still_open)` when
the report says why. Older pending runs the launcher sends in a later batch are `no_launcher`:
it didn't watch them. The in-game client's own uploads (runs started without the launcher) say
`no_launcher` too: it can't know the game's exit code. If the same run is uploaded twice, the
first report is kept and metadata it lacked (such as the exit code and its reason) is filled in
from the later upload. A report ID
is the time it came (UTC) and six random hex digits: `20261115-123456-ab12cd`; the launcher shows
the player the last one in its Settings, so they can tell you which is theirs. Logs older than
`logs_keep_days` (30) are deleted as new ones come, and past `logs_max_mb` (2048) in all, the
oldest of whichever account takes the most space: an account sending many only pushes out its
own. They're never served over HTTP.

**Reading them:**

```sh
docker compose -f docker/compose.yaml exec server /app/crosscom-server \
  --config /srv/crosscom/crosscom-server.toml logs list          # newest first
docker compose -f docker/compose.yaml exec server /app/crosscom-server \
  --config /srv/crosscom/crosscom-server.toml logs show 20261115-123456-ab12cd
docker compose -f docker/compose.yaml exec server /app/crosscom-server \
  --config /srv/crosscom/crosscom-server.toml logs stats --days 30
```

(Without Docker: `crosscom-server --config crosscom-server.toml logs list`.) `logs show REPORT`
prints the report's metadata first (account, client, launcher and exe versions, exit and its
reason, GPU, mods, WER, address, run and size), then the log itself. The files are plain text in the volume too.
`logs stats [--days N] [--top N] [--all]` covers the last 30 UTC days by default and groups
the reports by crash signature (exit code and, when it is unknown, its reason; top stack frame,
last action, client version and exe), with counts per day and per version, the total without the
signature's top outlier account, and the signatures that first appeared on the newest day.
Clean exits (`exit 0`) are counted in one summary line and hidden unless `--all` is passed;
`--all` also lists every signature instead of the newest `--top N` (default 20; `--top 0` shows
all). An unknown exit shows its reason when the report has one, such as
`unknown (no_launcher)`. Log-upload bookkeeping lines don't count as the last action.

**Turning it off.** `accept_logs = false` (`CROSSCOM_ACCEPT_LOGS=false`) and the server refuses
them all (`403`). Players turn sending off in the launcher's Settings ("Send game logs to the
server after each game") or with `send_logs = false` in `crosscom.toml`.

**Tell your players.** Something like: "After each game, your Cross-Com client sends its log to
this server so we can fix problems. It says what the client did (signing in, errors), your
account name, your Windows version and your IP address; your Windows user name and your sign-in
token are taken out first. Logs are kept for 30 days and only the server's hosts read them. Turn it off
in the launcher's Settings."

## The relay

Matches are peer to peer: the server introduces the players and has their games punch through
their routers. That fails between some routers: those that give each destination a port of its
own (a symmetric NAT: Cloudflare's WARP, many mobile carriers and some ISPs), and two players who
both have one can't reach each other at all. For them the server relays the match: each such
player gets a UDP port of the server's (`relay_ports`, by default the 16 after the secure port:
21032 to 21047), their games are told to reach each other there, and the server passes their
packets on. No setting is needed on the players' side; it works with any client.

- **Who goes through it:** a player whose game reaches the server's two UDP ports from different
  public ports (its connection gives each destination a port of its own), on Cloudflare's WARP
  (seen at `104.28.0.0/16`), or whose client reports a symmetric NAT and no port forward, from
  their first lobby; and
  two players whose join failed within seconds, or whose games already reached each other through
  the relay, for the next two hours (from their next lobby: the game learns where it's reached as
  it opens Multiplayer). The relay is chosen for each pair: a player who needs it is carried with
  every player it meets, and two players who don't are given their own addresses, whoever else is in
  the match. A pair that isn't carried is not offered the relay at all, so its first join ends if
  the direct path doesn't work; that pair is carried from its next lobby. `relay_all = true`
  (`CROSSCOM_RELAY_ALL`) puts everyone through it, for players whose direct connections mostly fail.
- **What it costs:** the server carries those players' match traffic, a few KiB a second each
  (bursts as a match loads), and each takes a port while it plays; with every port taken, the
  quietest player's goes to the next. Matches through it go by way of the server, so they're
  slower than direct ones between players near each other and far from it.
- **Who it reaches:** a port takes packets only from the players its player was introduced to
  (in a session together, a lobby they chose, an invitation), at the addresses the server sees
  them at, and only so much a second. It reaches no one a direct connection couldn't.
- **Its ports** must be open, or forwarded to the server, like the others. `relay_ports = "off"`
  turns it off; with fewer ports, fewer players are relayed at once. The log says when it starts
  carrying two players (`Relaying ...`) and when it decides a pair needs it, and warns, at most
  once a minute, when players needed a port while every one was in use (`Relay full: ...`): more
  ports are the answer.

### Netcode switches

Changes to how a match's traffic and sessions are handled; each is on by default and can be
turned off, or set back to its old value, one at a time (for a test rig, or to find which one a
problem comes from). They are in the `[relay]` and `[session]` tables of `crosscom-server.toml` (or
in the environment).

- **`relay.forward_early`** (`CROSSCOM_RELAY_FORWARD_EARLY`, on): a packet to a player who hasn't
  yet sent to the sender's port is dropped (counted as "not yet") until it has. With this on (the default), it goes
  on at once when the destination's address is known from its other packets (a packet to another
  port, to its own port, or its client's hello) and the destination was introduced to the sender's
  port; that address then stands for the destination's packets to that port until a real one comes.
  Nothing is learnt from packets of players the port wasn't introduced to. When a pair of players
  ends (a player signs out, or both fall quiet for a minute) the log says, in one line, how many
  packets went through, how many of them early, how many were dropped (not yet, over the limits),
  the largest datagram and how long the first took (`Relay pair ... ended after ...`). A relay node
  reads the same setting from its own file.
- **`relay.sticky_ports`** (`CROSSCOM_RELAY_STICKY_PORTS`, on): without it, the lowest free port goes
  to the next player at once, which may be the port the game of the last one is still closing a
  connection on. With it, a freed port rests for 35 s (the game's own wait for a half-made
  connection) and goes back to its player if it asks again; with every other port taken, the one that
  rested longest is given anyway, before another player's port is taken for being quiet, and the log
  says so. This applies to the server's own ports and to its mirror of each relay node's (the nodes
  take whatever the server tells them).
- **Fragments:** the relay's sockets allow datagrams to be fragmented (Linux's default sets the
  "don't fragment" flag on what fits the path), as the game's packets go up to 2048 bytes. Nothing
  to switch; the pair line above has the largest datagram.
- **`session.gone_after_secs`** (`CROSSCOM_SESSION_GONE_AFTER_SECS`, 25): how long a host's game may be
  silent (any packet, pings included, counts as hearing it) before another member may take its
  session over. The game pings every 10 s, so the old 8 could take a healthy quiet host's session; 25 cannot.
  Above 15, a member that asks too early is told no and may ask again after 5 s instead of a minute.
  Lobbies stop being offered to searches after 20 s of silence whatever this is.
- **`session.trim_urls`** (`CROSSCOM_SESSION_TRIM_URLS`, on): a game registers several addresses (one per
  network adapter, its public one), and the server used to give a player all of them, plus the pair's relay
  address, and the game dials each. With this on, a player whose pair is on a relay is given that relay's
  address and no other: not the other player's public address (a path that answers the game's handshake and then
  carries nothing ends the match), not an address on its own network, and not the relay of another node. Two
  players behind one public address keep their addresses on their own network next to the relay. Pairs not on a
  relay are given their addresses as before.
- **`session.hide_closed`** (`CROSSCOM_SESSION_HIDE_CLOSED`, on) and
  **`session.closed_properties`** (`CROSSCOM_SESSION_CLOSED_PROPERTIES`, `ID=VALUE` entries, none):
  a host's game that has closed its lobby (or whose match started) refuses a joiner with a code the
  joiner reports as "reason 10". With `hide_closed`, searches and the waiting list leave out a session
  with one of `closed_properties` set to its value, and one a member went out of less than 5 s ago
  (the host's own count of free places comes back as it notices the leave). The server cannot add
  the joiner to a session itself, so only offering is held back. `closed_properties` is empty
  because which property carries "closed" (or the match having started) is not known to the server: with `hide_closed` on, each
  `UpdateSession` that changes properties is logged (`updated session ...: ID: before -> after`).

### Relay nodes

A relay node is the same program with `role = "relay"`: it only forwards match traffic, near
players who are far from the network's main server, for the players that server (the
matchmaking server) introduces to it. It has no database, sign-in, HTTP or game services, and
nothing to back up.

```toml
role = "relay"                        # CROSSCOM_ROLE
public_address = "203.0.113.10"       # the node's public IP address (not a name)
relay_ports = "21032-21047"

[relay_role]
mm_address = "203.0.113.1:21049"      # the matchmaking server's link port; CROSSCOM_RELAY_MM_ADDRESS
node_id = "relay-1"                   # its name there; CROSSCOM_RELAY_NODE_ID
key_file = "relay-link.key"           # CROSSCOM_RELAY_KEY_FILE
```

- **The key:** 32 random bytes (`head -c 32 /dev/urandom > relay-link.key && chmod 600
  relay-link.key`), in the folder of `database` unless the path says otherwise. The matchmaking
  server's entry for the node has the same key. The node also keeps `relay-link.epoch` there.
- **Ports:** only `relay_ports` (UDP) open to players. The link to the matchmaking server is
  opened by the node, so nothing else needs to be open; the matchmaking server's link port must
  take it from the node's address.
- **Limits:** a node forwards less than a full server by default, as it often shares its machine:
  500 packets and 1 MiB a second per port, 5000 packets and 2.5 MB (20 Mbit/s) a second for the
  node (`port_packets_per_second`, `port_bytes_per_second`, `node_packets_per_second`,
  `node_bytes_per_second` in `[relay_role]`). Its memory is a few MB plus 64 KiB per port.
- **What it knows:** the players it's told of, by account number and the address the matchmaking
  server sees them at, in memory only, for as long as they play through it. Its log names
  accounts, not addresses.
- **If it restarts,** it tells the matchmaking server, which sends its table again; a match
  through it loses well under a second. If the matchmaking server restarts, the node forgets its
  table and is sent the new one. `crosscom-server` commands other than serving (`add-account`
  and the like) don't run on a relay node.

**On the matchmaking server**, each node is listed in `[relay_nodes]`, with the UDP port their
links come to. Without `link` (the default) the server uses no nodes, only its own relay.

```toml
[relay_nodes]
link = "0.0.0.0:21049"                # UDP; CROSSCOM_RELAY_LINK

[[relay_nodes.nodes]]
id = "relay-1"                        # the node's node_id
address = "203.0.113.10"              # its public_address: players reach it there, its link comes from it
ports = "21032-21047"                 # optional: its relay ports must then be exactly these
key_file = "relay-1.key"              # the node's key (or key = "64 hex digits")
region = "Singapore"                  # optional, for the log
```

- **Firewall:** the link port takes UDP from the nodes' addresses only; nothing else is opened.
  A datagram from another address, or not sealed with that node's key, is dropped.
- **The log** says when a node links, says hello (its release and ports) and is up, and when it
  goes down (`Relay node ... down`: silent for 30 seconds; new pairs then go to another node, or
  to the server's own relay). A node whose address or ports aren't as configured is refused
  (`... not used`). Every ten minutes, a node that did something gets a line of counters: packets
  forwarded, pairs relayed, refusals, packets that came before their introduction.
- **Restarts:** the server keeps `relay-link-mm.epoch` beside the database. After it restarts,
  each node forgets its table at its next report (within 3 seconds), so matches relayed by a
  node end with a restart of the matchmaking server, as they do through its own relay.
- **Which node:** each node lists the players it's the home of, by country. A player who needs
  the relay is homed by the address the server sees it at, by the regional internet registries'
  public statistics (built into the server, see `scripts/ipv4-countries.py`; nothing is looked
  up as it runs):

  ```toml
  [relay_nodes]
  default = "local"                     # the home of players no node takes (the default)

  [[relay_nodes.nodes]]
  id = "relay-1"
  # ...
  countries = ["KR", "JP", "TW"]        # ISO codes (the United Kingdom is GB)
  registries = ["apnic"]                # and the rest of a registry's countries: afrinic, apnic,
                                        # arin, lacnic, ripencc (a country another node names stays its)
  except_countries = ["AU", "NZ"]       # but these (they go to the default)

  [[relay_nodes.homes]]                 # before countries: a network placed in the wrong country
  address = "198.51.100.0/24"
  node = "local"                        # a node's id, or local
  ```

  The server refuses a country or registry two nodes name, a code the statistics don't have, or a
  node that isn't listed; it logs whose home each node is as it starts.
- **What can change it:**
  - players on the server's machine, its LAN or a VPN, or on a relayed network such as WARP
    always use the server's own relay (a node knows players only by the address the server sees);
  - a player whose friend, squadmate or session mate is already on another node goes there
    too, so a party plays through one node;
  - a node that's down or full: the next node up with room, then the server's own relay;
  - with `relay_all`, everyone uses the server's own relay.

  A player stays on its node while that node is up, however often its game asks; it's logged
  (`0x1234's relay home: relay-1 (country KR)`). Two players meet on one node: the one either was
  homed on, or the host's when they were homed on different ones (logged as `relay_conflict`, and
  counted in the connection records: one of them may then not reach the match). Two players
  neither of whom was homed meet on the node both would be homed on (kept for the pair while it's
  up), else the server's own relay. When no entry names a node (`countries`, `registries`,
  `default`, `homes` or `force`) everyone stays on the server's own relay and the nodes only link
  and report; with `relay_ports = "off"` there, players who need a relay go to the first node up
  with room.
- **Testing aid, not for players:** `[[relay_nodes.force]]` puts a player on a node whatever its
  country, friends or `relay_all`, by account name (`account = "testbot-1"`) or address (`address
  = "203.0.113.7"`), with `node = "relay-1"` or `"local"`; or from the environment,
  `CROSSCOM_RELAY_FORCE="testbot-1=relay-1 203.0.113.7=local"`. Each one is logged as the server
  starts. Forcing chooses the node only: a player is relayed at all only with `relay_all`, after a
  failed join, when its client reports a router that needs it, or on WARP, so a test rig runs
  with `relay_all = true`. The server must see the players at public addresses: a player at a
  private, loopback or VPN address can't use a node, forced or not. A player keeps the node it's
  given first until it signs out (or the node goes down).
- **Releases:** a node and its matchmaking server may run different releases. They link while
  the relay link protocols they speak meet (each release speaks its own and the one before). If
  they have none in common, both logs say so (`... speaks relay link protocol ...: Update the
  older of the two`), the node is down at once and its players use the server's own relay.

#### Installing a relay node

A relay node fits on a small Linux machine that already runs another service (x86-64, the GNU C
library 2.35 or newer, 300 MB of memory free). `deploy/linux/install-relay.sh`, run as root from
a checkout of the release, installs it next to that service and touches nothing of the
service's:

```sh
sudo deploy/linux/install-relay.sh --id relay-1 --public-ip 203.0.113.10 \
    --mm 203.0.113.1:21049 --release 0.2.0 \
    --coordinator https://coordinator.example.org --token-file join-token
```

- It makes a `crosscom` user, downloads the release and installs it in `/opt/cross-com` only if
  its signature matches the release key. It writes `/etc/cross-com.toml`, makes the link key
  once (`/var/lib/cross-com/relay-link.key`) and installs `cross-com.service`
  (`deploy/linux/cross-com-relay.service`).
- **Limits:** the unit gives the node at most 128 MB of memory and a low CPU weight, and under
  memory pressure the kernel stops it before the machine's own service. It runs with no
  privileges and can write only `/var/lib/cross-com`.
- **Output:** it prints the `[[relay_nodes.nodes]]` entry for the matchmaking server's settings,
  with the key, and the coordinator commands that make the node a relay. Pass the key on over
  SSH only.
- **OS library upgrades:** when `/etc/needrestart/conf.d` exists, it writes
  `/etc/needrestart/conf.d/50-cross-com.conf` so `needrestart` doesn't restart `cross-com` (or
  `cross-com-coordinator`) after an unattended library upgrade: a restart would drop every
  match and bypass the coordinator rollout's wait. Those upgrades are taken at the next planned
  restart; `needrestart -b` shows the restart list. The root updater also writes this file after
  a successful update when the updater itself was installed from this release; an updater
  installed by an older release is not replaced by a server update, so re-run
  `install-updater.sh` (or add the file) on nodes that upgraded in place.
- **Firewall:** players need UDP `--ports` (21032-21047 by default). With ufw active, it adds
  one rule and records it, and `--uninstall` removes it. Otherwise it changes no firewall and
  prints the command to run. A node needs no HTTPS name, web server or reverse proxy, and the
  script never touches their settings.
- **Running it again** with the same options changes nothing. With new options it rewrites the
  settings, keeps the old file beside them and keeps the key. Once the node has joined the
  network, a new run removes the join token from the settings.
- **Updates:** it installs the root updater (see "Updating itself"). The node reports to the
  coordinator, and it is told about a new release before its matchmaking server is. It installs
  that release only while no match goes through it: no relay port has carried a packet for two
  minutes. The updater checks that the new release came up at `http://127.0.0.1:8091/api/info`,
  which the node serves on loopback only (`info_address` in `[relay_role]`, `--info`).
- `--uninstall` removes what it put there and keeps the key and membership. `--purge` removes
  those and the user too.
- `scripts/relay-node-selftest.sh` runs the whole install in a throw-away container with no
  network, against a release signed with a throw-away key.

## Connection records

Players' games connect to each other, and the game doesn't tell the server when they can't: a
player who can't reach a match's host leaves the session after half a minute or so, and their
game says "Connection to server lost". So the server records how each join went, to show how
often that happens and with which routers.

**What's recorded.** A join is noted when a player joins a session (or its host adds them), with
the NAT probes they ask for meanwhile, and recorded when it ends: how long they stayed, and how it
ended (they left, the host took them out, their game lost the server, or the host had gone
first). A join that ends within 90 seconds is counted as ending early: likely a failed
connection, though a player backing out of a lobby looks the same. A join can also fail before
it starts: a player picks a lobby from a search, can't reach its host, and gives up (their game
then hosts a lobby of its own). A lobby picked whose host hasn't added the player within 60
seconds is recorded as `unreached`. Each record also has what both
players' clients said about their routers: whether they forward the game's port, and how they map
ports (consistent, or symmetric: a port per destination, which other players mostly can't punch
through). Records name players by account, with no addresses, and are kept in the database for
90 days. A join that ends early is also logged (`... ended after 33 s: left`). When the two
players' games reached each other through a relay, the record names it (`local` for the
server's own, else the relay node's id) and the summary counts joins by it; it's the relay
their games last went through while both were signed in, so a join made directly between two
players relayed earlier that evening may be counted as relayed. A join between two players homed
on different relay nodes is marked too, and the summary counts those and how many ended early.

**Reading them:**

```sh
docker compose -f docker/compose.yaml exec server /app/crosscom-server \
  --config /srv/crosscom/crosscom-server.toml connections 30     # the last 30 days
```

```text
Joins in the last 30 days: 120
  failed or ended within 90 s: 9 (8%)
    never got in: the host never added them: 3
    the player left: 3
    the host took them out: 1
    their game lost the server: 2
  (and 4 ended because the host had gone, not counted)

By the joining player's router                  joins  ended early
  port forwarded                                    51      1 (  2%)
  no forward, consistent NAT                        58      4 (  7%)
  no forward, symmetric NAT                         11      4 ( 36%)

By both players' routers                        joins  ended early
  either forwarded                                  70      2 (  3%)
  ...

Players whose joins ended early most often (3 joins or more):
  Kozak                      3 of 5   ( 60%)
```

A player near the top of that last list, with a symmetric NAT and no forward, is one to ask to
turn on UPnP, or to run the launcher's connection test (Settings › Network). In testing, a
player behind a symmetric NAT couldn't get into a lobby whose host had no forward either
(`unreached`), and got in as soon as the host's router forwarded.

**Whether players can be reached where they announce themselves.** When a game registers its
addresses, or its client reports a new forward (not the same one renewed), the server checks the address other players will be
given first: it sends a NAT probe there from a socket of its own, one the player's router has
never seen, and waits a second and a half for the game to answer, as games answer each other's.
An answer means the address takes packets from anyone, so any player can join that game's
matches (`... answers at 203.0.113.7:2346 from anywhere`); none means only players whose games
can punch through can (`... didn't answer ... from outside`). Records note it for both players,
and the summary sums joins up by the host's (`By the host's announced address`). A router that
lets in anything from an address its player has already sent to, whatever the port, counts as
reachable here, as the server's address is one it has.

**Matchmaking around it.** A player whose router gives a port per destination (a symmetric NAT,
as their client reports) and doesn't forward the game's port can't punch through to a host. Their
Quick Match searches aren't offered lobbies whose host was checked and can't be reached from
outside (logged: `... can't punch through ...: not offered 1 lobby(ies) ...`), so their game
hosts a lobby of its own instead of trying a join that would fail. Hosts not checked are offered
as before, and so is every lobby to everyone else; invitations and joining a friend aren't
touched.

**When a game announces the wrong adapter.** A PC with a VPN, Hyper-V or VirtualBox may have its
game announce that adapter's address on its network instead of the one that reaches the server.
The client's router report names the right one, and carries the player's game token as proof it's
theirs: the server then puts it first for players at the same house, and logs `... announced
another adapter's address than the one reaching the server`. A report without a token (an older
client) is kept only when it names the socket the game announced, so someone else behind the
same public address can't point the player's joins elsewhere.
The game announces one address and, left alone, also listens for other players on that address
only, so players on the PC's other networks couldn't reach it whichever it picked. The client
opens that socket on every adapter instead, and the server puts the address each player can
reach first.

**Where the router details come from.** While the game runs, the client reports the game's
peer-to-peer socket on the player's network to `POST /api/forward`, with the port the router
forwards to it, if any:

```json
{"account": "Kozak", "local": "192.168.1.20:2346", "forward": {"port": 40000, "how": "UPnP"}, "nat": "consistent"}
```

The server takes it as the named player's when their game is seen at the address it came from
(from a client that names no one, the player seen there whose game registered that socket)
(`200 {"address": ..., "port": ..., "open": ...}`: where it sees the caller, the socket's public
port once the game has registered it, and whether the server reached the game at its announced
address, once checked). A forward is then given to the other players in that player's matches
first, on the address the server sees the player at, for 35 minutes from each report (the client
renews it every 10). It isn't given to players on the same network: they get each other's
private addresses first.

`POST /api/reach` with `{"port": 40001, "nonce": "0123abcd..."}` sends `crosscom-reach ` and the
nonce, once, to that port at the caller's own address, which is how the client checks a forward
works. It only sends to the caller, to port 1024 or above, smaller than the request, and 4 a
minute from an address; reports are 12 a minute. Both take no password, and go over HTTPS:
through Caddy, the server refuses them over plain HTTP (`403`).

**Tell your players**, with the logs note: "While you play online, your client also tells this
server about your router (your PC's address on your network, the port it forwards to the game,
how it handles ports), and the server records how each join into a match went, by account and
without addresses, for 90 days. Turning off port forwarding in the launcher's Settings stops the
router report."

## Progress from other servers

Players who played online somewhere else first can bring their progress with them, once: in the
launcher, **Settings › Saves › Bring my progress over**. They start the game for the server they
played on, wait in its main menu, and the launcher reads their statistics from the game's memory
(the Career characters and loadouts, and the numbers the game keeps) and sends them here, signed
by their identity.

The launcher is open source, so anyone could send any numbers. The server takes an import on its
own terms:

- **Once per account.** A second import is refused.
- **Only what a profile can hold:** no Career character above level 80 (the game's highest, with
  all three DLC packs), no negative leaderboard number, nothing over the limits a game's own
  saving has. The challenges' numbers (about friends on the other server) aren't taken.
- **Off the leaderboard until played on.** An account that imported is left off the leaderboard
  until it has played a ranked match here.
- **Undone by you.** What the account had before is kept with the import.

```sh
docker compose -f docker/compose.yaml exec server /app/crosscom-server \
  --config /srv/crosscom/crosscom-server.toml imports                # who brought progress over
docker compose -f docker/compose.yaml exec server /app/crosscom-server \
  --config /srv/crosscom/crosscom-server.toml imports undo Kozak     # back as it was before
```

Undoing an import puts the account's statistics back as they were before it (what they've played
here since goes too), and lets them import again.

## Backups

A native Linux install keeps its state in two SQLite files:
`/var/lib/cross-com-coordinator/coordinator.db` and `/var/lib/cross-com/crosscom.db`. Back them
up with SQLite's online `.backup` rather than a plain file copy (the coordinator uses WAL).
`deploy/linux/backup.sh` backs up both, plus `/var/lib/cross-com/coordinator-credentials`,
`/var/lib/cross-com/relay-*.key` and `/etc/cross-com.toml`:

```sh
sudo install -m 700 deploy/linux/backup.sh /opt/cross-com/backup.sh
sudo install -m 644 deploy/linux/cross-com-backup.service \
  deploy/linux/cross-com-backup.timer /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now cross-com-backup.timer
```

Every two hours (`:15`) it writes `/var/backups/cross-com/<UTC stamp>/` with those eight files and
keeps the newest 48 complete snapshots (about four days). Each SQLite backup waits on a lock
(busy timeout and retries), is checked with `PRAGMA quick_check`, and is written into a hidden
temporary directory that is renamed only when complete; a failed run leaves no partial snapshot
and incomplete ones are removed. The snapshots are root-only (`700` directories, `600` files)
because they contain the server's credentials and relay keys. The coordinator's join token is
not in its database (only its hash is kept): store the token separately.

**Off-site copy.** When `/etc/5th-echelon/backup.env` is readable and `rclone` is installed at
`/usr/local/bin/rclone`, the script mirrors `/var/backups/cross-com` to
`R2:<BACKUP_R2_BUCKET>/cross-com/<BACKUP_NAME>` using that file's existing R2 credentials (they
are shared with the host's 5th Echelon backup only by reading the same environment). To use
another environment file set `CROSSCOM_BACKUP_ENV`; it needs `BACKUP_R2_ENDPOINT`,
`BACKUP_R2_BUCKET`, `BACKUP_R2_ACCESS_KEY_ID`, `BACKUP_R2_SECRET_ACCESS_KEY` and optionally
`BACKUP_NAME`. The mirror is **not encrypted** by this script: keep the bucket private or add
encryption, since the snapshots hold credentials. A failed mirror leaves the local snapshot in
place and fails the unit, so it shows in `systemctl --failed`.

**Health check.** `deploy/linux/health-check.sh` with `cross-com-health.service` and
`cross-com-health.timer` (hourly) reports failed Cross-Com units, inactive services, a backup
older than three hours, or an incomplete snapshot: it logs to the journal and exits non-zero, so
the failed service is visible in `systemctl --failed`. Install it beside the updater:

```sh
sudo install -m 700 deploy/linux/health-check.sh /opt/cross-com/health-check.sh
sudo install -m 644 deploy/linux/cross-com-health.service \
  deploy/linux/cross-com-health.timer /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now cross-com-health.timer
```

It has no external notification channel of its own.

**Restoring.** Test a restore from a copy first, then stop the service, replace its database with
the snapshot's file under the service account's ownership, and remove any stale `-wal`/`-shm`
files before starting it again:

```sh
sudo systemctl stop cross-com
sudo cp -p /var/lib/cross-com/crosscom.db /var/lib/cross-com/crosscom.db.before-restore
sudo install -o crosscom -g crosscom -m 640 \
  /var/backups/cross-com/<stamp>/crosscom.db /var/lib/cross-com/crosscom.db
sudo systemctl start cross-com
```

Do the same for `cross-com-coordinator` with `/var/lib/cross-com-coordinator/coordinator.db`
(owned by `crosscom-coord`), removing its `coordinator.db-wal` and `coordinator.db-shm`. Check a
snapshot with `sqlite3 <file> 'PRAGMA integrity_check;'`, or run `crosscom-coordinator --db
<copy> status` on a copy. `scripts/backup-test.sh` exercises the script in temporary folders,
including a held SQLite lock and failure cleanup. On a Docker install, back up the volume holding
`crosscom.db` and the coordinator database the same way.

## Monitoring and alerts

`crosscom-coordinator --db /var/lib/cross-com-coordinator/coordinator.db status --json` prints
the same local admin status as `status`, as JSON for scripts. It reads the database directly
(there is no HTTP endpoint), includes every server and the signed releases, and always includes
counters that are zero:

- `rollout`: `stage`, `target`, `previous`, `stage_since`, `paused`, `pinned`, `rollback`, `note`.
- `summary`: `servers`, `fresh`, `stale`, `never_seen`, `link_flaps`, `links_down`,
  `updater_failures`.
- `servers[]`: `id`, `fresh`, `seen_seconds_ago` (null when never seen), `last_seen`, `version`,
  `auto_update`, `players`, `relay_ports`, `role`, `role_seen`, `region`, `pinned_ip`, `ports`,
  `enabled`, `protocol`, `link_flaps`, `link` (`up`, `protocol`, `flaps`, `at`, `fresh` or null)
  and `updater` (`state`, `version`, `at`, `cleared_at`, `failed` or null). `updater.failed` is
  true for a `failed` or `rolled-back` report an admin hasn't cleared with `retry`.
- `generated_at` and `fresh_seconds` (180): a member is fresh when its `last_seen` is within that
  many seconds.

`deploy/linux/alert.sh` runs minute by minute from `cross-com-alert.timer` and logs problems to
standard error and the journal, exiting 1 so `systemctl --failed` shows them. It checks:

- every member is fresh and its heartbeat is no more than `CROSSCOM_ALERT_STALE_SECONDS` old
  (default 90; a member not seen is also reported);
- no relay link has flaps above 0 or is down;
- no updater state is `failed`/`rolled-back` without an admin clearing it;
- `cross-com-backup.service` isn't failed, the newest snapshot is under 3 hours old, every
  timestamped snapshot has both databases, and the backup filesystem has at least
  `CROSSCOM_ALERT_DISK_MIN_MB` MiB free (default 512);
- neither `cross-com` nor `cross-com-coordinator` changed PID (or stopped) since the previous
  check: PIDs are remembered in `/run/cross-com-alert.state`; the first run only records them,
  and a manual restart also alerts once.

Install it beside the other scripts and enable its timer:

```sh
sudo install -m 700 deploy/linux/alert.sh /opt/cross-com/alert.sh
sudo install -m 644 deploy/linux/cross-com-alert.service \
  deploy/linux/cross-com-alert.timer deploy/linux/cross-com-alert@.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now cross-com-alert.timer
```

`cross-com-backup.service` has `OnFailure=cross-com-alert@%n.service`, so a failed backup also
runs the same check immediately with `--unit` naming it (reinstall the backup unit from this
release to pick that up). There is no built-in email or webhook: a systemd failure and the
journal are the default signals. Put `CROSSCOM_ALERT_HOOK=/path/to/program` in
`/etc/cross-com-alert.env` (the units read it when present) to have an executable program
receive the alert message on its standard input once; a wrapper can forward it to your
notifier. Other settings: `CROSSCOM_COORDINATOR` (the coordinator binary, default
`crosscom-coordinator`), `CROSSCOM_COORDINATOR_DB`, `CROSSCOM_BACKUP_ROOT`, and
`CROSSCOM_ALERT_STATUS_FILE` to read a synthetic or saved status JSON instead of asking the
coordinator. `scripts/alert-test.sh` exercises healthy and failing statuses, backups, disk space
and restarts with temporary files.

## Checking it works

`crosscom-testbot` signs in the way the game does and checks each step:

```sh
cargo run -p crosscom-testbot -- SERVER_ADDRESS NAME PASSWORD             # an account you made
cargo run -p crosscom-testbot -- SERVER_ADDRESS NEWNAME x --signup CODE    # a new identity's account
```

**Updates:** the Windows server looks for a newer release each time it starts, checks it against
the release key as the launcher does (the signature names the version, the file matches
`SHA256SUMS`), puts it in its own place and starts it with the same arguments. The old server waits 20
seconds to see that the new one stays up: if it stops (or doesn't start), the old exe is put
back, the server goes on as it was, and that release isn't tried again (a `.update-failed` file
beside the exe names it; a newer release is). The old exe stays beside the new one as `.old`
until the next ordinary start. It's on by default; `auto_update = false`
(`CROSSCOM_AUTO_UPDATE=false`) turns it off, and so does a build between releases. It never
updates while it runs, so nobody is dropped: restart it when you want the new release. The
server the launcher hosts is the launcher's own copy and doesn't look: it moves with the
launcher.

Two bots, or a bot and the game, test matchmaking: one runs with `--host 60`, the other with
`--join`. `--reach` checks what the client does about players' routers: the address echo on both
UDP ports, the router report and the reach packet (run it on the server's own machine, at
`127.0.0.1`: its reach packet goes to a socket it opens there).

## Upgrading

```sh
git pull
docker compose -f docker/compose.yaml up -d --build
```

Accounts and statistics stay in the volume.

## Updating itself

A server on Linux can move itself to each new release, checked against the release key. It stays
unprivileged: a small root service, the updater, does the installing, so a flaw in the server
can't have it run anything but a release the key signed.

1. Install the updater, from a checkout of the release you run (as root; the server is
   `/opt/cross-com/crosscom-server`, run by `cross-com.service`):
   ```sh
   sudo deploy/linux/install-updater.sh --config /etc/cross-com.toml
   ```
2. Set `auto_update = true` (`CROSSCOM_AUTO_UPDATE`), and `update_dir` to the server's own folder
   if that isn't where it runs from (`/var/lib/cross-com` there).
3. Ask for a release, or see how the last one went:
   ```sh
   sudo -u crosscom crosscom-server --config /etc/cross-com.toml update 0.2.0
   sudo -u crosscom crosscom-server --config /etc/cross-com.toml update
   ```

The server writes the release to `update-request`; the updater takes it, downloads that release
from GitHub, and checks `SHA256SUMS.sig` against the release key (the signature names the
version) and the program against `SHA256SUMS`. It keeps the running program in
`/opt/cross-com/previous/`, swaps in the new one, restarts the service and waits 90 seconds for
`/api/info` to say the new release. If it doesn't, the old program goes back and the release isn't
tried again for an hour. It never installs an older release than the one running, except the kept
copy for 14 days (`update 0.1.9 --rollback`), and never one below `/etc/cross-com/min-release`
(the release before the last update). `/api/info` shows `updates` with how the last one went.
`scripts/updater-test.sh` checks all of this against fake releases.

After a successful update it also writes `/etc/needrestart/conf.d/50-cross-com.conf` when that
directory exists (see "OS library upgrades" in [The relay](#the-relay)), so an unattended OS
library upgrade doesn't restart the server. The updater script itself is installed once by
`install-updater.sh`; re-run that from the new release to update the updater on a host.

### Being part of a network

A Linux server can join a network's coordinator, which then rolls each new signed release out to
the network's servers. A server is told to move when nobody is playing on it (or two hours into
the rollout, whatever); one whose updater failed or went back isn't told the same release again.
An admin can pause, halt or roll back (every server back to the release before). This needs the
updater above and `auto_update = true`; without them the server still reports in, and says it
wasn't able to.

```toml
coordinator = "https://coordinator.example"   # https only (or this machine): the server's secret goes there
coordinator_token = "…"                       # the network's join token, from its admin; needed once
server_id = "eu1"                             # 1-64 letters, digits, hyphens; from public_address if unset
```

(`CROSSCOM_COORDINATOR`, `CROSSCOM_COORDINATOR_TOKEN`, `CROSSCOM_SERVER_ID`.) The server joins as
it starts and keeps the secret it's given in `coordinator-credentials` beside its database, so the
token can come out of the settings afterwards. It reports its release, whether it takes updates,
how many players are on it and how its updater did, every 30 seconds. The coordinator only names
the release and when: the updater checks it against the release key, so a coordinator can't have
a server run anything unsigned. A Windows server isn't a member: it updates itself as it starts.

What a server is in the network (its role: `mm`, `relay` or `game`), its region, its relay ports,
whether matchmaking may use it, and the one address it may report from are set by the network's
admin on the coordinator, never by the server. A server pinned to an address is refused from any
other. A relay's ports in use count as players for updates: a relay node isn't told to update
while matches go through it, however long the rollout has run (and it checks again itself before
it asks its updater). Today `enabled`, `region` and `ports` on the coordinator are inventory
metadata it keeps and shows: changing them there does not rewrite the matchmaking server's
`[relay_nodes]` configuration. That file's node list (address, ports and link key) is what the
matchmaking server actually uses; keep the two in step by hand. `crosscom-coordinator status`
says so too.

In a network with relay nodes, the relay nodes get a new release first and the matchmaking server
gets it last. The matchmaking server is told only when every relay node that reports in and takes
updates runs the release, or has failed it. It waits for that for two hours at most. After four
hours it's told even with players on it. Each one still waits until it's empty. A node and the
server always share a relay link protocol in this order, as long as no release skips one (see
`docs/releasing.md`).

Each heartbeat also says what the server thinks it is and the relay link protocol it speaks. A
matchmaking server also says how it sees each relay node: up or down, on which protocol, and how
many times its link has gone down since the matchmaking server started (its flap count). The
coordinator only shows this; the admin's settings decide. `crosscom-coordinator status` lists
each member as up or down (silent for three minutes), with its role, region, release, players,
relay ports in use and how matchmaking sees it, including `flaps N` when the count is non-zero.

The token only ever makes a new member: an id that has joined is taken again only with that
server's own secret, however long it has been silent. A server that lost `coordinator-credentials`
says so in its log; the network's admin then runs `crosscom-coordinator reset-server ID`, which
kills the old secret and lets the next join with the token (put it back in the settings if it was
taken out) take the id, once. The admin does the same when a server's host may have been
compromised.

### Running a coordinator

Each release carries the coordinator for Linux x86_64, `crosscom-coordinator-linux-x86_64`,
signed with the rest. Download it with `SHA256SUMS` and `SHA256SUMS.sig`, check them with
`verify-release.sh` ([releasing.md](releasing.md#checking-a-download)), and install it. It isn't
a member of itself, so nothing updates it: a new release is put in the same way, then its service
restarted. It keeps everything in one SQLite file, and the admin's commands work on that file
(`crosscom-coordinator` with no command lists them).

```sh
crosscom-coordinator --db /var/lib/cross-com-coordinator/coordinator.db serve \
  --listen 127.0.0.1:8710 --trusted-proxies 127.0.0.1,::1
crosscom-coordinator --db /var/lib/cross-com-coordinator/coordinator.db join-token --new
```

It listens on loopback, for a reverse proxy on the same machine to give it HTTPS. Name that proxy
in `--trusted-proxies`, as for a server's `trusted_proxies`: the join limit, the log and pinned
addresses then go by the caller's address from `X-Forwarded-For`, which is believed from those
addresses only. A server on the same machine can reach it straight, at `http://127.0.0.1:8710`;
pin that one to `127.0.0.1`.

### Older clients

A server refuses launchers and game clients older than its own release (from 0.1.4: they say
their release as they sign in, and one that says nothing is older), so everyone playing on it runs
what it was made for. The player is told what to do:

- **An older launcher** signing in or signing up gets `426 Upgrade Required` and "This server needs
  Cross-Com 0.1.5 or newer, and this launcher is 0.1.4. Update the launcher…", which it shows. A
  current launcher reads the server's minimum from `/api/info` (`min_client`), says so on its Play
  page, and doesn't start a game the server would turn away.
- **An older game client** (the game started without the launcher, from Steam or Ubisoft Connect,
  with an old Cross-Com client in it) is refused as it signs in; the game only shows that it can't
  connect, and the server's log says why. Play in an up-to-date launcher updates the client.

Upgrading the server therefore means players update too: the launcher offers each release as it
comes out. To let older ones in while they do, set `min_client_version` (`CROSSCOM_MIN_CLIENT_VERSION`)
to the oldest release to let in, such as `0.1.4`, or `off` for any. Logs and router reports are
taken from any client, old or new.
