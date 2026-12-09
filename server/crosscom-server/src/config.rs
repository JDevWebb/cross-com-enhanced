//! The server's settings: `crosscom-server.toml`.

use std::net::IpAddr;
use std::net::Ipv4Addr;
use std::net::ToSocketAddrs;
use std::path::Path;
use std::path::PathBuf;

use serde::Deserialize;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// This server's address as players reach it: a host name or an IP address. The game is told
    /// to connect here.
    pub public_address: String,
    /// The address to listen on; all of the machine's by default.
    pub listen_ip: IpAddr,
    /// The online config service, over HTTP. The game always asks on port 80.
    pub http_port: u16,
    /// The sign-in (authentication) server, over UDP.
    pub auth_port: u16,
    /// The secure server, where the game's online services are, over UDP.
    pub secure_port: u16,
    /// The accounts database.
    pub database: PathBuf,
    /// `error`, `warning`, `info`, `debug` or `trace`.
    pub log_level: String,
    /// Whether players may make their own accounts over HTTP (`POST /accounts`, which the launcher
    /// uses). Off by default: accounts are made with `add-account`.
    pub signup: bool,
    /// A code players must give to sign up, if set; give it to the people you play with.
    pub signup_code: Option<String>,
    /// The news the game shows in its menus (see `news.rs` for the format); read at each sign-in,
    /// so edits need no restart. Without the file, a welcome.
    pub news: PathBuf,
    /// Reverse proxies in front of the HTTP side (such as Caddy, for HTTPS), by address or
    /// network (`172.31.80.0/24`). A request from one of them is taken to be from the client its
    /// `X-Forwarded-For` names, and passwords through it only over HTTPS (see `proxy.rs`). None by
    /// default: the headers are ignored.
    pub trusted_proxies: Vec<String>,
    /// Whether players' clients may send their logs (`POST /api/logs`, see `logs.rs`). On by
    /// default; they're only taken from addresses their account played from lately.
    pub accept_logs: bool,
    /// Where the logs are kept, in a folder a day.
    pub logs_dir: PathBuf,
    /// The most the logs may take in all, in MiB; past it the oldest go.
    pub logs_max_mb: u64,
    /// Days logs are kept.
    pub logs_keep_days: u32,
    /// HTTPS of the server's own on this port (http_port's own serves both), for a server with no proxy giving it HTTPS (one
    /// hosted from the launcher, at home): its own certificate, made once and kept beside the
    /// database, which players' launchers know by its fingerprint (the host's join code; see
    /// `tls.rs`). Off by default.
    pub https_port: Option<u16>,
    /// Gives each player on this machine, a LAN or a VPN the server's address there, whatever
    /// `public_address` is: for a server hosted from the launcher for its network and VPN. Off by
    /// default: a server in a container would give its container's own address.
    pub answer_as_reached: bool,
    /// The oldest Cross-Com release whose launcher and game client may sign in (`0.1.4`), or
    /// `off` for any; unset, this server's own release (see `clients.rs`).
    pub min_client_version: Option<String>,
    /// Whether players' games may trace which code of the game's AI library ends a lobby (the
    /// launcher passes this on at each Play, from `/api/info`). On by default; set to false to
    /// turn the trace off for every player of this server if it ever causes trouble.
    pub reason_trace: bool,
    /// UDP ports the relay forwards match traffic on, for players whose games can't reach each
    /// other (`"21032-21047"`), or `off`; unset, the 16 ports after `secure_port` (see `relay.rs`).
    /// Each player relayed at once takes one.
    pub relay_ports: Option<String>,
    /// Relays every player's matches, not only those of players whose routers need it: for
    /// players whose direct connections mostly fail. Off by default. Each player in Multiplayer
    /// then takes a relay port, and the server carries all their match traffic.
    pub relay_all: bool,
    /// Whether this server updates itself (see `self_update.rs`). On Linux, whether it may ask its
    /// root updater to move it to a newer release: off by default, it needs the updater installed
    /// (`deploy/linux`). On Windows, whether it looks for a newer release as it starts and
    /// installs it: on by default.
    pub auto_update: bool,
    /// The folder the update request is written in (the updater watches it); the server's own
    /// folder by default.
    pub update_dir: PathBuf,
    /// Where the updater leaves how an update went.
    pub update_status: PathBuf,
    /// The coordinator of the network this server is a member of (`https://…`), for rolling releases
    /// out to it (see `federation.rs`). Linux only; none by default.
    pub coordinator: Option<String>,
    /// The network's join token, to join the first time (not needed again).
    pub coordinator_token: Option<String>,
    /// This server's name in the network: 1-64 letters, digits and hyphens; from `public_address`
    /// when unset.
    pub server_id: Option<String>,
    /// What this server is: a full server (`server`, the default), or a relay node (`relay`) that
    /// only forwards match traffic between the players a matchmaking server introduces to it (see
    /// `relay_node.rs`), with no database, sign-in or HTTP.
    pub role: Role,
    /// A relay node's settings (`[relay_role]`); a full server ignores them.
    pub relay_role: RelayRole,
    /// The relay nodes this server, as the matchmaking server, tells whom to forward between
    /// (`[relay_nodes]`, see `relay_link.rs`). None by default; a relay node ignores them.
    pub relay_nodes: RelayNodes,
    /// Netcode behaviours the rig can switch one at a time (`[relay]`); all off by default.
    pub relay: RelayTuning,
    /// Session-handling behaviours the rig can switch one at a time (`[session]`).
    pub session: SessionTuning,
}

