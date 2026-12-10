//! A relay node: the server in `role = "relay"`, which only forwards match traffic, for the
//! players a matchmaking server (MM) introduces to it.
//!
//! It opens the relay's ports, with the same rules as the server's own relay (`relay/state.rs`),
//! and a link to MM (`link.rs`), which it opens itself: no database, sign-in, HTTP or game
//! services. MM tells it who owns each port and who may send there (`Own`, `Peer` and the
//! rest), and it reports back what it sees: its activity every few seconds (which also keeps the
//! link open through firewalls), the first packet forwarded between two players (`Relayed`), a
//! reassignment it refused (`Nak`) and a packet it matched after it came (`Adopted`).
//!
//! - **A port's `gen`** goes with every op that changes it: an op older than the port's current
//!   one is ignored, so a late op never undoes a newer one. A `Peer` newer than any `Own` of its
//!   port (the `Own` was lost and is being resent) is kept until that `Own` comes.
//! - **`Nak`:** MM reassigns a port it thinks has been quiet past `OWNER_IDLE`, by the node's last
//!   report. If the node has seen its player's traffic since, it keeps the player and refuses.
//! - **Pending sources:** a packet that comes before its sender's introduction (the push lost the
//!   race against the game) is dropped, but its address is remembered for [`ADOPT_WITHIN`]; when
//!   the introduction comes, a remembered address at the introduced player's IP becomes its
//!   address at the port, so the other way forwards at once.
//! - **Restarts:** the node's epoch (from `link::next_epoch`) is kept beside the link's key, so it
//!   always rises. A restarted node starts empty and says hello; MM answers with a `Snapshot` of
//!   its table. When MM restarts (a new MM epoch), the node forgets its table: MM's new table
//!   comes as a `Snapshot`, and its gens start again.
//! - **Limits:** each port, and the node as a whole, forward only so many packets and bytes a
//!   second (`[relay_role]`), lower than a full server's by default: a node shares its machine.
//! - **Busy or not:** a port is in use while a match goes through it ([`IN_USE_FOR`] since its
//!   last forwarded packet), and a player is relayed while its port forwarded within
//!   [`RELAYED_FOR`]. The node reports both to the network's coordinator (`federation.rs`), which
//!   never has it update while a port is in use, and answers `GET /api/info` with them and its
//!   release on a loopback address (`relay_role.info_address`), for the root updater.
//! - **Link protocol:** the node and MM link while the link protocols they speak meet
//!   (`link.rs`); with none in common, both log why, and MM keeps the node's players on its own
//!   relay.

// The same file as the server's own relay's `relay::state`, compiled again here, as that module
// is private to `relay`; the half of it only a full server uses (ports it gives out itself,
// hellos) is unused.
#[path = "relay/state.rs"]
#[allow(dead_code, clippy::duplicate_mod)]
mod state;

use std::collections::VecDeque;
use std::net::IpAddr;
use std::net::SocketAddr;
use std::net::UdpSocket;
use std::path::Path;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::sync::Mutex;
use std::thread::JoinHandle;
use std::time::Duration;
use std::time::Instant;
use std::time::SystemTime;

use slog::debug;
use slog::info;
use slog::warn;
use slog::Logger;

use self::state::hello_tag;
use self::state::relayed_network;
use self::state::Owner;
use self::state::Route;
use self::state::State;
use self::state::Why;
use self::state::OWNER_IDLE;
use self::state::PEER_HOLDS;
use crate::config::Config;
use crate::link;
use crate::link::Drops;
use crate::link::Link;
use crate::link::Op;
use crate::link::PortActivity;
use crate::link::PortGens;
use crate::link::Side;
use crate::link::SnapOwner;
use crate::link::SnapshotParts;
use crate::link::Totals;

/// How long a packet from an unknown address is remembered, for its sender's introduction.
pub const ADOPT_WITHIN: Duration = Duration::from_secs(3);
/// The most addresses remembered that way per port.
const PENDING_PER_PORT: usize = 8;
/// How often the node reports its activity (which also keeps the link open).
const ACTIVITY_EVERY: Duration = Duration::from_secs(5);
/// How long MM may say nothing before the node says hello again, every [`ACTIVITY_EVERY`].
const MM_QUIET: Duration = Duration::from_secs(15);
/// Ports per `Activity` op, so each fits a datagram with the widest numbers.
const PORTS_PER_ACTIVITY: usize = 3;
/// How long a socket waits for a packet before looking whether the node is stopping.
const WAKE_EVERY: Duration = Duration::from_millis(250);
/// The largest packet forwarded: any UDP datagram.
const MAX_PACKET: usize = 65_507;
/// A port's thread needs little: its buffer is on the heap.
const PORT_STACK: usize = 256 * 1024;
/// The node's epoch file, beside the key.
const EPOCH_FILE: &str = "relay-link.epoch";
/// A port is in use this long after a packet of a match went through it.
pub const IN_USE_FOR: Duration = Duration::from_secs(120);
/// A player is relayed this long after its port last forwarded.
pub const RELAYED_FOR: Duration = Duration::from_secs(60);
/// How long a request to `/api/info` may take to come in.
const INFO_WAIT: Duration = Duration::from_secs(2);

/// What a relay node runs with, from the settings (see `Config::relay_role`).
pub struct Settings {
    pub node_id: String,
    pub mm: SocketAddr,
    key: [u8; link::KEY_LEN],
    pub key_file: PathBuf,
    pub epoch_file: PathBuf,
    pub public_ip: IpAddr,
    pub listen: IpAddr,
    /// The ports opened, and the same ports as players reach them (what MM's ops name).
    pub listen_ports: Vec<u16>,
    pub ports: Vec<u16>,
    pub limits: Limits,
    pub nearby: bool,
    /// The link protocols spoken, oldest and newest: this build's (`link::OLDEST_PROTOCOL` to
    /// `link::PROTOCOL`), or another release's in tests.
    pub protocols: (u16, u16),
    /// Where `/api/info` is answered (loopback only), if anywhere.
    pub info: Option<SocketAddr>,
}

#[cfg(test)]
impl Settings {
    /// A node on this machine's loopback, for tests of the link from both ends.
    pub fn loopback(node_id: &str, mm: SocketAddr, key: [u8; link::KEY_LEN], dir: &Path, ports: Vec<u16>) -> Settings {
        let local = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);
        Settings {
            node_id: node_id.into(),
            mm,
            key,
            key_file: dir.join("relay-link.key"),
            epoch_file: dir.join(EPOCH_FILE),
            public_ip: local,
            listen: local,
            listen_ports: ports.clone(),
            ports,
            limits: Limits {
                port_packets: 500,
                port_bytes: 1024 * 1024,
                node_packets: 5000,
                node_bytes: 2_500_000,
            },
            nearby: false,
            protocols: (link::OLDEST_PROTOCOL, link::PROTOCOL),
            info: None,
        }
    }
}

/// How much a port, and the node, forward a second.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub port_packets: u32,
    pub port_bytes: u32,
    pub node_packets: u32,
    pub node_bytes: u32,
}

/// A relay node's settings, checked: `None` of them may be missing or wrong for it to start.
///
/// # Errors
/// What's wrong, for the operator.
pub fn settings(config: &Config) -> Result<Settings, String> {
    let role = &config.relay_role;
    let mm: SocketAddr = role
        .mm_address
        .as_deref()
        .ok_or("a relay node needs relay_role.mm_address: the matchmaking server's link address and port")?
        .trim()
        .parse()
        .map_err(|_| "relay_role.mm_address is an IP address and port, such as 203.0.113.1:21049")?;
    if mm.port() == 0 || mm.ip().is_unspecified() {
        return Err("relay_role.mm_address is an IP address and port, such as 203.0.113.1:21049".into());
    }
    let public_ip: IpAddr = config
        .public_address
        .trim()
        .parse()
        .map_err(|_| "a relay node's public_address is its public IP address, not a name")?;
    let node_id = role
        .node_id
        .clone()
        .or_else(|| config.server_id.clone())
        .unwrap_or_else(|| crate::federation::default_id(&config.public_address));
    if !crate::federation::id_ok(&node_id) || node_id.len() > link::MAX_NODE_ID {
        return Err(format!("relay_role.node_id {node_id:?} must be 1-{} letters, digits and hyphens", link::MAX_NODE_ID));
    }
    let listen_ports = config.relay_ports()?;
    if listen_ports.is_empty() {
        return Err("a relay node needs relay_ports".into());
    }
    let ports = match role.ports.as_deref() {
        Some(ports) => crate::relay::ports_from(Some(ports), config.secure_port).map_err(|e| format!("relay_role.ports: {e}"))?,
        None => listen_ports.clone(),
    };
    if ports.len() != listen_ports.len() {
        return Err(format!(
            "relay_role.ports has {} ports and relay_ports {}: as many, in the same order",
            ports.len(),
            listen_ports.len()
        ));
    }
    let limits = Limits {
        port_packets: role.port_packets_per_second,
        port_bytes: role.port_bytes_per_second,
        node_packets: role.node_packets_per_second,
        node_bytes: role.node_bytes_per_second,
    };
    if !(1..=state::PACKETS_PER_SECOND).contains(&limits.port_packets) || !(1..=state::BYTES_PER_SECOND).contains(&limits.port_bytes) {
        return Err(format!(
            "relay_role.port_packets_per_second and port_bytes_per_second are from 1 to a full server's {} and {}",
            state::PACKETS_PER_SECOND,
            state::BYTES_PER_SECOND
        ));
    }
    if limits.node_packets == 0 || limits.node_bytes == 0 {
        return Err("relay_role.node_packets_per_second and node_bytes_per_second are above 0".into());
    }
    let info = match role.info_address.as_deref().map(str::trim).filter(|a| !a.is_empty()) {
        None => None,
        Some(address) => {
            let how = "relay_role.info_address is an address and port on this machine's loopback, such as 127.0.0.1:8091";
            let address: SocketAddr = address.parse().map_err(|_| how)?;
            if !address.ip().is_loopback() || address.port() == 0 {
                return Err(how.into());
            }
            Some(address)
        }
    };
    let dir = config.data_dir();
    let key_file = dir.join(&role.key_file);
    let key = read_key(&key_file)?;
    let epoch_file = key_file.parent().unwrap_or(dir).join(EPOCH_FILE);
    Ok(Settings {
        node_id,
        mm,
        key,
        key_file,
        epoch_file,
        public_ip,
        listen: config.listen_ip,
        listen_ports,
        ports,
        limits,
        nearby: role.nearby,
        protocols: (link::OLDEST_PROTOCOL, link::PROTOCOL),
        info,
    })
}