/// Relay behaviours that can each be turned off: `[relay]` (both on by default). A relay node
/// reads the same table from its own settings, so a node that carries pairs needs the same
/// switches as the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RelayTuning {
    /// Forward a player's packet at once when the other player's address is known from any
    /// earlier packet of its own, instead of dropping it until the other has sent to this port.
    pub forward_early: bool,
    /// Keep a player's relay port while it lives, give it the same one again if it signs in
    /// again within 35 s, and do not give a just-freed port to another player for 35 s.
    pub sticky_ports: bool,
    /// A pair homed on different nodes (each game announces the relay address of its own node and
    /// reconnects there when a match loads) is carried by the node of the player that is not the
    /// host, so the host finds the other's announced address answering (the address it was given
    /// is the one it dials). Off: the host's node, as before. Only the server reads it.
    pub conflict_follows_joiner: bool,
}

impl Default for RelayTuning {
    fn default() -> Self {
        Self { forward_early: true, sticky_ports: true, conflict_follows_joiner: false }
    }
}

/// Session behaviours that can each be turned off or changed: `[session]` (on by default; the
/// takeover threshold is 25 s).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SessionTuning {
    /// How many seconds a host's game must be silent (no packet of any kind, pings included)
    /// before a session member may take its session over. 25 by default; the game's own idle ping
    /// is every 10 s, so the old 8 could take a quiet healthy host's session.
    pub gone_after_secs: u64,
    /// Do not offer a session a search could join once its host marked it closed (see
    /// `closed_properties`) or a member was taken out of it a moment ago.
    pub hide_closed: bool,
    /// Session properties that mean "not taking joiners" when the host sets them, as `ID=VALUE`
    /// (`["117=1"]`). Empty by default: which property the game uses is not known to the server;
    /// with `hide_closed` it logs every property change of a session so it can be found.
    pub closed_properties: Vec<String>,
    /// A player whose pair is on a relay is given that pair's relay address and no other: no
    /// direct address, no address on its own network (unless both are behind one public address)
    /// and no relay address of another node. Without it a game is given every address a game
    /// registered and dials them all.
    pub trim_urls: bool,
}

impl Default for SessionTuning {
    fn default() -> Self {
        Self {
            gone_after_secs: 25,
            hide_closed: true,
            trim_urls: true,
            closed_properties: Vec::new(),
        }
    }
}

impl SessionTuning {
    /// `closed_properties` as (id, value) pairs.
    pub fn closed(&self) -> Result<Vec<(u32, u32)>, String> {
        self.closed_properties
            .iter()
            .map(|entry| {
                let bad = || format!("session.closed_properties is entries of ID=VALUE (numbers), not {entry:?}");
                let (id, value) = entry.split_once('=').ok_or_else(bad)?;
                Ok((id.trim().parse().map_err(|_| bad())?, value.trim().parse().map_err(|_| bad())?))
            })
            .collect()
    }
}

/// The relay nodes a matchmaking server serves: `[relay_nodes]`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RelayNodes {
    /// The UDP address and port the nodes' links come to (`0.0.0.0:21049`); unset, there's no
    /// link and no node.
    pub link: Option<String>,
    /// The nodes (`[[relay_nodes.nodes]]`).
    pub nodes: Vec<RelayNodeEntry>,
    /// The node for a player whose country no node takes: a node's id, or `local` (the server's
    /// own relay, the default).
    pub default: Option<String>,
    /// Players' homes by address, before their countries (`[[relay_nodes.homes]]`): for a
    /// network the registries place in another country than its players are.
    pub homes: Vec<RelayHome>,
    /// Testing aid: players put on a node whatever their country, friends or `relay_all`
    /// (`[[relay_nodes.force]]`), by account name or address.
    pub force: Vec<RelayForce>,
}