/// The link's key from its file: 32 bytes, or 64 hex digits.
pub(crate) fn read_key(path: &Path) -> Result<[u8; link::KEY_LEN], String> {
    let how = "make one with: head -c 32 /dev/urandom > relay-link.key && chmod 600 relay-link.key, and give MM the same";
    let bytes = std::fs::read(path).map_err(|e| format!("couldn't read the relay link's key {}: {e} ({how})", path.display()))?;
    key_from(&bytes).ok_or_else(|| format!("{} isn't a key: 32 bytes or 64 hex digits ({how})", path.display()))
}

/// A link key: 32 bytes, or 64 hex digits (spaces and line ends around them are ignored).
pub(crate) fn key_from(bytes: &[u8]) -> Option<[u8; link::KEY_LEN]> {
    if let Ok(key) = <[u8; link::KEY_LEN]>::try_from(bytes) {
        return Some(key);
    }
    let hex = std::str::from_utf8(bytes).ok()?.trim();
    if hex.len() != 2 * link::KEY_LEN || !hex.is_ascii() {
        return None;
    }
    let mut key = [0; link::KEY_LEN];
    for (i, byte) in key.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(key)
}

/// A boot epoch for one end of the link: above the last one used (kept in `path`), which it then
/// keeps.
pub(crate) fn boot_epoch(path: &Path) -> Result<u64, String> {
    let last = std::fs::read_to_string(path).ok().and_then(|s| s.trim().parse().ok()).unwrap_or(0);
    let now_ms = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
    let epoch = link::next_epoch(now_ms, last);
    let temporary = path.with_extension("epoch.new");
    std::fs::write(&temporary, epoch.to_string())
        .and_then(|()| std::fs::rename(&temporary, path))
        .map_err(|e| format!("couldn't keep the relay link's epoch in {}: {e}", path.display()))?;
    Ok(epoch)
}

/// Link protocols `oldest` to `newest`, for the log: `2` or `2-3`.
pub(crate) fn span(oldest: u16, newest: u16) -> String {
    if oldest == newest {
        oldest.to_string()
    } else {
        format!("{oldest}-{newest}")
    }
}

/// So many packets and bytes a second.
#[derive(Debug, Default)]
struct Meter {
    second: Option<Instant>,
    packets: u32,
    bytes: u64,
}

impl Meter {
    fn allow(&mut self, now: Instant, len: usize, packets: u32, bytes: u32) -> bool {
        if self.second.is_none_or(|s| now.saturating_duration_since(s) >= Duration::from_secs(1)) {
            *self = Meter {
                second: Some(now),
                ..Meter::default()
            };
        }
        self.packets = self.packets.saturating_add(1);
        self.bytes = self.bytes.saturating_add(len as u64);
        self.packets <= packets && self.bytes <= u64::from(bytes)
    }
}

/// A `Peer` waiting for its port's `Own`.
#[derive(Debug, Clone, Copy)]
struct EarlyPeer {
    pid: u32,
    seen: IpAddr,
    hold_s: u32,
}

/// What the node knows of a port besides its state.
#[derive(Debug, Default)]
struct Port {
    /// When its player was given it, and when a packet from one of its peers last came.
    owned_at: Option<Instant>,
    traffic_at: Option<Instant>,
    /// Packets from addresses nobody introduced, lately (see [`ADOPT_WITHIN`]).
    pending: VecDeque<(SocketAddr, Instant)>,
    /// `Peer` ops of a newer gen than the port's, until its `Own`.
    early: Option<(u32, Vec<EarlyPeer>)>,
    /// A gen refused by `Nak`, whose ops are ignored.
    refused: Option<u32>,
    meter: Meter,
    /// Since the last report.
    forwarded: u64,
    drops: Drops,
}

impl Port {
    fn given(&mut self, now: Instant) {
        *self = Port {
            owned_at: Some(now),
            refused: self.refused,
            meter: std::mem::take(&mut self.meter),
            forwarded: self.forwarded,
            drops: self.drops,
            ..Port::default()
        };
    }
}

/// A forward: from which of the node's ports, to where.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Forward {
    pub from_port: usize,
    pub to: SocketAddr,
}

/// The node's table and rules, without sockets: every call is given the time.
pub struct Node {
    /// The ports as MM names them, by index.
    ports: Vec<u16>,
    public_ip: IpAddr,
    limits: Limits,
    state: State,
    gens: PortGens,
    info: Vec<Port>,
    snapshot: SnapshotParts,
    /// The snapshot being gathered, and when its first part came.
    snapshot_started: Option<(u64, Instant)>,
    meter: Meter,
    totals: Totals,
}

fn drop_count(drops: &mut Drops, why: Why) {
    let count = match why {
        Why::NoPlayer => &mut drops.no_player,
        Why::Stranger => &mut drops.stranger,
        Why::OverLimit => &mut drops.over_limit,
        Why::NotYet => &mut drops.not_yet,
    };
    *count = count.saturating_add(1);
}

/// `now - hold`, so a peer heard then is held for `hold_s` more seconds (at most `PEER_HOLDS`).
fn heard_for(now: Instant, hold_s: u32) -> Instant {
    let hold = Duration::from_secs(u64::from(hold_s)).min(PEER_HOLDS);
    now.checked_sub(PEER_HOLDS - hold).unwrap_or(now)
}

impl Node {
    pub fn new(ports: Vec<u16>, public_ip: IpAddr, limits: Limits, nearby: bool) -> Node {
        let mut state = State::new(ports.len());
        state.nearby = nearby;
        Node {
            info: ports.iter().map(|_| Port::default()).collect(),
            ports,
            public_ip,
            limits,
            state,
            gens: PortGens::default(),
            snapshot: SnapshotParts::default(),
            snapshot_started: None,
            meter: Meter::default(),
            totals: Totals::default(),
        }
    }

    fn index(&self, port: u16) -> Option<usize> {
        self.ports.iter().position(|&p| p == port)
    }

    /// Forgets every owner and peer: MM restarted.
    pub fn reset(&mut self) {
        let nearby = self.state.nearby;
        self.state = State::new(self.ports.len());
        self.state.nearby = nearby;
        self.gens.clear();
        for port in &mut self.info {
            *port = Port {
                meter: std::mem::take(&mut port.meter),
                forwarded: port.forwarded,
                drops: port.drops,
                ..Port::default()
            };
        }
        self.snapshot.clear();
        self.snapshot_started = None;
    }

    /// Takes port `i` from its player.
    fn free(&mut self, i: usize) {
        if let Some(old) = self.state.owners[i].take() {
            if self.state.port_of.get(&old.pid) == Some(&i) {
                self.state.port_of.remove(&old.pid);
            }
        }
        self.info[i].owned_at = None;
        self.info[i].traffic_at = None;
        self.info[i].pending.clear();
    }

    /// Whether port `i`'s player other than `pid` has had traffic within `OWNER_IDLE`.
    fn busy_for_another(&self, i: usize, pid: u32, now: Instant) -> bool {
        let Some(owner) = self.state.owners[i].as_ref() else { return false };
        owner.pid != pid && self.info[i].traffic_at.is_some_and(|t| now.saturating_duration_since(t) < OWNER_IDLE)
    }

    /// Gives port `i` to `pid` (its other port on this node, if any, goes back).
    fn give(&mut self, i: usize, pid: u32, seen: Option<IpAddr>, announced: bool, now: Instant) {
        let same = self.state.owners[i].as_ref().is_some_and(|o| o.pid == pid);
        if !same {
            self.free(i);
            if let Some(j) = self.state.port_of.get(&pid).copied() {
                self.free(j);
            }
            self.state.owners[i] = Some(Owner::new(pid));
            self.state.port_of.insert(pid, i);
            self.info[i].given(now);
        }
        if let Some(owner) = self.state.owners[i].as_mut() {
            owner.seen = seen.map(|ip| ip.to_canonical());
            owner.announced = announced.then_some(self.public_ip);
        }
    }