/// A home by address: `[[relay_nodes.homes]]`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RelayHome {
    /// An address or a network (`203.0.113.0/24`).
    pub address: String,
    /// A node's id, or `local`.
    pub node: String,
}

/// A player forced onto a node, for tests: `[[relay_nodes.force]]`, with one of `account` and
/// `address`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RelayForce {
    #[serde(default)]
    pub account: Option<String>,
    /// An address or a network.
    #[serde(default)]
    pub address: Option<String>,
    /// A node's id, or `local`.
    pub node: String,
}

/// One relay node, as the matchmaking server knows it.
#[derive(Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RelayNodeEntry {
    /// Its name on the link (its `relay_role.node_id`).
    pub id: String,
    /// Its public IP address: players reach its ports there, and its link comes from it.
    pub address: String,
    /// Its relay ports as players reach them (`"21032-21047"`); unset, those it says it has.
    #[serde(default)]
    pub ports: Option<String>,
    /// The link's key: a file of 32 bytes or 64 hex digits (relative paths in the folder of
    /// `database`), or the 64 hex digits themselves (`key`). One of the two.
    #[serde(default)]
    pub key_file: Option<PathBuf>,
    #[serde(default)]
    pub key: Option<String>,
    /// Where it is, for the log (`"Singapore"`).
    #[serde(default)]
    pub region: Option<String>,
    /// The countries whose players it's the home of, by ISO code (`["KR", "JP"]`).
    #[serde(default)]
    pub countries: Vec<String>,
    /// The registries whose countries it's the home of, unless another node names the country
    /// (`["apnic"]`; of `afrinic`, `apnic`, `arin`, `lacnic`, `ripencc`).
    #[serde(default)]
    pub registries: Vec<String>,
    /// Countries of its registries it isn't the home of (`["AU", "NZ"]`).
    #[serde(default)]
    pub except_countries: Vec<String>,
}

// Without the key.
impl std::fmt::Debug for RelayNodeEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RelayNodeEntry")
            .field("id", &self.id)
            .field("address", &self.address)
            .field("ports", &self.ports)
            .field("key_file", &self.key_file)
            .field("region", &self.region)
            .field("countries", &self.countries)
            .field("registries", &self.registries)
            .field("except_countries", &self.except_countries)
            .finish_non_exhaustive()
    }
}

/// What a server is (`role`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// Sign-in, the game's online services, the relay and the rest.
    #[default]
    Server,
    /// Only the relay's ports, for a matchmaking server that tells it whom to forward between.
    Relay,
}

/// A relay node's settings: `[relay_role]`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RelayRole {
    /// The matchmaking server's link port, as an IP address and port (`203.0.113.1:21049`): the
    /// node opens the link to it.
    pub mm_address: Option<String>,
    /// This node's name on the link, as the matchmaking server knows it: 1-32 letters, digits and
    /// hyphens; unset, `server_id`, else from `public_address`.
    pub node_id: Option<String>,
    /// The link's key: 32 random bytes (or 64 hex digits), the same as in the matchmaking server's
    /// entry for this node. A relative path is in the folder of `database`.
    pub key_file: PathBuf,
    /// The relay ports as players reach them, when a port mapping makes them differ from
    /// `relay_ports` (as many ports, in the same order); unset, `relay_ports`.
    pub ports: Option<String>,
    /// The most a port forwards a second: packets, and bytes.
    pub port_packets_per_second: u32,
    pub port_bytes_per_second: u32,
    /// The most the whole node forwards a second: packets, and bytes.
    pub node_packets_per_second: u32,
    pub node_bytes_per_second: u32,
    /// Whether a packet from an address no introduced player is seen at is taken for the one
    /// introduced player seen in the same /24 or relayed network (WARP). Off by default.
    pub nearby: bool,
    /// Where the node answers `GET /api/info` with its release and how busy it is, for the root
    /// updater's check that a new release came up: an address and port on this machine's loopback
    /// (`127.0.0.1:8091`). Unset, nowhere.
    pub info_address: Option<String>,
}