    /// Applies one op from MM; what to report goes in `out`.
    pub fn apply(&mut self, op: Op, now: Instant, out: &mut Vec<Op>) {
        match op {
            Op::Reset => self.reset(),
            Op::Own {
                port, gen, pid, seen, announced, ..
            } => self.own(port, gen, pid, seen, announced, now, out),
            Op::Peer {
                port,
                gen,
                peer_pid,
                seen,
                hold_s,
                ..
            } => self.peer(port, gen, EarlyPeer { pid: peer_pid, seen, hold_s }, now, out),
            Op::Release { port, gen } => {
                let Some(i) = self.index(port) else { return };
                if self.gens.current(port).is_some_and(|now_gen| gen < now_gen) {
                    return;
                }
                self.gens.set(port, gen);
                self.free(i);
                self.info[i].early = None;
            }
            Op::Gone { pid } => {
                if let Some(&i) = self.state.port_of.get(&pid) {
                    self.free(i);
                }
                self.state.gone(pid);
            }
            Op::Snapshot { id, part, of, owners } => {
                if self.snapshot_started.is_none_or(|(started, _)| started != id) {
                    self.snapshot_started = Some((id, now));
                }
                if let Some(table) = self.snapshot.add(id, part, of, owners) {
                    let started = self.snapshot_started.map_or(now, |(_, at)| at);
                    self.replace(table, started, now, out);
                }
            }
            // Hello tags need clients that send hellos to a node (later); pings say nothing.
            Op::Tag { .. } | Op::Ping => {}
            // The node's own ops: the link takes none of them from MM.
            Op::Hello { .. } | Op::Activity { .. } | Op::Relayed { .. } | Op::Nak { .. } | Op::Adopted { .. } => {}
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn own(&mut self, port: u16, gen: u32, pid: u32, seen: Option<IpAddr>, announced: bool, now: Instant, out: &mut Vec<Op>) {
        let Some(i) = self.index(port) else { return };
        match self.gens.current(port) {
            Some(current) if gen < current => return,
            Some(current) if gen == current => {
                // The same assignment again (a resend): only its details.
                if self.state.owners[i].as_ref().is_some_and(|o| o.pid == pid) {
                    self.give(i, pid, seen, announced, now);
                }
                return;
            }
            _ => {}
        }
        if self.info[i].refused.is_some_and(|refused| gen <= refused) {
            return;
        }
        if self.busy_for_another(i, pid, now) {
            self.info[i].refused = Some(gen);
            if self.info[i].early.as_ref().is_some_and(|(g, _)| *g <= gen) {
                self.info[i].early = None;
            }
            out.push(Op::Nak { port, gen, why: "in use".into() });
            return;
        }
        self.gens.set(port, gen);
        let early = self.info[i].early.take();
        self.give(i, pid, seen, announced, now);
        if let Some((early_gen, peers)) = early {
            if early_gen == gen {
                for peer in peers {
                    self.let_in(i, peer, now, out);
                }
            } else if early_gen > gen {
                self.info[i].early = Some((early_gen, peers));
            }
        }
    }

    fn peer(&mut self, port: u16, gen: u32, peer: EarlyPeer, now: Instant, out: &mut Vec<Op>) {
        let Some(i) = self.index(port) else { return };
        match self.gens.current(port) {
            Some(current) if gen < current => {}
            Some(current) if gen == current => self.let_in(i, peer, now, out),
            // Before its port's `Own`: kept for it, unless that gen was refused.
            _ => {
                if self.info[i].refused.is_some_and(|refused| gen <= refused) {
                    return;
                }
                let early = &mut self.info[i].early;
                match early {
                    Some((g, peers)) if *g == gen => {
                        if peers.len() < state::MAX_PEERS {
                            peers.push(peer);
                        }
                    }
                    Some((g, _)) if *g > gen => {}
                    _ => *early = Some((gen, vec![peer])),
                }
            }
        }
    }

    /// Lets `peer` send to port `i`, then adopts a pending source of its if there is one.
    fn let_in(&mut self, i: usize, peer: EarlyPeer, now: Instant, out: &mut Vec<Op>) {
        let seen = peer.seen.to_canonical();
        if !self.state.let_in(i, peer.pid, seen) {
            return;
        }
        let nearby = self.state.nearby;
        let Some(owner) = self.state.owners[i].as_mut() else { return };
        let taken: Vec<SocketAddr> = owner.peers.values().filter_map(|p| p.at).collect();
        let Some(p) = owner.peers.get_mut(&peer.pid) else { return };
        p.heard = heard_for(now, peer.hold_s);
        if p.at.is_some() {
            return;
        }
        let pending = &mut self.info[i].pending;
        pending.retain(|(_, at)| now.saturating_duration_since(*at) <= ADOPT_WITHIN);
        let matches = |ip: IpAddr| {
            let ip = ip.to_canonical();
            ip == seen || (nearby && relayed_network(ip).is_some_and(|n| relayed_network(seen) == Some(n)))
        };
        let Some(k) = pending.iter().rposition(|(from, _)| matches(from.ip()) && !taken.contains(from)) else {
            return;
        };
        let (from, at) = pending.remove(k).expect("found above");
        p.at = Some(from);
        out.push(Op::Adopted {
            port: self.ports[i],
            peer_pid: peer.pid,
            early_ms: u32::try_from(now.saturating_duration_since(at).as_millis()).unwrap_or(u32::MAX),
        });
    }

    /// Replaces the table with MM's (gathered from a snapshot whose first part came at
    /// `started`), keeping what the node has learned of every port and peer that matches.
    fn replace(&mut self, table: Vec<SnapOwner>, started: Instant, now: Instant, out: &mut Vec<Op>) {
        let mut listed = vec![false; self.ports.len()];
        for snap in table {
            let Some(i) = self.index(snap.port) else { continue };
            listed[i] = true;
            let current = self.gens.current(snap.port);
            // An `Own` that came after the snapshot was made.
            if current.is_some_and(|g| g > snap.gen) {
                continue;
            }
            let same = current == Some(snap.gen) && self.state.owners[i].as_ref().is_some_and(|o| o.pid == snap.pid);
            if !same {
                if self.info[i].refused.is_some_and(|refused| snap.gen <= refused) {
                    continue;
                }
                if self.busy_for_another(i, snap.pid, now) {
                    self.info[i].refused = Some(snap.gen);
                    out.push(Op::Nak {
                        port: snap.port,
                        gen: snap.gen,
                        why: "in use".into(),
                    });
                    continue;
                }
            }
            self.gens.set(snap.port, snap.gen);
            self.give(i, snap.pid, snap.seen, snap.announced, now);
            self.info[i].early = None;
            if let Some(owner) = self.state.owners[i].as_mut() {
                // Peers MM no longer lists, or now sees elsewhere, go; the rest keep their address.
                owner.peers.retain(|pid, p| snap.peers.iter().any(|s| s.pid == *pid && s.seen.to_canonical() == p.seen));
            }
            for peer in snap.peers {
                let early = EarlyPeer {
                    pid: peer.pid,
                    seen: peer.seen,
                    hold_s: peer.hold_left_s,
                };
                let kept = self.state.owners[i].as_ref().and_then(|o| o.peers.get(&peer.pid)).map(|p| p.heard);
                self.let_in(i, early, now, out);
                // A peer heard since keeps its later hold.
                if let (Some(heard), Some(p)) = (kept, self.state.owners[i].as_mut().and_then(|o| o.peers.get_mut(&peer.pid))) {
                    p.heard = p.heard.max(heard);
                }
            }
        }
        for (i, listed) in listed.into_iter().enumerate() {
            // A port MM doesn't list is free, unless it was given since the snapshot was made.
            if !listed && self.info[i].owned_at.is_none_or(|at| at <= started) {
                self.free(i);
            }
        }
    }

    /// A packet of `len` bytes came to port `i` from `from`: where it goes, if anywhere. What to
    /// report goes in `out`.
    pub fn packet(&mut self, i: usize, from: SocketAddr, data: &[u8], now: Instant, out: &mut Vec<Op>) -> Option<Forward> {
        if i >= self.ports.len() {
            return None;
        }
        // A client's hello: only the server's own relay knows their tags yet.
        if hello_tag(data).is_some() {
            return None;
        }
        let seen = crate::here::seen_with(Some(self.public_ip), from).ip().to_canonical();
        let len = data.len();
        let route = self.state.route(i, from, seen, len);
        let why = match route {
            Route::Forward { from_port, to, first } => {
                let limits = self.limits;
                if !self.info[i].meter.allow(now, len, limits.port_packets, limits.port_bytes) || !self.meter.allow(now, len, limits.node_packets, limits.node_bytes) {
                    Why::OverLimit
                } else {
                    // Both players' ports are in use (not the loop back of a player's own).
                    if from_port != i {
                        self.info[i].traffic_at = Some(now);
                        self.info[from_port].traffic_at = Some(now);
                    }
                    self.info[i].forwarded += 1;
                    self.totals.fwd_pkts += 1;
                    if let Some((a, b)) = first {
                        out.push(Op::Relayed {
                            a,
                            b,
                            ports: vec![self.ports[from_port], self.ports[i]],
                        });
                    }
                    return Some(Forward { from_port, to });
                }
            }
            Route::Drop(why) => why,
        };
        match why {
            // From a peer: the port's player is in a match.
            Why::NotYet | Why::OverLimit => self.info[i].traffic_at = Some(now),
            Why::Stranger => {
                let pending = &mut self.info[i].pending;
                pending.retain(|(a, at)| *a != from && now.saturating_duration_since(*at) <= ADOPT_WITHIN);
                if pending.len() >= PENDING_PER_PORT {
                    pending.pop_front();
                }
                pending.push_back((from, now));
            }
            Why::NoPlayer => {}
        }
        drop_count(&mut self.info[i].drops, why);
        drop_count(&mut self.totals.drops, why);
        None
    }

    /// The pairs that ended by now (quiet for a minute, or signed out), without waiting for the
    /// next packet to look.
    fn sweep_ended(&mut self) -> Vec<state::PairSummary> {
        self.state.sweep_now();
        self.state.take_ended()
    }

    /// The counters of the pairs still going.
    fn running_pairs(&self) -> Vec<state::PairSummary> {
        self.state.running()
    }

    /// The pairs of players that ended since the last call (see `State::take_ended`).
    fn take_ended(&mut self) -> Vec<state::PairSummary> {
        self.state.take_ended()
    }

    /// The ports a match goes through (forwarded within [`IN_USE_FOR`]), and the players relayed
    /// (their ports forwarded within [`RELAYED_FOR`]).
    pub fn load(&self, now: Instant) -> (u32, u32) {
        let within = |port: &Port, window: Duration| port.traffic_at.is_some_and(|at| now.saturating_duration_since(at) < window);
        let count = |window: Duration| {
            let n = self
                .info
                .iter()
                .zip(&self.state.owners)
                .filter(|(port, owner)| owner.is_some() && within(port, window))
                .count();
            u32::try_from(n).unwrap_or(u32::MAX)
        };
        (count(IN_USE_FOR), count(RELAYED_FOR))
    }

    /// The activity report: each port given out, or that dropped packets, since the last one.
    pub fn activity(&mut self, now: Instant, link_rejects: u64) -> Vec<Op> {
        let mut ports = Vec::new();
        for (i, port) in self.info.iter_mut().enumerate() {
            let owned = self.state.owners[i].is_some();
            if !owned && port.forwarded == 0 && port.drops == Drops::default() {
                continue;
            }
            let since = port.traffic_at.or(port.owned_at).unwrap_or(now);
            ports.push(PortActivity {
                port: self.ports[i],
                gen: self.gens.current(self.ports[i]).unwrap_or(0),
                idle_ms: u64::try_from(now.saturating_duration_since(since).as_millis()).unwrap_or(u64::MAX),
                fwd_pkts: std::mem::take(&mut port.forwarded),
                drops: std::mem::take(&mut port.drops),
            });
        }
        // The totals first, on their own: always one op, even with no port to tell of.
        let totals = Op::Activity {
            ports: Vec::new(),
            totals: Some(Totals { link_rejects, ..self.totals }),
        };
        std::iter::once(totals)
            .chain(ports.chunks(PORTS_PER_ACTIVITY).map(|chunk| Op::Activity {
                ports: chunk.to_vec(),
                totals: None,
            }))
            .collect()
    }
}

/// The link's side of a running node.
struct LinkEnd {
    link: Link,
    /// When MM was last heard, and when the node last said hello.
    heard: Option<Instant>,
    hello_at: Option<Instant>,
    activity_at: Instant,
    rejects: u64,
    /// The protocols MM last said it speaks, when none is one this node speaks (said once).
    refused: Option<(u16, u16)>,
}

struct Shared {
    node: Mutex<Node>,
    link: Mutex<LinkEnd>,
    /// Connected to MM.
    link_socket: UdpSocket,
    sockets: Vec<UdpSocket>,
    stop: AtomicBool,
    hello: Op,
    logger: Logger,
    node_id: String,
    /// The newest link protocol the node speaks.
    protocol: u16,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl Shared {
    /// Sends ops to MM, resent until acked.
    fn report(&self, ops: Vec<Op>, now: Instant) {
        if ops.is_empty() {
            return;
        }
        for op in &ops {
            match op {
                Op::Relayed { a, b, ports } => info!(self.logger, "Relaying {a:#x}'s game to {b:#x}'s (ports {ports:?})"),
                Op::Nak { port, gen, .. } => info!(self.logger, "Port {port} kept for its player in a match: MM's reassignment {gen} refused"),
                Op::Adopted { port, peer_pid, early_ms } => debug!(self.logger, "Port {port} took {peer_pid:#x}'s packets from {early_ms} ms before its introduction"),
                _ => {}
            }
        }
        let datagrams = lock(&self.link).link.send(ops, now);
        match datagrams {
            Ok(datagrams) => {
                for datagram in datagrams {
                    let _ = self.link_socket.send(&datagram);
                }
            }
            Err(e) => warn!(self.logger, "Couldn't report to MM: {e:?}"),
        }
    }

    fn serve_port(&self, i: usize) {
        let mut buf = vec![0u8; MAX_PACKET + 1];
        let mut out = Vec::new();
        while !self.stop.load(Ordering::Relaxed) {
            let (n, from) = match self.sockets[i].recv_from(&mut buf) {
                Ok(r) => r,
                // Timed out (to look at `stop`), or a sender saying it couldn't be reached.
                Err(_) => continue,
            };
            if n > MAX_PACKET {
                continue;
            }
            let now = Instant::now();
            let (forward, ended) = {
                let mut node = lock(&self.node);
                (node.packet(i, from, &buf[..n], now, &mut out), node.take_ended())
            };
            for pair in ended {
                info!(self.logger, "{pair}");
            }
            if let Some(Forward { from_port, to }) = forward {
                let _ = self.sockets[from_port].send_to(&buf[..n], to);
            }
            if !out.is_empty() {
                self.report(std::mem::take(&mut out), now);
            }
        }
    }

    fn serve_link(&self) {
        let mut buf = vec![0u8; link::MAX_DATAGRAM + 1];
        while !self.stop.load(Ordering::Relaxed) {
            let now = Instant::now();
            self.tick(now);
            let wake = lock(&self.link).link.next_wake().map_or(WAKE_EVERY, |at| at.saturating_duration_since(now));
            let _ = self.link_socket.set_read_timeout(Some(wake.clamp(Duration::from_millis(1), WAKE_EVERY)));
            match self.link_socket.recv(&mut buf) {
                Ok(n) => self.heard_from_mm(&buf[..n], Instant::now()),
                Err(_) => continue,
            }
        }
    }

    /// Resends, hellos and the activity report, as they fall due.
    fn tick(&self, now: Instant) {
        let mut send = Vec::new();
        let hello_due;
        let activity_due;
        let rejects;
        {
            let mut end = lock(&self.link);
            let poll = end.link.poll(now);
            send.extend(poll.resend);
            if !poll.expired.is_empty() {
                debug!(self.logger, "{} report(s) to MM never acked", poll.expired.len());
            }
            let quiet = end.heard.is_none_or(|h| now.saturating_duration_since(h) >= MM_QUIET);
            hello_due = quiet && end.hello_at.is_none_or(|h| now.saturating_duration_since(h) >= ACTIVITY_EVERY);
            if hello_due {
                if end.heard.is_some() {
                    warn!(self.logger, "MM has said nothing for {} s: saying hello again", MM_QUIET.as_secs());
                    end.heard = None;
                }
                end.hello_at = Some(now);
            }
            activity_due = now >= end.activity_at;
            if activity_due {
                end.activity_at = now + ACTIVITY_EVERY;
            }
            rejects = end.rejects;
        }
        for pair in lock(&self.node).sweep_ended() {
            info!(self.logger, "{pair}");
        }
        // Every half minute, the counters of the pairs still going, so a log has them even when
        // the node is stopped before a pair ends.
        {
            use std::sync::atomic::AtomicU64;
            static LAST: AtomicU64 = AtomicU64::new(0);
            let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
            if secs.saturating_sub(LAST.load(Ordering::Relaxed)) >= 30 {
                LAST.store(secs, Ordering::Relaxed);
                for pair in lock(&self.node).running_pairs() {
                    info!(self.logger, "(still going) {pair}");
                }
            }
        }
        for datagram in send {
            let _ = self.link_socket.send(&datagram);
        }
        if hello_due {
            self.report(vec![self.hello.clone()], now);
        }
        if activity_due {
            let ops = lock(&self.node).activity(now, rejects);
            let datagrams = lock(&self.link).link.send_once(ops);
            for datagram in datagrams.unwrap_or_default() {
                let _ = self.link_socket.send(&datagram);
            }
        }
    }

    /// A datagram from MM: its ops are applied before it's acked.
    fn heard_from_mm(&self, datagram: &[u8], now: Instant) {
        let received = {
            let mut end = lock(&self.link);
            match end.link.receive(datagram) {
                Ok(received) => {
                    if end.heard.is_none() {
                        let agreed = end.link.agreed().unwrap_or(link::PROTOCOL);
                        info!(self.logger, "Linked to MM (relay link protocol {agreed})");
                    }
                    end.heard = Some(now);
                    end.refused = None;
                    received
                }
                Err(link::Reject::Protocol { oldest, newest }) => {
                    end.rejects += 1;
                    if end.refused != Some((oldest, newest)) {
                        end.refused = Some((oldest, newest));
                        let ours = end.link.protocols();
                        warn!(
                            self.logger,
                            "MM speaks relay link protocol {} and this node (release {}) speaks {}: they can't link, and MM carries this node's players on its own relay. Update the older of the two",
                            span(oldest, newest),
                            crate::clients::RELEASE,
                            span(ours.0, ours.1)
                        );
                    }
                    return;
                }
                Err(why) => {
                    end.rejects += 1;
                    debug!(self.logger, "Link datagram refused: {why:?}");
                    return;
                }
            }
        };
        if received.skipped > 0 {
            debug!(self.logger, "{} op(s) from MM skipped", received.skipped);
        }
        let mut out = Vec::new();
        {
            let mut node = lock(&self.node);
            if received.change == link::PeerChange::Restarted {
                info!(self.logger, "MM restarted: its table comes again");
                node.reset();
            }
            for op in received.ops {
                node.apply(op, now, &mut out);
            }
        }
        if let Some(reply) = received.reply {
            let _ = self.link_socket.send(&reply);
        }
        if received.change == link::PeerChange::Restarted {
            out.push(self.hello.clone());
        }
        self.report(out, now);
    }
}

/// A running node, until stopped.
pub struct Running {
    shared: Arc<Shared>,
    threads: Vec<JoinHandle<()>>,
}

impl Running {
    /// Stops every thread, and waits for them (their sockets close with the last).
    #[cfg_attr(not(test), allow(dead_code))] // A node runs until it's stopped from outside.
    pub fn stop(self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        for thread in self.threads {
            let _ = thread.join();
        }
    }

    /// Whether port `i` knows where `peer`'s packets come from (one of them was taken).
    #[cfg(test)]
    pub fn knows(&self, i: usize, peer: u32) -> bool {
        lock(&self.shared.node).state.owners[i]
            .as_ref()
            .and_then(|o| o.peers.get(&peer))
            .is_some_and(|p| p.at.is_some())
    }

    pub fn wait(self) {
        for thread in self.threads {
            let _ = thread.join();
        }
    }

    /// What's needed to say how the node is, from other threads.
    #[must_use]
    pub fn handle(&self) -> Handle {
        Handle(Arc::clone(&self.shared))
    }
}

/// A running node, to ask how it is.
#[derive(Clone)]
pub struct Handle(Arc<Shared>);

impl Handle {
    /// What the node's heartbeat to the coordinator says of it.
    #[must_use]
    pub fn load(&self) -> crate::federation::Load {
        let (ports, players) = lock(&self.0.node).load(Instant::now());
        crate::federation::Load {
            role: Some("relay"),
            players,
            relay_ports_in_use: ports,
            protocol: Some(self.0.protocol),
            relay_nodes: Vec::new(),
        }
    }

    /// Linked to MM, and on which link protocol.
    #[must_use]
    pub fn linked(&self) -> Option<u16> {
        let end = lock(&self.0.link);
        end.heard.and(end.link.agreed())
    }

    /// `/api/info`'s answer: the release first (the root updater reads the first `version`).
    #[must_use]
    pub fn info(&self) -> String {
        let load = self.load();
        let linked = self.linked();
        format!(
            r#"{{"version":"{}","role":"relay","node":"{}","linked":{},"link_protocol":{},"relay_ports_in_use":{},"players_relayed":{}}}"#,
            crate::clients::RELEASE,
            self.0.node_id,
            linked.is_some(),
            linked.map_or("null".to_owned(), |p| p.to_string()),
            load.relay_ports_in_use,
            load.players
        )
    }
}

/// Answers `GET /api/info` on `listener` (on loopback) for good, one request at a time.
pub fn serve_info(listener: &std::net::TcpListener, node: &Handle) {
    use std::io::Read as _;
    use std::io::Write as _;
    for stream in listener.incoming() {
        let Ok(mut stream) = stream else { continue };
        let _ = stream.set_read_timeout(Some(INFO_WAIT));
        let _ = stream.set_write_timeout(Some(INFO_WAIT));
        let mut request = [0u8; 1024];
        let mut got = 0;
        // The request line is all that matters.
        while got < request.len() && !request[..got].contains(&b'\n') {
            match stream.read(&mut request[got..]) {
                Ok(0) | Err(_) => break,
                Ok(n) => got += n,
            }
        }
        let (status, body) = if request[..got].starts_with(b"GET /api/info ") || request[..got].starts_with(b"GET /api/info?") {
            ("200 OK", node.info())
        } else {
            ("404 Not Found", r#"{"error":"only /api/info"}"#.to_owned())
        };
        let _ = write!(
            stream,
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
    }
}

/// Serves `sockets` (one per port of `settings.ports`, in order) and the link on `link_socket`.
///
/// # Errors
/// A socket couldn't be set up, or a thread started.
pub fn start(logger: &Logger, settings: &Settings, sockets: Vec<UdpSocket>, link_socket: UdpSocket, epoch: u64) -> std::io::Result<Running> {
    link_socket.connect(settings.mm)?;
    for socket in sockets.iter().chain([&link_socket]) {
        socket.set_read_timeout(Some(WAKE_EVERY))?;
    }
    let key = link::Key::new(&settings.key).expect("32 bytes");
    let mut ranges: Vec<(u16, u16)> = Vec::new();
    for &port in &settings.ports {
        match ranges.last_mut() {
            Some((_, last)) if last.checked_add(1) == Some(port) => *last = port,
            _ => ranges.push((port, port)),
        }
    }
    let hello = Op::Hello {
        version: crate::clients::RELEASE.into(),
        ports: ranges,
        public_ip: settings.public_ip,
    };
    let shared = Arc::new(Shared {
        node: Mutex::new(Node::new(settings.ports.clone(), settings.public_ip, settings.limits, settings.nearby)),
        link: Mutex::new(LinkEnd {
            link: Link::new(key, &settings.node_id, Side::Node, epoch).with_protocols(settings.protocols.0, settings.protocols.1),
            heard: None,
            hello_at: None,
            activity_at: Instant::now() + ACTIVITY_EVERY,
            rejects: 0,
            refused: None,
        }),
        link_socket,
        sockets,
        stop: AtomicBool::new(false),
        hello,
        logger: logger.new(slog::o!("service" => "relay node")),
        node_id: settings.node_id.clone(),
        protocol: settings.protocols.1,
    });
    let mut threads = Vec::new();
    for (i, port) in settings.ports.iter().enumerate().take(shared.sockets.len()) {
        let shared = Arc::clone(&shared);
        threads.push(
            std::thread::Builder::new()
                .name(format!("relay {port}"))
                .stack_size(PORT_STACK)
                .spawn(move || shared.serve_port(i))?,
        );
    }
    let link = Arc::clone(&shared);
    threads.push(
        std::thread::Builder::new()
            .name("relay link".into())
            .stack_size(PORT_STACK)
            .spawn(move || link.serve_link())?,
    );
    Ok(Running { shared, threads })
}

/// Runs a relay node from the settings, for as long as it can.
pub fn serve(config: &Config) -> ExitCode {
    let logger = crate::logger(&config.log_level);
    state::configure(config.relay.forward_early, config.relay.sticky_ports);
    let settings = match settings(config) {
        Ok(settings) => settings,
        Err(e) => {
            slog::error!(logger, "{e}");
            return ExitCode::FAILURE;
        }
    };
    let ignored: Vec<&str> = [
        ("https_port", config.https_port.is_some()),
        ("signup", config.signup),
        ("min_client_version", config.min_client_version.is_some()),
        ("relay_all", config.relay_all),
        ("relay_nodes", config.relay_nodes.link.is_some() || !config.relay_nodes.nodes.is_empty()),
    ]
    .into_iter()
    .filter_map(|(name, set)| set.then_some(name))
    .collect();
    if !ignored.is_empty() {
        warn!(logger, "A relay node has no use for {}: ignored", ignored.join(", "));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if std::fs::metadata(&settings.key_file).is_ok_and(|m| m.permissions().mode() & 0o077 != 0) {
            warn!(logger, "{} can be read by others: chmod 600 it", settings.key_file.display());
        }
    }
    let epoch = match boot_epoch(&settings.epoch_file) {
        Ok(epoch) => epoch,
        Err(e) => {
            slog::error!(logger, "{e}");
            return ExitCode::FAILURE;
        }
    };
    let mut sockets = Vec::new();
    for &port in &settings.listen_ports {
        match UdpSocket::bind(SocketAddr::new(settings.listen, port)) {
            Ok(socket) => {
                if let Err(e) = crate::relay::allow_fragments(&socket) {
                    warn!(logger, "Relay port {port}: couldn't allow fragments: {e}");
                }
                sockets.push(socket);
            }
            Err(e) => {
                // MM gives out every port it was told of: a node missing one would lose its players.
                slog::error!(logger, "Relay port {port} couldn't be opened: {e}");
                return ExitCode::FAILURE;
            }
        }
    }
    let any: IpAddr = if settings.mm.is_ipv4() {
        std::net::Ipv4Addr::UNSPECIFIED.into()
    } else {
        std::net::Ipv6Addr::UNSPECIFIED.into()
    };
    let link_socket = match UdpSocket::bind(SocketAddr::new(any, 0)) {
        Ok(socket) => socket,
        Err(e) => {
            slog::error!(logger, "The link to MM couldn't be opened: {e}");
            return ExitCode::FAILURE;
        }
    };
    let info = match settings.info.map(std::net::TcpListener::bind).transpose() {
        Ok(info) => info,
        Err(e) => {
            slog::error!(logger, "relay_role.info_address couldn't be opened: {e}");
            return ExitCode::FAILURE;
        }
    };
    let running = match start(&logger, &settings, sockets, link_socket, epoch) {
        Ok(running) => running,
        Err(e) => {
            slog::error!(logger, "The relay node couldn't start: {e}");
            return ExitCode::FAILURE;
        }
    };
    if let (Some(listener), Some(address)) = (info, settings.info) {
        let node = running.handle();
        std::thread::spawn(move || serve_info(&listener, &node));
        info!(logger, "Release and load at http://{address}/api/info");
    }
    // A member of a network: reports how busy it is, so it's never updated under a match.
    match crate::federation::settings(config) {
        Ok(Some(_)) if cfg!(windows) => warn!(
            logger,
            "A Windows server isn't a member of a network (it updates itself as it starts): coordinator is ignored"
        ),
        Ok(Some(member)) => {
            let (node, logger) = (running.handle(), logger.clone());
            std::thread::spawn(move || crate::federation::run(&logger, member, move || node.load()));
        }
        Ok(None) => {}
        Err(e) => slog::error!(logger, "{e}"),
    }
    info!(
        logger,
        "Relay node {} on UDP {}-{} ({} ports), for MM at {}",
        settings.node_id,
        settings.ports[0],
        settings.ports[settings.ports.len() - 1],
        settings.ports.len(),
        settings.mm
    );
    running.wait();
    ExitCode::FAILURE
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;

    use super::*;
    use crate::link::SnapPeer;

    const P0: u16 = 21032;
    const P1: u16 = 21033;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    fn addr(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    fn limits() -> Limits {
        Limits {
            port_packets: 500,
            port_bytes: 1024 * 1024,
            node_packets: 5000,
            node_bytes: 2_500_000,
        }
    }

    fn node() -> Node {
        Node::new(vec![P0, P1, 21034], ip("203.0.113.10"), limits(), false)
    }

    fn own(port: u16, gen: u32, pid: u32) -> Op {
        Op::Own {
            port,
            gen,
            pid,
            seen: None,
            announced: false,
            rvcid: None,
        }
    }

    fn peer(port: u16, gen: u32, peer_pid: u32, seen: &str) -> Op {
        Op::Peer {
            port,
            gen,
            peer_pid,
            seen: ip(seen),
            rvcid: None,
            hold_s: 600,
        }
    }

    fn apply(node: &mut Node, ops: Vec<Op>, now: Instant) -> Vec<Op> {
        let mut out = Vec::new();
        for op in ops {
            node.apply(op, now, &mut out);
        }
        out
    }

    fn send(node: &mut Node, i: usize, from: &str, now: Instant) -> (Option<Forward>, Vec<Op>) {
        let mut out = Vec::new();
        let forward = node.packet(i, addr(from), b"game", now, &mut out);
        (forward, out)
    }

    const A: &str = "198.51.100.1";
    const A_AT: &str = "198.51.100.1:40001";
    const B: &str = "192.0.2.2";
    const B_AT: &str = "192.0.2.2:50002";

    /// Players 1 (A) and 2 (B) own ports 0 and 1; each may send to the other's.
    fn introduced(now: Instant) -> Node {
        let mut n = node();
        let out = apply(&mut n, vec![own(P0, 1, 1), own(P1, 1, 2), peer(P0, 1, 2, B), peer(P1, 1, 1, A)], now);
        assert!(out.is_empty());
        n
    }

    #[test]
    fn packets_go_between_introduced_players_once_both_have_sent() {
        let t0 = Instant::now();
        let mut n = introduced(t0);
        // A sends to B's port first: nowhere to send it yet.
        assert_eq!(send(&mut n, 1, A_AT, t0), (None, vec![]));
        // B to A's port: to A, from B's port, and MM is told.
        let (forward, out) = send(&mut n, 0, B_AT, t0);
        assert_eq!(forward, Some(Forward { from_port: 1, to: addr(A_AT) }));
        assert_eq!(out, vec![Op::Relayed { a: 2, b: 1, ports: vec![P1, P0] }]);
        assert_eq!(send(&mut n, 1, A_AT, t0).0, Some(Forward { from_port: 0, to: addr(B_AT) }));
        // A stranger, and a hello, go nowhere.
        assert_eq!(send(&mut n, 0, "203.0.113.99:1", t0).0, None);
        let mut out = Vec::new();
        let hello = [0xC7, 0x0C, 0x4E, 0x11, 1, 0, 0, 0, 0, 0, 0, 0];
        assert_eq!(n.packet(0, addr(B_AT), &hello, t0, &mut out), None);
        let activity = n.activity(t0 + Duration::from_secs(1), 3);
        let Op::Activity { totals: Some(totals), .. } = &activity[0] else { panic!() };
        assert_eq!((totals.fwd_pkts, totals.link_rejects, totals.drops.stranger), (2, 3, 1));
        let Op::Activity { ports, totals: None } = &activity[1] else { panic!() };
        assert_eq!(
            ports.iter().map(|p| (p.port, p.gen, p.idle_ms, p.fwd_pkts)).collect::<Vec<_>>(),
            vec![(P0, 1, 1000, 1), (P1, 1, 1000, 1)]
        );
        assert_eq!(activity.len(), 2);
    }

    /// B's game sends to A's port before MM's introduction of B there gets to the node.
    #[test]
    fn a_packet_before_its_introduction_is_adopted_in_time() {
        let t0 = Instant::now();
        let mut n = node();
        apply(&mut n, vec![own(P0, 1, 1), own(P1, 1, 2), peer(P1, 1, 1, A)], t0);
        assert_eq!(send(&mut n, 0, B_AT, t0), (None, vec![]), "a stranger yet");
        let out = apply(&mut n, vec![peer(P0, 1, 2, B)], t0 + Duration::from_millis(40));
        assert_eq!(
            out,
            vec![Op::Adopted {
                port: P0,
                peer_pid: 2,
                early_ms: 40
            }]
        );
        // So A's very first packet to B's port goes through.
        assert_eq!(send(&mut n, 1, A_AT, t0 + Duration::from_millis(50)).0, Some(Forward { from_port: 0, to: addr(B_AT) }));
    }

    #[test]
    fn a_packet_too_long_before_its_introduction_is_not_adopted() {
        let t0 = Instant::now();
        let mut n = node();
        apply(&mut n, vec![own(P0, 1, 1), own(P1, 1, 2), peer(P1, 1, 1, A)], t0);
        send(&mut n, 0, B_AT, t0);
        let out = apply(&mut n, vec![peer(P0, 1, 2, B)], t0 + ADOPT_WITHIN + Duration::from_millis(1));
        assert!(out.is_empty());
        assert_eq!(send(&mut n, 1, A_AT, t0 + Duration::from_secs(4)).0, None, "B hasn't sent since");
    }

    #[test]
    fn a_packet_from_another_ip_is_not_adopted() {
        let t0 = Instant::now();
        let mut n = node();
        apply(&mut n, vec![own(P0, 1, 1), own(P1, 1, 2), peer(P1, 1, 1, A)], t0);
        send(&mut n, 0, "192.0.2.3:50002", t0);
        // Not even with nearby on, which takes only the same relayed network.
        n.state.nearby = true;
        let out = apply(&mut n, vec![peer(P0, 1, 2, B)], t0 + Duration::from_millis(10));
        assert!(out.is_empty());
        assert_eq!(send(&mut n, 1, A_AT, t0).0, None);
        // A WARP player's other exit is, with nearby.
        let mut n = node();
        n.state.nearby = true;
        apply(&mut n, vec![own(P0, 1, 1)], t0);
        send(&mut n, 0, "104.28.200.9:4000", t0);
        let out = apply(&mut n, vec![peer(P0, 1, 2, "104.28.10.1")], t0);
        assert_eq!(out.len(), 1);
    }

    #[test]
    fn a_port_in_use_is_kept_and_its_reassignment_refused() {
        let t0 = Instant::now();
        let mut n = introduced(t0);
        send(&mut n, 1, A_AT, t0);
        send(&mut n, 0, B_AT, t0);
        // MM thinks port 0 quiet (a stale report) and gives it to 3.
        let later = t0 + OWNER_IDLE - Duration::from_secs(1);
        let out = apply(&mut n, vec![own(P0, 2, 3), peer(P0, 2, 4, "203.0.113.4")], later);
        assert_eq!(
            out,
            vec![Op::Nak {
                port: P0,
                gen: 2,
                why: "in use".into()
            }]
        );
        assert_eq!(n.state.owners[0].as_ref().unwrap().pid, 1, "kept");
        assert!(!n.state.owners[0].as_ref().unwrap().peers.contains_key(&4), "the refused gen's peer too");
        // The old owner's ops still count.
        apply(&mut n, vec![peer(P0, 1, 5, "203.0.113.5")], later);
        assert!(n.state.owners[0].as_ref().unwrap().peers.contains_key(&5));
        assert_eq!(send(&mut n, 1, A_AT, later).0, Some(Forward { from_port: 0, to: addr(B_AT) }));
        // Quiet past OWNER_IDLE since: the next reassignment is taken.
        let quiet = later + OWNER_IDLE;
        assert!(apply(&mut n, vec![own(P0, 3, 3)], quiet).is_empty());
        assert_eq!(n.state.owners[0].as_ref().unwrap().pid, 3);
        assert_eq!(n.state.port_of.get(&1), None);
    }

    #[test]
    fn a_port_never_used_or_its_own_players_again_is_not_refused() {
        let t0 = Instant::now();
        let mut n = node();
        apply(&mut n, vec![own(P0, 1, 1), peer(P0, 1, 2, B)], t0);
        assert!(apply(&mut n, vec![own(P0, 2, 3)], t0).is_empty(), "no traffic yet");
        assert_eq!(n.state.owners[0].as_ref().unwrap().pid, 3);
        assert!(n.state.owners[0].as_ref().unwrap().peers.is_empty());
        // The same player at a new gen keeps its peers.
        apply(&mut n, vec![peer(P0, 2, 2, B), own(P0, 3, 3)], t0);
        assert!(n.state.owners[0].as_ref().unwrap().peers.contains_key(&2));
    }

    #[test]
    fn late_ops_never_undo_newer_ones_and_early_peers_wait_for_their_own() {
        let t0 = Instant::now();
        let mut n = node();
        apply(&mut n, vec![own(P0, 2, 1)], t0);
        // A late Own and Peer of gen 1.
        apply(&mut n, vec![own(P0, 1, 9), peer(P0, 1, 8, B)], t0);
        assert_eq!(n.state.owners[0].as_ref().unwrap().pid, 1);
        assert!(n.state.owners[0].as_ref().unwrap().peers.is_empty());
        // Gen 3's Peer before its Own (whose datagram was lost and is resent).
        apply(&mut n, vec![peer(P0, 3, 2, B)], t0);
        assert_eq!(n.state.owners[0].as_ref().unwrap().pid, 1);
        assert!(n.state.owners[0].as_ref().unwrap().peers.is_empty());
        apply(&mut n, vec![own(P0, 3, 4)], t0);
        assert_eq!(n.state.owners[0].as_ref().unwrap().pid, 4);
        assert!(n.state.owners[0].as_ref().unwrap().peers.contains_key(&2));
        // Release, Gone, an unknown port, Reset.
        apply(&mut n, vec![own(P1, 1, 5), Op::Release { port: P0, gen: 2 }], t0);
        assert!(n.state.owners[0].is_some(), "an old release");
        apply(&mut n, vec![Op::Release { port: P0, gen: 3 }, Op::Gone { pid: 5 }, own(9999, 1, 6)], t0);
        assert!(n.state.owners.iter().all(Option::is_none));
        apply(&mut n, vec![own(P0, 4, 7), Op::Reset, own(P0, 1, 8)], t0);
        assert_eq!(n.state.owners[0].as_ref().unwrap().pid, 8, "gens start again after a reset");
        // One port per player: given another, the first goes back.
        apply(&mut n, vec![own(P1, 1, 8)], t0);
        assert!(n.state.owners[0].is_none());
        assert_eq!(n.state.port_of.get(&8), Some(&1));
    }

    #[test]
    fn a_snapshot_replaces_the_table_keeping_what_matches() {
        let t0 = Instant::now();
        let mut n = introduced(t0);
        apply(&mut n, vec![own(21034, 1, 7)], t0);
        send(&mut n, 1, A_AT, t0);
        send(&mut n, 0, B_AT, t0);
        let snap = |port: u16, gen: u32, pid: u32, peer: u32, seen: &str| SnapOwner {
            port,
            gen,
            pid,
            seen: None,
            announced: false,
            peers: vec![SnapPeer {
                pid: peer,
                seen: ip(seen),
                hold_left_s: 300,
            }],
        };
        // Ports 0 and 1 as they are; 21034 isn't listed, so it's free.
        let ops = link::snapshot_ops(1, &[snap(P0, 1, 1, 2, B), snap(P1, 1, 2, 1, A)], link::op_budget("t4")).unwrap();
        assert!(apply(&mut n, ops, t0).is_empty());
        assert!(n.state.owners[2].is_none());
        // The addresses learned are kept: forwarding goes on.
        assert_eq!(send(&mut n, 1, A_AT, t0).0, Some(Forward { from_port: 0, to: addr(B_AT) }));
        // A peer MM now sees elsewhere is learned again.
        let ops = link::snapshot_ops(2, &[snap(P0, 1, 1, 2, "192.0.2.77"), snap(P1, 1, 2, 1, A)], link::op_budget("t4")).unwrap();
        apply(&mut n, ops, t0);
        assert_eq!(send(&mut n, 1, A_AT, t0).0, None);
        // A port given after the snapshot was made is kept.
        let late = t0 + Duration::from_millis(5);
        let parts = link::snapshot_ops(3, &(0..60).map(|p| snap(P0, 1, 1, p, B)).collect::<Vec<_>>(), 300).unwrap();
        assert!(parts.len() > 1);
        let mut parts = parts.into_iter();
        apply(&mut n, vec![parts.next().unwrap()], t0);
        apply(&mut n, vec![own(21034, 2, 9)], late);
        apply(&mut n, parts.collect(), late);
        assert_eq!(n.state.owners[2].as_ref().unwrap().pid, 9);
        assert!(n.state.owners[1].is_none());
    }

    #[test]
    fn ports_and_the_node_forward_only_so_much_a_second() {
        let t0 = Instant::now();
        let mut n = introduced(t0);
        n.limits.port_packets = 3;
        send(&mut n, 1, A_AT, t0);
        assert!(send(&mut n, 0, B_AT, t0).0.is_some());
        assert!(send(&mut n, 0, B_AT, t0).0.is_some());
        assert!(send(&mut n, 0, B_AT, t0).0.is_some());
        assert!(send(&mut n, 0, B_AT, t0).0.is_none(), "port 0's fourth this second");
        assert!(send(&mut n, 1, A_AT, t0).0.is_some(), "port 1 has its own");
        assert!(send(&mut n, 0, B_AT, t0 + Duration::from_secs(1)).0.is_some(), "the next second");
        n.limits.node_packets = 1;
        assert!(send(&mut n, 1, A_AT, t0 + Duration::from_secs(2)).0.is_some());
        assert!(send(&mut n, 0, B_AT, t0 + Duration::from_secs(2)).0.is_none(), "the node's second packet");
    }

    #[test]
    fn a_full_activity_report_fits_the_link() {
        let t0 = Instant::now();
        let ports: Vec<u16> = (1..=256).collect();
        let mut n = Node::new(ports.clone(), ip("203.0.113.10"), limits(), false);
        let ops: Vec<Op> = ports.iter().map(|&p| own(p, u32::MAX, u32::MAX - u32::from(p))).collect();
        apply(&mut n, ops, t0);
        let mut link = Link::new(link::Key::new(&[1; 32]).unwrap(), "a-node-id-of-thirty-two-letters-", Side::Node, u64::MAX);
        let report = n.activity(t0, u64::MAX);
        assert_eq!(report.len(), 1 + 256usize.div_ceil(PORTS_PER_ACTIVITY));
        assert!(link.send_once(report).is_ok());
        // With the widest numbers anywhere.
        let wide = PortActivity {
            port: u16::MAX,
            gen: u32::MAX,
            idle_ms: u64::MAX,
            fwd_pkts: u64::MAX,
            drops: Drops {
                not_yet: u64::MAX,
                stranger: u64::MAX,
                over_limit: u64::MAX,
                no_player: u64::MAX,
            },
        };
        let widest = Op::Activity {
            ports: vec![wide.clone(); PORTS_PER_ACTIVITY],
            totals: None,
        };
        let totals = Op::Activity {
            ports: Vec::new(),
            totals: Some(Totals {
                fwd_pkts: u64::MAX,
                drops: wide.drops,
                link_rejects: u64::MAX,
            }),
        };
        assert!(link.send_once(vec![widest, totals]).is_ok());
        // Nothing given out: still one, for the totals (and the link's keepalive).
        assert_eq!(node().activity(t0, 0).len(), 1);
    }

    #[test]
    fn a_port_is_in_use_while_a_match_goes_through_it() {
        let t0 = Instant::now();
        let mut n = introduced(t0);
        assert_eq!(n.load(t0), (0, 0), "given out, but nothing went through yet");
        send(&mut n, 1, A_AT, t0);
        send(&mut n, 0, B_AT, t0);
        assert_eq!(n.load(t0), (2, 2));
        assert_eq!(n.load(t0 + RELAYED_FOR), (2, 0), "no player relayed lately, the ports still held for the match");
        assert_eq!(n.load(t0 + IN_USE_FOR), (0, 0));
        // A port taken back is free whatever went through it.
        send(&mut n, 0, B_AT, t0 + IN_USE_FOR);
        apply(&mut n, vec![Op::Release { port: P0, gen: 2 }], t0 + IN_USE_FOR);
        assert_eq!(n.load(t0 + IN_USE_FOR).0, 1);
    }

    #[test]
    fn info_says_the_release_first_and_how_busy_the_node_is() {
        let dir = tempfile::tempdir().unwrap();
        let mm = UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = UdpSocket::bind("127.0.0.1:0").unwrap();
        let numbers = vec![port.local_addr().unwrap().port()];
        let settings = Settings::loopback("t4", mm.local_addr().unwrap(), KEY, dir.path(), numbers);
        let node = run(&settings, &[port]);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let at = listener.local_addr().unwrap();
        let handle = node.handle();
        std::thread::spawn(move || serve_info(&listener, &handle));
        let ask = |request: &str| {
            use std::io::Read as _;
            use std::io::Write as _;
            let mut stream = std::net::TcpStream::connect(at).unwrap();
            stream.write_all(request.as_bytes()).unwrap();
            let mut answer = String::new();
            stream.read_to_string(&mut answer).unwrap();
            answer
        };
        let answer = ask("GET /api/info HTTP/1.1\r\nHost: x\r\n\r\n");
        assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
        let body = answer.split("\r\n\r\n").nth(1).unwrap();
        assert!(body.starts_with(&format!(r#"{{"version":"{}""#, crate::clients::RELEASE)), "{body}");
        let v: serde_json::Value = serde_json::from_str(body).unwrap();
        assert_eq!(
            (&v["role"], &v["linked"], &v["relay_ports_in_use"], &v["players_relayed"]),
            (&serde_json::json!("relay"), &serde_json::json!(false), &serde_json::json!(0), &serde_json::json!(0))
        );
        assert!(ask("GET /other HTTP/1.1\r\n\r\n").starts_with("HTTP/1.1 404"));
        let load = node.handle().load();
        assert_eq!((load.role, load.protocol), (Some("relay"), Some(link::PROTOCOL)));
        node.stop();
    }

    #[test]
    fn keys_and_epochs_from_their_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("k");
        std::fs::write(&path, [9u8; 32]).unwrap();
        assert_eq!(read_key(&path).unwrap(), [9; 32]);
        std::fs::write(&path, format!("{}\n", "0a".repeat(32))).unwrap();
        assert_eq!(read_key(&path).unwrap(), [10; 32]);
        std::fs::write(&path, "short").unwrap();
        assert!(read_key(&path).is_err());
        assert!(read_key(&dir.path().join("none")).is_err());
        let epochs = dir.path().join(EPOCH_FILE);
        std::fs::write(&epochs, u64::MAX.to_string()).unwrap();
        assert_eq!(boot_epoch(&epochs).unwrap(), u64::MAX, "never below the last");
        std::fs::remove_file(&epochs).unwrap();
        let first = boot_epoch(&epochs).unwrap();
        assert!(boot_epoch(&epochs).unwrap() > first);
    }

    /// A fake MM on loopback, speaking the link.
    struct Mm {
        socket: UdpSocket,
        link: Link,
        node_at: Option<SocketAddr>,
    }

    const KEY: [u8; 32] = [5; 32];

    impl Mm {
        fn new() -> Mm {
            let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
            socket.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            Mm {
                socket,
                link: Link::new(link::Key::new(&KEY).unwrap(), "t4", Side::Mm, 1_000),
                node_at: None,
            }
        }

        /// Takes datagrams (acking them) until one has an op `want` picks; with the link's change.
        fn until(&mut self, want: impl Fn(&Op) -> bool) -> (Op, link::PeerChange) {
            let mut buf = [0u8; 2048];
            loop {
                let (n, from) = self.socket.recv_from(&mut buf).expect("the node reports in time");
                self.node_at = Some(from);
                let Ok(got) = self.link.receive(&buf[..n]) else { continue };
                if let Some(reply) = got.reply {
                    self.socket.send_to(&reply, from).unwrap();
                }
                if let Some(op) = got.ops.into_iter().find(&want) {
                    return (op, got.change);
                }
            }
        }

        /// Sends ops and waits until the node has acked them all (it applies them first).
        fn push(&mut self, ops: Vec<Op>) {
            let to = self.node_at.unwrap();
            for datagram in self.link.send(ops, Instant::now()).unwrap() {
                self.socket.send_to(&datagram, to).unwrap();
            }
            let mut buf = [0u8; 2048];
            while self.link.pending() > 0 {
                let (n, _) = self.socket.recv_from(&mut buf).expect("the node acks in time");
                if let Ok(got) = self.link.receive(&buf[..n]) {
                    if let Some(reply) = got.reply {
                        self.socket.send_to(&reply, to).unwrap();
                    }
                }
            }
        }
    }

    fn player(at: &str) -> Option<UdpSocket> {
        let socket = UdpSocket::bind(at).ok()?;
        socket.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        Some(socket)
    }

    fn receive(socket: &UdpSocket) -> (Vec<u8>, SocketAddr) {
        let mut buf = [0u8; 64];
        let (n, from) = socket.recv_from(&mut buf).expect("a forwarded packet");
        (buf[..n].to_vec(), from)
    }

    /// Waits until the node has taken a packet from `peer` at port index `i` (each port has a
    /// thread of its own, so one port's packet may otherwise be read after another's sent later).
    fn taken(node: &Running, i: usize, peer: u32) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while lock(&node.shared.node).state.owners[i]
            .as_ref()
            .and_then(|o| o.peers.get(&peer))
            .and_then(|p| p.at)
            .is_none()
        {
            assert!(Instant::now() < deadline, "the node takes the packet");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn run(settings: &Settings, sockets: &[UdpSocket]) -> Running {
        let logger = Logger::root(slog::Discard, slog::o!());
        let epoch = boot_epoch(&settings.epoch_file).unwrap();
        let sockets = sockets.iter().map(|s| s.try_clone().unwrap()).collect();
        start(&logger, settings, sockets, UdpSocket::bind("127.0.0.1:0").unwrap(), epoch).unwrap()
    }

    /// MM and a node on loopback, two players' games and a stranger: the games reach each other
    /// through the node once both have sent, and again after the node restarts mid-match.
    #[test]
    fn two_games_through_a_node_and_its_restart() {
        // Each on an address of its own (all of 127/8 is this machine's on Linux).
        let (Some(a), Some(b), Some(stranger)) = (player("127.0.0.2:0"), player("127.0.0.3:0"), player("127.0.0.9:0")) else {
            eprintln!("skipped: needs 127.0.0.2, .3 and .9 on loopback");
            return;
        };
        let mut mm = Mm::new();
        let dir = tempfile::tempdir().unwrap();
        let ports: Vec<UdpSocket> = (0..2).map(|_| UdpSocket::bind("127.0.0.1:0").unwrap()).collect();
        let numbers: Vec<u16> = ports.iter().map(|s| s.local_addr().unwrap().port()).collect();
        let settings = Settings {
            node_id: "t4".into(),
            mm: mm.socket.local_addr().unwrap(),
            key: KEY,
            key_file: dir.path().join("relay-link.key"),
            epoch_file: dir.path().join(EPOCH_FILE),
            public_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            listen: IpAddr::V4(Ipv4Addr::LOCALHOST),
            listen_ports: numbers.clone(),
            ports: numbers.clone(),
            limits: limits(),
            nearby: false,
            protocols: (link::OLDEST_PROTOCOL, link::PROTOCOL),
            info: None,
        };
        let (pa, pb) = (numbers[0], numbers[1]);
        let to_a_port = SocketAddr::from((Ipv4Addr::LOCALHOST, pa));
        let to_b_port = SocketAddr::from((Ipv4Addr::LOCALHOST, pb));

        let node = run(&settings, &ports);
        let (hello, change) = mm.until(|op| matches!(op, Op::Hello { .. }));
        assert_eq!(change, link::PeerChange::First);
        let Op::Hello { ports: ranges, public_ip, .. } = hello else { unreachable!() };
        assert_eq!(public_ip, settings.public_ip);
        assert_eq!(ranges.iter().map(|&(f, l)| usize::from(l - f) + 1).sum::<usize>(), 2);
        let first_epoch = mm.link.peer_epoch().unwrap();

        // MM introduces player 1 (A, at 127.0.0.2) and player 2 (B, at 127.0.0.3).
        let table = vec![own(pa, 1, 1), own(pb, 1, 2), peer(pa, 1, 2, "127.0.0.3"), peer(pb, 1, 1, "127.0.0.2")];
        mm.push(table);
        // A's first packet goes nowhere: B hasn't sent to A's port yet. A stranger's neither.
        a.send_to(b"a1", to_b_port).unwrap();
        taken(&node, 1, 1);
        stranger.send_to(b"s1", to_a_port).unwrap();
        b.send_to(b"b1", to_a_port).unwrap();
        assert_eq!(receive(&a), (b"b1".to_vec(), to_b_port), "from B's port");
        a.send_to(b"a2", to_b_port).unwrap();
        assert_eq!(receive(&b), (b"a2".to_vec(), to_a_port), "a1 never went");
        let (relayed, _) = mm.until(|op| matches!(op, Op::Relayed { .. }));
        let Op::Relayed { a: x, b: y, .. } = relayed else { unreachable!() };
        assert_eq!((x.min(y), x.max(y)), (1, 2));

        // The node restarts mid-match: its new epoch is above the last, and MM sends its table.
        node.stop();
        let node = run(&settings, &ports);
        let (_, change) = mm.until(|op| matches!(op, Op::Hello { .. }));
        assert_eq!(change, link::PeerChange::Restarted);
        assert!(mm.link.peer_epoch().unwrap() > first_epoch);
        let snapshot: Vec<SnapOwner> = [(pa, 1, 2, "127.0.0.3"), (pb, 2, 1, "127.0.0.2")]
            .into_iter()
            .map(|(port, pid, peer, seen)| SnapOwner {
                port,
                gen: 1,
                pid,
                seen: None,
                announced: false,
                peers: vec![SnapPeer {
                    pid: peer,
                    seen: ip(seen),
                    hold_left_s: 600,
                }],
            })
            .collect();
        let budget = mm.link.budget();
        mm.push(link::snapshot_ops(1, &snapshot, budget).unwrap());
        // The addresses were lost with the restart: one packet each way, and it flows again.
        a.send_to(b"a3", to_b_port).unwrap();
        taken(&node, 1, 1);
        b.send_to(b"b2", to_a_port).unwrap();
        assert_eq!(receive(&a), (b"b2".to_vec(), to_b_port));
        a.send_to(b"a4", to_b_port).unwrap();
        assert_eq!(receive(&b), (b"a4".to_vec(), to_a_port));
        node.stop();
    }
}