impl Default for RelayRole {
    fn default() -> Self {
        Self {
            mm_address: None,
            node_id: None,
            key_file: "relay-link.key".into(),
            ports: None,
            // A quarter of a full server's per port: a match is a few dozen packets a second,
            // with bursts as it loads.
            port_packets_per_second: 500,
            port_bytes_per_second: 1024 * 1024,
            // 20 Mbit/s for the node, on a machine it shares.
            node_packets_per_second: 5000,
            node_bytes_per_second: 2_500_000,
            nearby: false,
            info_address: None,
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            public_address: "127.0.0.1".into(),
            listen_ip: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            http_port: 80,
            auth_port: 21030,
            secure_port: 21031,
            database: "crosscom.db".into(),
            log_level: "info".into(),
            signup: false,
            signup_code: None,
            news: "news.toml".into(),
            trusted_proxies: Vec::new(),
            accept_logs: true,
            logs_dir: "logs".into(),
            logs_max_mb: 2048,
            logs_keep_days: 30,
            https_port: None,
            answer_as_reached: false,
            min_client_version: None,
            reason_trace: true,
            relay_ports: None,
            relay_all: false,
            // On Windows the server looks for a newer release as it starts (no root updater to
            // ask there); on Linux it needs the updater installed.
            auto_update: cfg!(windows),
            update_dir: ".".into(),
            update_status: crate::self_update::STATUS.into(),
            coordinator: None,
            coordinator_token: None,
            server_id: None,
            role: Role::Server,
            relay_role: RelayRole::default(),
            relay_nodes: RelayNodes::default(),
            relay: RelayTuning::default(),
            session: SessionTuning::default(),
        }
    }
}

impl Config {
    /// Reads the settings; a missing file gives the defaults.
    pub fn load(path: &Path) -> Result<Self, String> {
        match std::fs::read_to_string(path) {
            Ok(text) => toml::from_str(&text).map_err(|e| format!("{} isn't valid: {}", path.display(), e.message())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(format!("couldn't read {}: {e}", path.display())),
        }
    }

    /// The settings with any given in the environment instead, as a container is set up:
    /// `CROSSCOM_PUBLIC_ADDRESS`, `CROSSCOM_LOG_LEVEL`, `CROSSCOM_SIGNUP` (`true` or `false`) and
    /// `CROSSCOM_SIGNUP_CODE` and `CROSSCOM_TRUSTED_PROXIES` (separated by commas or spaces),
    /// `CROSSCOM_ACCEPT_LOGS` (`true` or `false`), `CROSSCOM_LOGS_MAX_MB` and
    /// `CROSSCOM_LOGS_KEEP_DAYS`, `CROSSCOM_HTTPS_PORT`, `CROSSCOM_MIN_CLIENT_VERSION`, `CROSSCOM_RELAY_PORTS`, `CROSSCOM_RELAY_ALL`, `CROSSCOM_AUTO_UPDATE`, `CROSSCOM_COORDINATOR`, `CROSSCOM_COORDINATOR_TOKEN`, `CROSSCOM_SERVER_ID`, `CROSSCOM_ROLE` (`server` or `relay`),
    /// `CROSSCOM_RELAY_MM_ADDRESS`, `CROSSCOM_RELAY_NODE_ID`, `CROSSCOM_RELAY_KEY_FILE`,
    /// `CROSSCOM_RELAY_LINK` (`relay_nodes.link`), `CROSSCOM_RELAY_FORCE` (more of
    /// `relay_nodes.force`, for tests: `ACCOUNT=NODE` or `ADDRESS=NODE`, separated by commas or
    /// spaces), and the netcode switches `CROSSCOM_RELAY_FORWARD_EARLY`, `CROSSCOM_RELAY_STICKY_PORTS`,
    /// `CROSSCOM_SESSION_GONE_AFTER_SECS`, `CROSSCOM_SESSION_HIDE_CLOSED` and
    /// `CROSSCOM_SESSION_CLOSED_PROPERTIES` (`ID=VALUE`, separated by commas or spaces). `var`
    /// looks one up.
    pub fn with_env(mut self, var: impl Fn(&str) -> Option<String>) -> Result<Self, String> {
        let var = |name: &str| var(name).filter(|v| !v.trim().is_empty());
        if let Some(address) = var("CROSSCOM_PUBLIC_ADDRESS") {
            self.public_address = address.trim().into();
        }
        if let Some(level) = var("CROSSCOM_LOG_LEVEL") {
            self.log_level = level.trim().into();
        }
        if let Some(signup) = var("CROSSCOM_SIGNUP") {
            self.signup = flag("CROSSCOM_SIGNUP", &signup)?;
        }
        if let Some(accept) = var("CROSSCOM_ACCEPT_LOGS") {
            self.accept_logs = flag("CROSSCOM_ACCEPT_LOGS", &accept)?;
        }
        if let Some(mb) = var("CROSSCOM_LOGS_MAX_MB") {
            self.logs_max_mb = mb.trim().parse().map_err(|_| format!("CROSSCOM_LOGS_MAX_MB is a number of MiB, not {mb:?}"))?;
        }
        if let Some(days) = var("CROSSCOM_LOGS_KEEP_DAYS") {
            self.logs_keep_days = days.trim().parse().map_err(|_| format!("CROSSCOM_LOGS_KEEP_DAYS is a number of days, not {days:?}"))?;
        }
        if let Some(code) = var("CROSSCOM_SIGNUP_CODE") {
            self.signup_code = Some(code);
        }
        if let Some(port) = var("CROSSCOM_HTTPS_PORT") {
            self.https_port = Some(port.trim().parse().map_err(|_| format!("CROSSCOM_HTTPS_PORT is a port, not {port:?}"))?);
        }
        if let Some(version) = var("CROSSCOM_MIN_CLIENT_VERSION") {
            self.min_client_version = Some(version.trim().into());
        }
        if let Some(ports) = var("CROSSCOM_RELAY_PORTS") {
            self.relay_ports = Some(ports.trim().into());
        }
        if let Some(url) = var("CROSSCOM_COORDINATOR") {
            self.coordinator = Some(url.trim().into());
        }
        if let Some(token) = var("CROSSCOM_COORDINATOR_TOKEN") {
            self.coordinator_token = Some(token.trim().into());
        }
        if let Some(id) = var("CROSSCOM_SERVER_ID") {
            self.server_id = Some(id.trim().into());
        }
        if let Some(auto) = var("CROSSCOM_AUTO_UPDATE") {
            self.auto_update = flag("CROSSCOM_AUTO_UPDATE", &auto)?;
        }
        if let Some(all) = var("CROSSCOM_RELAY_ALL") {
            self.relay_all = flag("CROSSCOM_RELAY_ALL", &all)?;
        }
        if let Some(v) = var("CROSSCOM_RELAY_FORWARD_EARLY") {
            self.relay.forward_early = flag("CROSSCOM_RELAY_FORWARD_EARLY", &v)?;
        }
        if let Some(v) = var("CROSSCOM_RELAY_CONFLICT_FOLLOWS_JOINER") {
            self.relay.conflict_follows_joiner = flag("CROSSCOM_RELAY_CONFLICT_FOLLOWS_JOINER", &v)?;
        }
        if let Some(v) = var("CROSSCOM_RELAY_STICKY_PORTS") {
            self.relay.sticky_ports = flag("CROSSCOM_RELAY_STICKY_PORTS", &v)?;
        }
        if let Some(v) = var("CROSSCOM_SESSION_GONE_AFTER_SECS") {
            self.session.gone_after_secs = v
                .trim()
                .parse()
                .map_err(|_| format!("CROSSCOM_SESSION_GONE_AFTER_SECS is a number of seconds, not {v:?}"))?;
        }
        if let Some(v) = var("CROSSCOM_SESSION_TRIM_URLS") {
            self.session.trim_urls = flag("CROSSCOM_SESSION_TRIM_URLS", &v)?;
        }
        if let Some(v) = var("CROSSCOM_SESSION_HIDE_CLOSED") {
            self.session.hide_closed = flag("CROSSCOM_SESSION_HIDE_CLOSED", &v)?;
        }
        if let Some(v) = var("CROSSCOM_SESSION_CLOSED_PROPERTIES") {
            self.session.closed_properties = v.split([',', ' ']).filter(|e| !e.is_empty()).map(str::to_owned).collect();
        }
        if let Some(role) = var("CROSSCOM_ROLE") {
            self.role = match role.trim() {
                "server" => Role::Server,
                "relay" => Role::Relay,
                other => return Err(format!("CROSSCOM_ROLE is server or relay, not {other:?}")),
            };
        }
        if let Some(address) = var("CROSSCOM_RELAY_MM_ADDRESS") {
            self.relay_role.mm_address = Some(address.trim().into());
        }
        if let Some(id) = var("CROSSCOM_RELAY_NODE_ID") {
            self.relay_role.node_id = Some(id.trim().into());
        }
        if let Some(file) = var("CROSSCOM_RELAY_KEY_FILE") {
            self.relay_role.key_file = file.trim().into();
        }
        if let Some(address) = var("CROSSCOM_RELAY_INFO_ADDRESS") {
            self.relay_role.info_address = Some(address.trim().into());
        }
        if let Some(link) = var("CROSSCOM_RELAY_LINK") {
            self.relay_nodes.link = Some(link.trim().into());
        }
        if let Some(force) = var("CROSSCOM_RELAY_FORCE") {
            for entry in force.split([',', ' ']).filter(|e| !e.is_empty()) {
                let (who, node) = entry
                    .split_once('=')
                    .ok_or_else(|| format!("CROSSCOM_RELAY_FORCE is entries of ACCOUNT=NODE or ADDRESS=NODE, not {entry:?}"))?;
                let address = who.parse::<crate::proxy::Network>().is_ok();
                self.relay_nodes.force.push(RelayForce {
                    account: (!address).then(|| who.to_owned()),
                    address: address.then(|| who.to_owned()),
                    node: node.to_owned(),
                });
            }
        }
        if let Some(proxies) = var("CROSSCOM_TRUSTED_PROXIES") {
            self.trusted_proxies = proxies.split([',', ' ']).filter(|p| !p.is_empty()).map(str::to_owned).collect();
        }
        self.check()?;
        Ok(self)
    }

    /// The logs' settings.
    pub fn logs(&self) -> crate::logs::Settings {
        crate::logs::Settings {
            accept: self.accept_logs,
            dir: self.logs_dir.clone(),
            max_bytes: self.logs_max_mb.saturating_mul(1024 * 1024),
            keep_days: self.logs_keep_days,
        }
    }

    /// The proxies in `trusted_proxies`, and the server's own HTTPS when it has it
    /// (`tls::FRONT`).
    pub fn trusted_proxies(&self) -> Result<crate::proxy::Trusted, String> {
        let mut proxies = self.trusted_proxies.clone();
        if self.https_port.is_some() {
            proxies.push(crate::tls::FRONT.to_string());
        }
        crate::proxy::Trusted::parse(&proxies)
    }

    /// Where the server's own HTTPS certificate and its key are kept: beside the database.
    pub fn tls_files(&self) -> (PathBuf, PathBuf) {
        let dir = self.database.parent().unwrap_or_else(|| Path::new(""));
        (dir.join("https-certificate.der"), dir.join("https-key.der"))
    }

    /// The folder the server keeps its files in: that of `database`.
    pub fn data_dir(&self) -> &Path {
        self.database.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."))
    }

    /// Refuses a sign-up code short enough to guess, and proxies that aren't addresses; in relay
    /// role, settings a relay node can't run with (see `relay_node::settings`); else relay nodes
    /// it can't serve (see `relay_link::settings`).
    fn check(&self) -> Result<(), String> {
        if self.role == Role::Relay {
            crate::relay_node::settings(self)?;
        } else {
            crate::relay_link::settings(self)?;
        }
        self.trusted_proxies()?;
        self.min_client()?;
        self.session.closed()?;
        if !(1..=3600).contains(&self.session.gone_after_secs) {
            return Err("session.gone_after_secs is between 1 and 3600 seconds".into());
        }
        crate::federation::settings(self)?;
        let relay = self.relay_ports()?;
        if [self.auth_port, self.secure_port].iter().any(|p| relay.contains(p)) {
            return Err("relay_ports can't include auth_port or secure_port".into());
        }
        if self.https_port.is_some() && !(self.listen_ip.is_unspecified() || self.listen_ip.is_loopback()) {
            return Err("https_port needs listen_ip to be all addresses (0.0.0.0) or this machine's: the server's HTTPS passes requests to its HTTP side on 127.0.0.1".into());
        }
        if self.https_port == Some(0) {
            return Err("https_port is a port, not 0 (the same as http_port serves both there)".into());
        }
        match &self.signup_code {
            Some(code) if !code.is_empty() && code.chars().count() < crate::signup::MIN_CODE_LEN => Err(format!(
                "signup_code is too short to keep strangers out: use at least {} random characters",
                crate::signup::MIN_CODE_LEN
            )),
            _ => Ok(()),
        }
    }

    /// The oldest client release let in (`min_client_version`), or none.
    pub fn min_client(&self) -> Result<Option<[u32; 3]>, String> {
        crate::clients::minimum_from(self.min_client_version.as_deref())
    }

    /// The relay's ports (`relay_ports`), none when it's off.
    pub fn relay_ports(&self) -> Result<Vec<u16>, String> {
        crate::relay::ports_from(self.relay_ports.as_deref(), self.secure_port)
    }

    /// The public address as an IP address, looking the name up if it is one. Station URLs need an
    /// address, not a name.
    pub fn public_ip(&self) -> Result<IpAddr, String> {
        if let Ok(ip) = self.public_address.parse() {
            return Ok(ip);
        }
        (self.public_address.as_str(), 0)
            .to_socket_addrs()
            .map_err(|e| format!("couldn't look up {}: {e}", self.public_address))?
            .map(|a| a.ip())
            .find(IpAddr::is_ipv4)
            .ok_or_else(|| format!("{} has no IPv4 address", self.public_address))
    }
}

/// A `true` or `false` setting from the environment.
fn flag(name: &str, value: &str) -> Result<bool, String> {
    match value.trim() {
        "true" | "1" | "yes" => Ok(true),
        "false" | "0" | "no" => Ok(false),
        other => Err(format!("{name} is true or false, not {other:?}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_fill_in_what_is_missing() {
        let config: Config = toml::from_str("public_address = \"203.0.113.7\"").unwrap();
        assert_eq!(config.public_ip().unwrap(), "203.0.113.7".parse::<IpAddr>().unwrap());
        assert_eq!(config.auth_port, 21030);
        assert_eq!(config.http_port, 80);
    }

    #[test]
    fn the_netcode_switches_are_on_by_default_and_set_by_file_or_environment() {
        let config = Config::default();
        assert!(config.relay.forward_early && config.relay.sticky_ports && !config.relay.conflict_follows_joiner && config.session.hide_closed && config.session.trim_urls);
        assert_eq!(config.session.gone_after_secs, 25);
        let config: Config = toml::from_str("[relay]\nconflict_follows_joiner = true\n").unwrap();
        assert!(config.relay.conflict_follows_joiner && config.relay.forward_early);
        let config: Config = toml::from_str("[relay]\nforward_early = false\n[session]\ngone_after_secs = 8\nclosed_properties = [\"117=1\"]").unwrap();
        assert!(!config.relay.forward_early && config.relay.sticky_ports);
        assert_eq!(config.session.gone_after_secs, 8);
        assert_eq!(config.session.closed().unwrap(), vec![(117, 1)]);
        assert!(toml::from_str::<Config>("[relay]\nforward_earlier = true").is_err(), "unknown settings are refused");
        let env = |name: &str| match name {
            "CROSSCOM_RELAY_STICKY_PORTS" => Some("false".to_string()),
            "CROSSCOM_SESSION_GONE_AFTER_SECS" => Some("12".to_string()),
            "CROSSCOM_SESSION_CLOSED_PROPERTIES" => Some("5=1, 6=2".to_string()),
            _ => None,
        };
        let config = Config::default().with_env(env).unwrap();
        assert!(!config.relay.sticky_ports);
        assert_eq!(config.session.gone_after_secs, 12);
        assert_eq!(config.session.closed().unwrap(), vec![(5, 1), (6, 2)]);
        assert!(Config::default().with_env(|n| (n == "CROSSCOM_SESSION_CLOSED_PROPERTIES").then(|| "x".into())).is_err());
        assert!(Config::default().with_env(|n| (n == "CROSSCOM_SESSION_GONE_AFTER_SECS").then(|| "0".into())).is_err());
    }

    #[test]
    fn the_environment_overrides_the_file() {
        let env = |name: &str| match name {
            "CROSSCOM_PUBLIC_ADDRESS" => Some(" 198.51.100.4 ".to_string()),
            "CROSSCOM_SIGNUP" => Some("true".to_string()),
            "CROSSCOM_SIGNUP_CODE" => Some("ghosts-in-the-machine".to_string()),
            "CROSSCOM_LOG_LEVEL" => Some(String::new()),
            _ => None,
        };
        let config = Config::default().with_env(env).unwrap();
        assert_eq!(config.public_address, "198.51.100.4");
        assert!(config.signup);
        assert_eq!(config.signup_code.as_deref(), Some("ghosts-in-the-machine"));
        assert!(Config::default().with_env(|n| (n == "CROSSCOM_SIGNUP_CODE").then(|| "ghosts".into())).is_err(), "too short");
        assert_eq!(config.log_level, "info", "empty values are ignored");
        assert!(Config::default().with_env(|n| (n == "CROSSCOM_SIGNUP").then(|| "maybe".into())).is_err());
        assert!(!Config::default().signup, "off by default");
    }

    #[test]
    fn trusted_proxies_from_the_file_or_the_environment() {
        let config: Config = toml::from_str("trusted_proxies = [\"172.31.80.10\", \"fd00::/8\"]").unwrap();
        let trusted = config.trusted_proxies().unwrap();
        assert!(trusted.trusts("172.31.80.10".parse().unwrap()));
        assert!(trusted.trusts("fd00::1".parse().unwrap()));
        assert!(!trusted.trusts("172.31.80.11".parse().unwrap()));
        let config = Config::default()
            .with_env(|n| (n == "CROSSCOM_TRUSTED_PROXIES").then(|| "172.31.80.10, 10.0.0.0/8".into()))
            .unwrap();
        assert_eq!(config.trusted_proxies, ["172.31.80.10", "10.0.0.0/8"]);
        assert!(Config::default().with_env(|n| (n == "CROSSCOM_TRUSTED_PROXIES").then(|| "caddy".into())).is_err());
        assert_eq!(Config::default().trusted_proxies().unwrap(), crate::proxy::Trusted::default(), "none by default");
    }

    #[test]
    fn logs_are_taken_unless_turned_off() {
        let config = Config::default();
        assert!(config.accept_logs);
        assert_eq!(config.logs().max_bytes, 2048 * 1024 * 1024);
        assert_eq!(config.logs().dir, PathBuf::from("logs"));
        let env = |name: &str| match name {
            "CROSSCOM_ACCEPT_LOGS" => Some("false".to_string()),
            "CROSSCOM_LOGS_MAX_MB" => Some("100".to_string()),
            "CROSSCOM_LOGS_KEEP_DAYS" => Some("7".to_string()),
            _ => None,
        };
        let config = Config::default().with_env(env).unwrap();
        assert!(!config.accept_logs);
        assert_eq!((config.logs_max_mb, config.logs_keep_days), (100, 7));
        assert!(Config::default().with_env(|n| (n == "CROSSCOM_LOGS_MAX_MB").then(|| "lots".into())).is_err());
        let config: Config = toml::from_str("accept_logs = false\nlogs_dir = \"/var/crosscom/logs\"").unwrap();
        assert!(!config.logs().accept);
    }

    #[test]
    fn refuses_unknown_settings() {
        assert!(toml::from_str::<Config>("auth_prot = 1").is_err());
        assert!(toml::from_str::<Config>("[relay_role]\nmm = \"198.51.100.1:21049\"").is_err());
    }

    #[test]
    fn a_full_server_by_default_and_a_relay_node_when_asked() {
        assert_eq!(Config::default().role, Role::Server);
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("relay-link.key"), [7u8; 32]).unwrap();
        let text = format!(
            "role = \"relay\"\npublic_address = \"203.0.113.10\"\ndatabase = {:?}\n[relay_role]\nmm_address = \"198.51.100.1:21049\"\n",
            dir.path().join("crosscom.db").to_str().unwrap()
        );
        let config: Config = toml::from_str(&text).unwrap();
        assert_eq!(config.role, Role::Relay);
        let config = config.with_env(|_| None).unwrap();
        assert_eq!(config.relay_role.port_packets_per_second, 500, "lower than a full server's by default");

        // Each of these keeps a relay node from starting.
        let refused = |change: &dyn Fn(&mut Config)| {
            let mut c = config.clone();
            change(&mut c);
            c.with_env(|_| None).is_err()
        };
        assert!(refused(&|c| c.relay_role.mm_address = None), "no matchmaking server");
        assert!(refused(&|c| c.relay_role.mm_address = Some("mm.example:21049".into())), "a name, not an address");
        assert!(refused(&|c| c.relay_role.mm_address = Some("198.51.100.1".into())), "no port");
        assert!(refused(&|c| c.public_address = "relay.example".into()), "a name, not an address");
        assert!(refused(&|c| c.relay_role.key_file = "missing.key".into()), "no key");
        assert!(refused(&|c| c.relay_ports = Some("off".into())), "no ports");
        assert!(refused(&|c| c.relay_role.ports = Some("30000-30001".into())), "advertised ports of another count");
        assert!(refused(&|c| c.relay_role.node_id = Some("a-name-far-too-long-for-the-relay-link".into())));
        assert!(refused(&|c| c.relay_role.port_packets_per_second = 0));
        assert!(refused(&|c| c.relay_role.port_bytes_per_second = 64 * 1024 * 1024), "above a full server's");
        assert!(refused(&|c| c.relay_role.node_bytes_per_second = 0));
        assert!(refused(&|c| c.relay_role.info_address = Some("0.0.0.0:8091".into())), "only on loopback");
        assert!(refused(&|c| c.relay_role.info_address = Some("localhost:8091".into())), "an address, not a name");
        let mut info = config.clone();
        info.relay_role.info_address = Some("127.0.0.1:8091".into());
        assert!(info.with_env(|_| None).is_ok());

        // From the environment, as a container is set up.
        let key = dir.path().join("relay-link.key");
        let env = |name: &str| match name {
            "CROSSCOM_ROLE" => Some("relay".to_string()),
            "CROSSCOM_PUBLIC_ADDRESS" => Some("203.0.113.10".to_string()),
            "CROSSCOM_RELAY_MM_ADDRESS" => Some("198.51.100.1:21049".to_string()),
            "CROSSCOM_RELAY_NODE_ID" => Some("seoul".to_string()),
            "CROSSCOM_RELAY_KEY_FILE" => Some(key.to_str().unwrap().to_string()),
            _ => None,
        };
        let config = Config::default().with_env(env).unwrap();
        assert_eq!((config.role, config.relay_role.node_id.as_deref()), (Role::Relay, Some("seoul")));
        assert!(Config::default().with_env(|n| (n == "CROSSCOM_ROLE").then(|| "proxy".into())).is_err());
    }
}
