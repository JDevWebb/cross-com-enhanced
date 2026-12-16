//! Which relay carries whom: the matchmaking server's side of the relay.
//!
//! The server's own relay is the node `local`. Relay-only nodes on other machines ([`Remote`])
//! can be registered beside it: the server keeps a mirror of each one's ports (who owns each
//! port, and at which generation, and whom each port lets in), and the node holds the live table.
//! Everything that hands out relay URLs or reads them (the address echo, the URLs a player is
//! given for another, the NAT probes, sign-outs and failed joins) asks the plan, which picks the
//! node and keeps its mirror.
//!
//! The rule the plan keeps: both players of a pair must have their ports on the same node, as a
//! packet to one's port goes out of the other's port on that node (see `state`). So a pair's node
//! is decided once for both ([`pair_node`]), and a player whose game announces its relay URL (the
//! echo gave it one) is pinned to that URL's node.
//!
//! With only `local`, which is all there is until a node registers, every answer is the server's
//! own relay's, as it was before there were nodes: none of the remote rules is even computed.
//!
//! Decisions where the design left a choice:
//! - A player who can't use a remote node (on this machine, its LAN or a VPN, a non-public seen
//!   address, or a relayed network such as WARP, which a node can't tell apart by address) is
//!   always carried by `local`. A player the server doesn't know an address for counts as one.
//! - A remote node is used only while it's healthy (heard within [`HEALTHY_FOR`]) and has room
//!   for the pair. Otherwise the next healthy node with room, in registration order, then
//!   `local`. `local` is never skipped for being full: it warns, as it always did.
//! - A URL at a node's address and the player's port there is the player's relay URL even while
//!   the node is down: its game still announces it.
//! - What the server tells nodes is queued per node as link ops ([`Remote::take_ops`]), and
//!   handed at once to the push hook when there is one ([`set_push`]), before the caller goes on.
//! - Players are relayed after a failed join only while there is a relay (as before).
//! - A player's home (the node the echo pins it to) is chosen by `choice` from its address, then
//!   kept down by the safety valve ([`valve`]) to the node of a friend, squadmate or session mate
//!   pinned elsewhere, and kept as long as that node is up, however often its game asks: a game
//!   announces the URL it was told, and a friend coming online mustn't move it. A player forced
//!   onto a node (testing) skips the valve and `relay_all`, but not the rule that a player who
//!   can't use a remote node stays on `local`, which `pair` keeps too.
//! - A pair neither of whom is pinned meets on the node both would be homed on, else `local`.

// Some of the remote side is reached only by tests and the link server.
#![allow(dead_code)]

use std::collections::HashMap;
use std::collections::HashSet;
use std::fmt;
use std::net::IpAddr;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::time::Duration;
use std::time::Instant;

use quazal::rmc::types::StationURL;
use slog::info;
use slog::warn;
use slog::Logger;

use super::choice::Choice;
use super::choice::Why;
use super::echo_player;
use super::relayed_network;
use super::state::Owner;
use super::state::State;
use super::state::OWNER_IDLE;
use super::state::PEER_HOLDS;
use super::Relay;
use super::AFTER_FAILED_JOIN;
use super::FULL_EVERY;
use crate::link::Op;
use crate::link::PortGens;
use crate::link::SnapOwner;
use crate::link::SnapPeer;
use crate::sessions::Sessions;

/// How long after its last report a node counts as up: tolerance for several dropped reports on
/// a long or lossy link.
pub const HEALTHY_FOR: Duration = Duration::from_secs(30);
/// How often a node reports its ports' activity.
pub const REPORT_EVERY: Duration = Duration::from_secs(5);
/// How long a remote port's player must have been quiet, by the node's last report, before the
/// server gives the port to another: [`OWNER_IDLE`], and two reports' worth of margin, as a
/// report may be late.
pub const RECLAIM_AFTER: Duration = Duration::from_secs(OWNER_IDLE.as_secs() + 2 * REPORT_EVERY.as_secs());
/// The most ops queued for a node that nobody takes; past it, the node needs a snapshot.
const MAX_OUTBOX: usize = crate::link::MAX_PENDING;
/// The owner a remote port is held for after the node refused its reassignment: the node's own
/// player, whom the server no longer knows there. No account has it.
pub const HELD: u32 = 0;
/// The most pairs whose relay is remembered for the connection records.
const MAX_CARRIERS: usize = 10_000;

/// A relay node: the server's own relay, or one on another machine, by its id.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum NodeId {
    Local,
    Remote(String),
}

impl fmt::Display for NodeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            NodeId::Local => f.write_str("local"),
            NodeId::Remote(id) => f.write_str(id),
        }
    }
}

/// One player of a pair, as [`pair_node`] weighs it.
#[derive(Debug, Clone, Copy)]
pub struct Player<'a> {
    pub pid: u32,
    /// The node its game announces its relay URL at, if the echo gave it one.
    pub pin: Option<&'a NodeId>,
    /// It can't use a remote node (see the module's notes).
    pub local_only: bool,
}

/// The node a pair goes through, and whether it had to be.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pairing {
    pub node: NodeId,
    /// Only `local` will do (a player can't use a remote node).
    pub strict: bool,
    /// The two were pinned to different nodes (or one can't leave `local` and the other is
    /// pinned elsewhere): the lower pid's node first.
    pub conflict: Option<(NodeId, NodeId)>,
}

/// The node `a` and `b` meet on, the same whichever is `a`:
/// 1. either can't use a remote node: `local` (a conflict if the other is pinned elsewhere);
/// 2. one is pinned: its node;
/// 3. both pinned to the same node: that node;
/// 4. pinned to different nodes: the host's (`host`, asked only then), else the lower pid's;
/// 5. neither pinned: `unpinned` (the node nearest both; `local` until regions are known).
pub fn pair_node(a: Player<'_>, b: Player<'_>, host: impl FnOnce() -> Option<u32>, unpinned: &NodeId) -> Pairing {
    let (lo, hi) = if a.pid <= b.pid { (a, b) } else { (b, a) };
    let local = NodeId::Local;
    let conflict = |x: Option<&NodeId>, y: Option<&NodeId>| Some((x.unwrap_or(&local).clone(), y.unwrap_or(&local).clone()));
    if lo.local_only || hi.local_only {
        let remote_pin = |p: Player<'_>| p.pin.is_some_and(|n| *n != NodeId::Local);
        let clash = (lo.local_only && remote_pin(hi)) || (hi.local_only && remote_pin(lo));
        return Pairing {
            node: NodeId::Local,
            strict: true,
            conflict: if clash { conflict(lo.pin, hi.pin) } else { None },
        };
    }
    let (node, clash) = match (lo.pin, hi.pin) {
        (Some(n), None) | (None, Some(n)) => (n.clone(), false),
        (Some(x), Some(y)) if x == y => (x.clone(), false),
        (Some(x), Some(y)) => match host() {
            Some(h) if h == hi.pid => (y.clone(), true),
            _ => (x.clone(), true),
        },
        (None, None) => (unpinned.clone(), false),
    };
    Pairing {
        node,
        strict: false,
        conflict: if clash { conflict(lo.pin, hi.pin) } else { None },
    }
}

/// The node a player is pinned to at the echo, when the server would put it on `wanted`: only
/// while no player close to it (a friend, a squadmate, a member of its session, as `related`'s
/// pins) is pinned to another node, so a party doesn't end up split over two nodes. Else the
/// node of such a player; with `relay_all` (testing), `local`.
pub fn valve(wanted: &NodeId, all: bool, related: &[NodeId]) -> NodeId {
    if all {
        return NodeId::Local;
    }
    // A player whose own choice is `local` follows a friend or session mate to a node too: the
    // pair's games reconnect at the URLs they announced, so both must be homed on one node.
    // (Players who can't use a node at all never get here: see `home`.)
    related.iter().find(|n| *n != wanted).unwrap_or(wanted).clone()
}

/// A relay node on another machine, as the server mirrors it.
pub struct Remote {
    pub id: String,
    /// The address players reach it at.
    pub address: IpAddr,
    ports: Vec<u16>,
    /// Who owns each port and whom it lets in. `used` is the later of the last introduction and
    /// the last traffic the node reported.
    mirror: State,
    gens: PortGens,
    /// When it last reported.
    heard: Option<Instant>,
    /// What it must be told, until it's taken.
    outbox: Vec<Op>,
    /// The outbox overflowed: only a snapshot brings the node back in step.
    pub needs_snapshot: bool,
}

impl Remote {
    fn new(id: &str, address: IpAddr, ports: Vec<u16>) -> Self {
        Self {
            id: id.to_owned(),
            address,
            mirror: State::new(ports.len()),
            ports,
            gens: PortGens::default(),
            heard: None,
            outbox: Vec::new(),
            needs_snapshot: false,
        }
    }

    fn up(&self, now: Instant) -> bool {
        self.heard.is_some_and(|at| now.saturating_duration_since(at) < HEALTHY_FOR)
    }

    fn push(&mut self, op: Op) {
        if self.outbox.len() >= MAX_OUTBOX {
            self.outbox.clear();
            self.needs_snapshot = true;
        }
        self.outbox.push(op);
    }

    /// The ops the node hasn't been given yet.
    pub fn take_ops(&mut self) -> Vec<Op> {
        std::mem::take(&mut self.outbox)
    }

    /// `pid`'s port here, if it has one.
    pub fn port_of(&self, pid: u32) -> Option<u16> {
        self.mirror.port_of.get(&pid).map(|&i| self.ports[i])
    }

    /// The ports free or quiet long enough to be given again.
    fn room(&self) -> usize {
        self.mirror.owners.iter().filter(|o| o.as_ref().is_none_or(|o| o.used.elapsed() > RECLAIM_AFTER)).count()
    }

    /// `pid`'s port index, giving it one if it has none (and telling the node): a free one, or
    /// the quietest past [`RECLAIM_AFTER`].
    fn allocate(&mut self, pid: u32) -> Option<usize> {
        if let Some(&i) = self.mirror.port_of.get(&pid) {
            return Some(i);
        }
        if self.room() == 0 {
            self.mirror.turned_away = self.mirror.turned_away.saturating_add(1);
            return None;
        }
        // The quietest player past `RECLAIM_AFTER` is past `OWNER_IDLE` too: `port_for` takes it.
        let i = self.mirror.port_for(pid)?;
        let port = self.ports[i];
        let gen = self.gens.bump(port);
        self.push(Op::Own {
            port,
            gen,
            pid,
            seen: None,
            announced: false,
            rvcid: None,
        });
        Some(i)
    }

    /// Lets `peer`, seen at `seen`, send to `owner`'s port (given one if it has none): the port.
    pub fn introduce(&mut self, owner: u32, peer: u32, seen: IpAddr) -> Option<u16> {
        if owner == peer {
            return None;
        }
        let i = self.allocate(owner)?;
        if !self.mirror.let_in(i, peer, seen) {
            return None;
        }
        let port = self.ports[i];
        self.push(Op::Peer {
            port,
            gen: self.gens.current(port).unwrap_or(0),
            peer_pid: peer,
            seen,
            rvcid: None,
            hold_s: u32::try_from(PEER_HOLDS.as_secs()).unwrap_or(crate::link::MAX_HOLD_S),
        });
        Some(port)
    }

    /// `pid`'s relay URL's address here, for the echo to tell its game (seen at `seen`).
    pub fn own(&mut self, pid: u32, seen: IpAddr) -> Option<SocketAddr> {
        let i = self.allocate(pid)?;
        if let Some(owner) = self.mirror.owners[i].as_mut() {
            owner.used = Instant::now();
            owner.seen = Some(seen);
            owner.announced = Some(self.address);
        }
        let port = self.ports[i];
        self.push(Op::Own {
            port,
            gen: self.gens.current(port).unwrap_or(0),
            pid,
            seen: Some(seen),
            announced: true,
            rvcid: None,
        });
        Some(SocketAddr::new(self.address, port))
    }

    /// `pid` signed out: its port is free, it's let in nowhere, and the node is told if it had
    /// anything of it.
    pub fn gone(&mut self, pid: u32) {
        let known = self.mirror.port_of.contains_key(&pid) || self.mirror.owners.iter().flatten().any(|o| o.peers.contains_key(&pid));
        if known {
            self.mirror.gone(pid);
            self.push(Op::Gone { pid });
        }
    }

    /// The node reported `port` (at `gen`) quiet for `idle`: its player counts as heard then,
    /// unless the server introduced someone since. A report for an older owner is ignored.
    pub fn report_idle(&mut self, port: u16, gen: u32, idle: Duration) {
        let Some(i) = self.ports.iter().position(|&p| p == port) else { return };
        // A held port's player is the node's, of the gen before the one it refused.
        let held = self.mirror.owners[i].as_ref().is_some_and(|o| o.pid == HELD);
        let current = self.gens.current(port);
        if current != Some(gen) && !(held && current.is_some_and(|c| gen < c)) {
            return;
        }
        if let (Some(owner), Some(at)) = (self.mirror.owners[i].as_mut(), Instant::now().checked_sub(idle)) {
            owner.used = owner.used.max(at);
        }
    }

    /// The node refused `port`'s reassignment to `gen` (its last owner was still in a match):
    /// the new owner has no port here, and the next allocation finds it another. The port stays
    /// held for the node's own player ([`HELD`]), listed in snapshots at `gen` (which the node
    /// skips, so it never frees the port under a match), until the node reports it quiet past
    /// [`RECLAIM_AFTER`]. The next `Own` of the port has a higher gen.
    pub fn refused(&mut self, port: u16, gen: u32) {
        let Some(i) = self.ports.iter().position(|&p| p == port) else { return };
        if self.gens.current(port) != Some(gen) {
            return;
        }
        if let Some(owner) = self.mirror.owners[i].take() {
            self.mirror.port_of.remove(&owner.pid);
        }
        self.mirror.owners[i] = Some(Owner::new(HELD));
    }

    /// Whether port `port` is held for the node's own player (see [`Remote::refused`]).
    pub fn held(&self, port: u16) -> bool {
        self.ports
            .iter()
            .position(|&p| p == port)
            .and_then(|i| self.mirror.owners[i].as_ref())
            .is_some_and(|o| o.pid == HELD)
    }

    /// The ports given out (held ones too).
    pub fn in_use(&self) -> usize {
        self.mirror.owners.iter().flatten().count()
    }

    /// The players whose games announce their relay URL here (the echo pinned them).
    pub fn pinned(&self) -> usize {
        self.mirror.owners.iter().flatten().filter(|o| o.announced.is_some()).count()
    }

    pub fn ports(&self) -> &[u16] {
        &self.ports
    }

    /// Makes port `port`'s player look quiet for `quiet` (as a stale report would).
    #[cfg(test)]
    pub fn make_quiet(&mut self, port: u16, quiet: Duration) {
        let i = self.ports.iter().position(|&p| p == port).expect("a port of the node's");
        if let (Some(owner), Some(at)) = (self.mirror.owners[i].as_mut(), Instant::now().checked_sub(quiet)) {
            owner.used = at;
        }
    }

    /// The whole mirror, for a snapshot.
    pub fn snapshot(&self) -> Vec<SnapOwner> {
        self.mirror
            .owners
            .iter()
            .enumerate()
            .filter_map(|(i, o)| o.as_ref().map(|o| (self.ports[i], o)))
            .map(|(port, o)| SnapOwner {
                port,
                gen: self.gens.current(port).unwrap_or(0),
                pid: o.pid,
                seen: o.seen,
                announced: o.announced.is_some(),
                peers: o
                    .peers
                    .iter()
                    .filter_map(|(pid, p)| {
                        // At most `PEER_HOLDS` (600 s), as every hold the server gives.
                        let left = PEER_HOLDS.checked_sub(p.heard.elapsed())?;
                        Some(SnapPeer {
                            pid: *pid,
                            seen: p.seen,
                            hold_left_s: u32::try_from(left.as_secs()).unwrap_or(u32::MAX),
                        })
                    })
                    .collect(),
            })
            .collect()
    }

    /// Players turned away for want of a port since the last call, at most every [`FULL_EVERY`].
    fn full_to_tell(&mut self) -> Option<u32> {
        let due = self.mirror.told_full.is_none_or(|at| at.elapsed() >= FULL_EVERY);
        if self.mirror.turned_away == 0 || !due {
            return None;
        }
        self.mirror.told_full = Some(Instant::now());
        Some(std::mem::take(&mut self.mirror.turned_away))
    }
}

/// The remote nodes, in the order they registered.
#[derive(Default)]
pub struct Nodes {
    remotes: Vec<Remote>,
}

impl Nodes {
    /// Adds a node, or moves one already known to `address` and `ports` (forgetting its mirror if
    /// its ports changed).
    pub fn register(&mut self, id: &str, address: IpAddr, ports: Vec<u16>) {
        match self.remotes.iter_mut().find(|r| r.id == id) {
            Some(r) if r.ports == ports => r.address = address,
            Some(r) => {
                // Its gens go on: a gen is never used twice for a port.
                let gens = std::mem::take(&mut r.gens);
                *r = Remote::new(id, address, ports);
                r.gens = gens;
            }
            None => self.remotes.push(Remote::new(id, address, ports)),
        }
    }

    /// The nodes, in the order they registered.
    pub fn iter(&self) -> impl Iterator<Item = &Remote> {
        self.remotes.iter()
    }

    pub fn is_empty(&self) -> bool {
        self.remotes.is_empty()
    }

    pub fn get(&self, id: &str) -> Option<&Remote> {
        self.remotes.iter().find(|r| r.id == id)
    }

    pub fn get_mut(&mut self, id: &str) -> Option<&mut Remote> {
        self.remotes.iter_mut().find(|r| r.id == id)
    }

    /// The node reported at `now`.
    pub fn heard(&mut self, id: &str, now: Instant) {
        if let Some(r) = self.get_mut(id) {
            r.heard = Some(now);
        }
    }

    /// The node is down from now on, until it's heard again (it can no longer link).
    pub fn down(&mut self, id: &str) {
        if let Some(r) = self.get_mut(id) {
            r.heard = None;
        }
    }

    pub fn is_up(&self, id: &str, now: Instant) -> bool {
        self.get(id).is_some_and(|r| r.up(now))
    }

    /// Whether any node is up.
    pub fn any_up(&self, now: Instant) -> bool {
        self.remotes.iter().any(|r| r.up(now))
    }

    /// The node whose relay URL for `pid` is at `ip` and `port`, if one's is.
    pub fn owner_of(&self, pid: u32, ip: IpAddr, port: u16) -> Option<&str> {
        let ip = ip.to_canonical();
        self.remotes
            .iter()
            .find(|r| r.address.to_canonical() == ip && r.port_of(pid) == Some(port))
            .map(|r| r.id.as_str())
    }

    /// Whether node `id` is up and could give each of `pids` a port.
    fn fits(&self, id: &str, pids: &[u32], now: Instant) -> bool {
        self.get(id)
            .is_some_and(|r| r.up(now) && pids.iter().filter(|p| r.port_of(**p).is_none()).count() <= r.room())
    }

    /// Where a pair (or a player) decided onto `node` goes: there when it can be; else, unless
    /// `strict`, the next node up with room, then `local` (when there is one, `has_local`).
    pub fn settle(&self, node: &NodeId, strict: bool, has_local: bool, pids: &[u32], now: Instant) -> Option<NodeId> {
        if let NodeId::Remote(id) = node {
            if !strict && self.fits(id, pids, now) {
                return Some(node.clone());
            }
        }
        if has_local && (strict || *node == NodeId::Local || !self.remotes.iter().any(|r| self.fits(&r.id, pids, now))) {
            return Some(NodeId::Local);
        }
        if strict {
            return None;
        }
        self.remotes.iter().find(|r| self.fits(&r.id, pids, now)).map(|r| NodeId::Remote(r.id.clone()))
    }

    /// `pid` signed out, everywhere.
    pub fn gone(&mut self, pid: u32) {
        for r in &mut self.remotes {
            r.gone(pid);
        }
    }

    /// Each node's ops not taken yet.
    fn take_all(&mut self) -> Vec<(String, Vec<Op>)> {
        self.remotes.iter_mut().filter(|r| !r.outbox.is_empty()).map(|r| (r.id.clone(), r.take_ops())).collect()
    }
}

type Push = Box<dyn Fn(&str, Vec<Op>) + Send + Sync>;
/// A lookup by a player's pid.
type ByPid<T> = Box<dyn Fn(u32) -> T + Send + Sync>;

/// The relays and who's on which.
pub struct Plan {
    /// The server's own relay, when it's serving.
    local: Option<Arc<Relay>>,
    sessions: Arc<Sessions>,
    /// Whether every player is told its relay URL by the address echo, not only those whose
    /// routers need it.
    all: bool,
    nodes: Mutex<Nodes>,
    /// The node each player's game announces its relay URL at (the echo told it).
    pins: Mutex<HashMap<u32, NodeId>>,
    /// Players relayed since a join of theirs failed or their games reached each other through
    /// the relay, and when.
    /// Pairs of players whose games need the relay (they couldn't reach each other, or did
    /// through it), by pair: a player is never pulled onto the relay for its other pairs.
    needing: Mutex<HashMap<(u32, u32), Instant>>,
    /// Pairs whose pins conflicted, told once each.
    conflicts: Mutex<HashSet<(u32, u32)>>,
    /// The node each conflicting pair was last carried by (to tell when it changes).
    decided: Mutex<HashMap<(u32, u32), String>>,
    /// The node each pair neither of whom is pinned meets on, by the pair with the lower pid
    /// first.
    unpinned: Mutex<HashMap<(u32, u32), NodeId>>,
    /// The relay each pair's games last reached each other through, and when (for the
    /// connection records), by the pair with the lower pid first.
    carriers: Mutex<HashMap<(u32, u32), (NodeId, Instant)>>,
    push: OnceLock<Push>,
    /// Which node is whose home (none: everyone's is `local`).
    choice: OnceLock<Choice>,
    /// A player's friends and squadmates (besides its session mates), for the valve.
    related: OnceLock<ByPid<Vec<u32>>>,
    /// A player's account name, for players forced onto a node by name.
    names: OnceLock<ByPid<Option<String>>>,
    logger: Logger,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// A relay URL handed out, and the node it's on.
pub struct RelayUrl {
    pub url: StationURL,
    pub node: NodeId,
}

impl RelayUrl {
    /// Whether `url`, one of `pid`'s, is this one already (its game announces it itself).
    #[must_use]
    pub fn is(&self, pid: u32, url: &StationURL) -> bool {
        match &self.node {
            NodeId::Local => url.port == self.url.port && owns_locally(pid, url),
            NodeId::Remote(_) => url.port == self.url.port && same_ip(&url.address, &self.url.address),
        }
    }
}

fn same_ip(a: &str, b: &str) -> bool {
    match (a.parse::<IpAddr>(), b.parse::<IpAddr>()) {
        (Ok(a), Ok(b)) => a.to_canonical() == b.to_canonical(),
        _ => false,
    }
}

impl Plan {
    pub fn new(local: Option<Arc<Relay>>, sessions: Arc<Sessions>, all: bool, logger: Logger) -> Self {
        Self {
            local,
            sessions,
            all,
            nodes: Mutex::new(Nodes::default()),
            pins: Mutex::new(HashMap::new()),
            needing: Mutex::new(HashMap::new()),
            conflicts: Mutex::new(HashSet::new()),
            decided: Mutex::new(HashMap::new()),
            unpinned: Mutex::new(HashMap::new()),
            carriers: Mutex::new(HashMap::new()),
            push: OnceLock::new(),
            choice: OnceLock::new(),
            related: OnceLock::new(),
            names: OnceLock::new(),
            logger,
        }
    }

    /// The registry of remote nodes.
    pub fn nodes(&self) -> std::sync::MutexGuard<'_, Nodes> {
        lock(&self.nodes)
    }

    fn no_remotes(&self) -> bool {
        self.nodes().is_empty()
    }

    /// Sets what node ops are handed to as they're made (the link server's sender). It runs on
    /// the thread that made them, before that thread answers its player, so it must not block;
    /// it's called with none of the plan's locks held. Once only.
    pub fn set_push(&self, push: impl Fn(&str, Vec<Op>) + Send + Sync + 'static) {
        let _ = self.push.set(Box::new(push));
    }

    /// Sets which node is whose home. Once only.
    pub fn set_choice(&self, choice: Choice) {
        let _ = self.choice.set(choice);
    }

    /// Sets where a player's friends and squadmates are looked up (for the safety valve). Once
    /// only.
    pub fn set_related(&self, related: impl Fn(u32) -> Vec<u32> + Send + Sync + 'static) {
        let _ = self.related.set(Box::new(related));
    }

    /// Sets where a player's account name is looked up (for players forced by name). Once only.
    pub fn set_names(&self, names: impl Fn(u32) -> Option<String> + Send + Sync + 'static) {
        let _ = self.names.set(Box::new(names));
    }

    /// The node `pid`, seen at `seen`, would be homed on by its address or by force, before the
    /// valve and the nodes' health; none without a choice.
    fn wanted(&self, pid: u32, seen: IpAddr) -> Option<(NodeId, Why)> {
        let choice = self.choice.get()?;
        if let Some(node) = choice.forced(Some(seen), || self.names.get().and_then(|names| names(pid))) {
            return Some((node, Why::Forced));
        }
        Some(choice.wanted(seen))
    }

    /// Hands every node's queued ops to the push hook now.
    pub fn push_queued(&self) {
        self.flush();
    }

    /// Hands every node's queued ops to the push hook, if there is one.
    fn flush(&self) {
        let Some(push) = self.push.get() else { return };
        let batches = self.nodes().take_all();
        for (id, ops) in batches {
            push(&id, ops);
        }
    }

    /// Whether any relay can carry a player: the server's own, or a node that's up.
    pub fn available(&self, now: Instant) -> bool {
        self.local.is_some() || self.nodes().any_up(now)
    }

    /// Whether `pid` (seen at `seen`) must stay on `local`.
    fn local_only(pid: u32, seen: Option<IpAddr>) -> bool {
        seen.is_none_or(|ip| !crate::here::is_public(ip) || relayed_network(ip).is_some()) || crate::here::player_on_machine(pid)
    }

    /// The node `a` and `b` (seen at `a_seen` and `b_seen`) meet on, if any can carry them.
    pub fn pair(&self, a: u32, a_seen: Option<IpAddr>, b: u32, b_seen: Option<IpAddr>, now: Instant) -> Option<NodeId> {
        if self.no_remotes() {
            return self.local.is_some().then_some(NodeId::Local);
        }
        let (pin_a, pin_b) = {
            let pins = lock(&self.pins);
            (pins.get(&a).cloned(), pins.get(&b).cloned())
        };
        let pa = Player {
            pid: a,
            pin: pin_a.as_ref(),
            local_only: Self::local_only(a, a_seen),
        };
        let pb = Player {
            pid: b,
            pin: pin_b.as_ref(),
            local_only: Self::local_only(b, b_seen),
        };
        // Neither pinned: the node both would be homed on, else `local`; the same for the pair
        // while that node is up, so a node filling between the two directions doesn't split it.
        let key = (a.min(b), a.max(b));
        let free = pa.pin.is_none() && pb.pin.is_none() && !pa.local_only && !pb.local_only;
        if free {
            let kept = lock(&self.unpinned).get(&key).cloned();
            if let Some(kept) = kept {
                let up = match &kept {
                    NodeId::Local => self.local.is_some(),
                    NodeId::Remote(id) => self.nodes().is_up(id, now),
                };
                if up {
                    return Some(kept);
                }
            }
        }
        let unpinned = if free {
            let wanted = |pid: u32, seen: Option<IpAddr>| seen.and_then(|ip| self.wanted(pid, ip)).map(|(node, _)| node);
            match (wanted(a, a_seen), wanted(b, b_seen)) {
                (Some(x), Some(y)) if x == y => x,
                _ => NodeId::Local,
            }
        } else {
            NodeId::Local
        };
        let pairing = pair_node(pa, pb, || self.host_of(a, b), &unpinned);
        let node = self.nodes().settle(&pairing.node, pairing.strict, self.local.is_some(), &[a, b], now);
        if let (true, Some(node)) = (free, &node) {
            let mut kept = lock(&self.unpinned);
            if kept.len() >= MAX_CARRIERS {
                kept.clear();
            }
            kept.insert(key, node.clone());
        }
        if let Some((x, y)) = &pairing.conflict {
            let carried = node.as_ref().map_or_else(|| "none".to_owned(), ToString::to_string);
            if lock(&self.conflicts).insert(key) {
                info!(self.logger, "relay_conflict {:#x} {:#x} {x} {y}: carried by {carried}", key.0, key.1);
            }
            // The node of a pair with pins that conflict is worked out again at every call, from
            // who the host is then (which isn't always known: a session being made or torn down):
            // told when it changes, or a pair would move between nodes without a word.
            let mut decided = lock(&self.decided);
            if decided.len() >= MAX_CARRIERS {
                decided.clear();
            }
            if decided.insert(key, carried.clone()).is_some_and(|before| before != carried) {
                info!(
                    self.logger,
                    "relay_conflict {:#x} {:#x}: now carried by {carried} (host {:?})",
                    key.0,
                    key.1,
                    self.host_of(a, b)
                );
            }
        }
        node
    }

    /// The host of a pair whose pins conflict: the one hosting a session the other is in, chose
    /// or is invited to; else, when only one of them hosts a session a search offers, that one.
    /// A search hands out the host's URLs before the searcher has chosen its session: without
    /// the second rule that pair went to the lower pid's node then (a port there for nothing,
    /// and the conflict logged as carried by it), and to the host's from the join on.
    fn host_of(&self, a: u32, b: u32) -> Option<u32> {
        self.sessions
            .host_between(a, b)
            .or_else(|| match (self.sessions.hosts_public(a), self.sessions.hosts_public(b)) {
                (true, false) => Some(a),
                (false, true) => Some(b),
                _ => None,
            })
    }

    /// Every relay address and port `pid` has now, on the server's own relay (as a game reaching
    /// the server from `client` finds it) and on each node: the ports it was given for the pairs
    /// it is in. Nothing is allocated.
    pub fn relay_addresses(&self, pid: u32, client: IpAddr) -> Vec<(IpAddr, u16)> {
        let mut all = Vec::new();
        if let Some(relay) = &self.local {
            if let Some(port) = relay.port_of(pid) {
                all.push((relay.server_for(client), port));
            }
        }
        all.extend(self.nodes().remotes.iter().filter_map(|r| r.port_of(pid).map(|port| (r.address, port))));
        all
    }

    /// Whether `url` is `pid`'s relay URL on any node.
    pub fn owns(&self, pid: u32, url: &StationURL) -> bool {
        self.local.as_ref().is_some_and(|relay| relay.owns(pid, url)) || self.owns_remotely(pid, url)
    }

    fn owns_remotely(&self, pid: u32, url: &StationURL) -> bool {
        url.address.parse::<IpAddr>().is_ok_and(|ip| self.nodes().owner_of(pid, ip, url.port).is_some())
    }

    /// `owner`'s relay URL for `peer` (seen at `seen`, its game reaching the server from
    /// `client`), on their pair's node: `template` at the node's address and `owner`'s port.
    pub fn url(&self, owner: u32, peer: u32, seen: IpAddr, client: IpAddr, template: &StationURL) -> Option<RelayUrl> {
        let owner_seen = if self.no_remotes() { None } else { self.sessions.seen(owner) };
        let node = self.pair(owner, owner_seen, peer, Some(seen), Instant::now())?;
        self.url_on(&node, owner, peer, seen, client, template)
    }

    fn url_on(&self, node: &NodeId, owner: u32, peer: u32, seen: IpAddr, client: IpAddr, template: &StationURL) -> Option<RelayUrl> {
        match node {
            NodeId::Local => self
                .local
                .as_ref()?
                .url(owner, peer, seen, client, template)
                .map(|url| RelayUrl { url, node: NodeId::Local }),
            NodeId::Remote(id) => {
                let at = {
                    let mut nodes = self.nodes();
                    let remote = nodes.get_mut(id)?;
                    let port = remote.introduce(owner, peer, seen);
                    if port.is_none() {
                        self.tell_if_full(remote);
                    }
                    port.map(|port| (remote.address, port))
                };
                self.flush();
                let (address, port) = at?;
                let mut url = template.clone();
                url.address = address.to_string();
                url.port = port;
                Some(RelayUrl { url, node: node.clone() })
            }
        }
    }

    fn tell_if_full(&self, remote: &mut Remote) {
        if let Some(n) = remote.full_to_tell() {
            warn!(
                self.logger,
                "Relay node {} full: {n} player(s) needed a port while all {} were in use, and weren't relayed there",
                remote.id,
                remote.ports.len()
            );
        }
    }

    /// A NAT probe of `other` (seen at `other_seen`, reaching the server from `other_client`)
    /// for `caller` (seen at `caller_seen`): `other`'s port lets `caller` in, and `caller`'s
    /// relay URL for `other`, on their pair's node.
    pub fn probe(&self, caller: u32, caller_seen: IpAddr, other: u32, other_seen: IpAddr, other_client: IpAddr, template: Option<&StationURL>) -> Option<StationURL> {
        let node = self.pair(caller, Some(caller_seen), other, Some(other_seen), Instant::now())?;
        match &node {
            NodeId::Local => {
                let relay = self.local.as_ref()?;
                relay.introduce(other, caller, caller_seen);
                relay.url(caller, other, other_seen, other_client, template?)
            }
            NodeId::Remote(id) => {
                if let Some(remote) = self.nodes().get_mut(id) {
                    if remote.introduce(other, caller, caller_seen).is_none() {
                        self.tell_if_full(remote);
                    }
                }
                let url = template.and_then(|t| self.url_on(&node, caller, other, other_seen, other_client, t));
                self.flush();
                url.map(|r| r.url)
            }
        }
    }

    /// `a`'s and `b`'s games reached each other through `node`'s relay.
    pub fn relayed_by(&self, a: u32, b: u32, node: NodeId) {
        let mut carriers = lock(&self.carriers);
        if carriers.len() >= MAX_CARRIERS {
            carriers.retain(|_, (_, at)| at.elapsed() < AFTER_FAILED_JOIN);
            if carriers.len() >= MAX_CARRIERS {
                return;
            }
        }
        carriers.insert((a.min(b), a.max(b)), (node, Instant::now()));
    }

    /// The relay `a`'s and `b`'s games last reached each other through, if they did since both
    /// signed in. (A relay port forwards a pair's first packet once, and its later matches go on
    /// through it: only the first is reported.)
    pub fn carrier(&self, a: u32, b: u32) -> Option<NodeId> {
        lock(&self.carriers).get(&(a.min(b), a.max(b))).map(|(node, _)| node.clone())
    }

    /// `a` and `b` need the relay between them: told once, with `why`. Only that pair: each
    /// goes on playing its other pairs directly unless they need the relay too.
    pub fn needs(&self, logger: &Logger, a: u32, b: u32, why: &str) {
        let mut needing = lock(&self.needing);
        needing.retain(|_, at| at.elapsed() < AFTER_FAILED_JOIN);
        if needing.len() >= MAX_CARRIERS {
            return;
        }
        if needing.insert((a.min(b), a.max(b)), Instant::now()).is_none() && !self.all {
            info!(logger, "{a:#x} and {b:#x} {why}: the relay carries their games from their next lobby");
        }
    }

    /// Whether the pair `a`, `b` is carried by the relay (and its games given the relay route
    /// alone): it was before (see [`Plan::needs`]), or either player can't be reached directly:
    /// a router that needs it (see [`Plan::echo`]), a relayed network, a LAN or VPN address.
    /// Every other pair plays directly, whoever else the players are paired with.
    pub fn pair_relayed(&self, a: u32, b: u32) -> bool {
        if self.all {
            return true;
        }
        let key = (a.min(b), a.max(b));
        if lock(&self.needing).get(&key).is_some_and(|at| at.elapsed() < AFTER_FAILED_JOIN) {
            return true;
        }
        let pins = lock(&self.pins);
        [a, b].into_iter().any(|pid| {
            // A player the address echo gave its relay URL: its game announces the relay as its
            // own address (so what the server sees of it is no longer where it really is).
            pins.contains_key(&pid)
                || self.sessions.needs_relay(pid)
                || self.sessions.seen(pid).is_none_or(|ip| !crate::here::is_public(ip) || relayed_network(ip).is_some())
                || crate::here::player_on_machine(pid)
        })
    }

    /// Whether the pins of `a` and `b` conflicted (see [`pair_node`]) since both signed in.
    pub fn conflicted(&self, a: u32, b: u32) -> bool {
        lock(&self.conflicts).contains(&(a.min(b), a.max(b)))
    }

    /// The node a player whose game is told its relay URL by the echo is pinned to (see the
    /// module's notes): the node it's pinned to already while that's up; else its home by
    /// `choice` (forced, or by its address and then the [`valve`]); `local` for a player who
    /// can't use a remote node, and with `relay_all` for all but those forced.
    fn home(&self, pid: u32, seen: IpAddr) -> Option<NodeId> {
        if self.no_remotes() {
            return self.local.is_some().then_some(NodeId::Local);
        }
        let now = Instant::now();
        let has_local = self.local.is_some();
        if Self::local_only(pid, Some(seen)) {
            return self.nodes().settle(&NodeId::Local, true, has_local, &[pid], now);
        }
        let pinned = lock(&self.pins).get(&pid).cloned();
        if let Some(pinned) = &pinned {
            let up = match pinned {
                NodeId::Local => has_local,
                NodeId::Remote(id) => self.nodes().is_up(id, now),
            };
            // A pin from an earlier match is stale once someone in this player's session is
            // pinned elsewhere: the games reconnect at the URLs they announce, so the pair must
            // announce on one node, the host's (a host keeps its pin: its mates follow it). (A player forced onto a node, for testing, stays there.)
            let stale = up && !matches!(self.wanted(pid, seen), Some((_, Why::Forced))) && {
                let pins = lock(&self.pins);
                self.sessions
                    .mates(pid)
                    .iter()
                    .filter(|&&m| m != pid && self.host_of(pid, m) != Some(pid))
                    .filter_map(|m| pins.get(m))
                    .any(|n| n != pinned)
            };
            if up && !stale {
                return Some(pinned.clone());
            }
        }
        let (node, strict, why) = match self.wanted(pid, seen) {
            Some((node, Why::Forced)) => (node, false, Why::Forced.to_string()),
            Some((_, why)) if self.all => (NodeId::Local, true, format!("{why}, but relay_all")),
            Some((wanted, why)) => {
                let mut related = self.sessions.mates(pid);
                if let Some(friends) = self.related.get() {
                    related.extend(friends(pid));
                }
                let pins: Vec<NodeId> = {
                    let pins = lock(&self.pins);
                    related.iter().filter(|&&p| p != pid).filter_map(|p| pins.get(p).cloned()).collect()
                };
                let node = valve(&wanted, false, &pins);
                let why = if node == wanted {
                    why.to_string()
                } else {
                    format!("{why}, but a friend, squadmate or session mate is on {node}")
                };
                (node, false, why)
            }
            None => (NodeId::Local, self.all, "no choice".to_owned()),
        };
        let settled = self.nodes().settle(&node, strict, has_local, &[pid], now);
        if let Some(home) = &settled {
            if *home == node {
                info!(self.logger, "{pid:#x}'s relay home: {home} ({why})");
            } else {
                info!(self.logger, "{pid:#x}'s relay home: {home} ({why}, but {node} is down or full)");
            }
            // Moved off a node that's down: the node forgets it, when it's back.
            if let Some(NodeId::Remote(old)) = pinned.as_ref().filter(|old| *old != home) {
                if let Some(remote) = self.nodes().get_mut(old) {
                    remote.gone(pid);
                }
            }
        }
        settled
    }

    /// What the address echo tells a game asking from `client`: its relay URL's address, for the
    /// one player seen there whose router needs it (or any, with `relay_all`).
    pub fn echo(&self, client: SocketAddr) -> Option<SocketAddr> {
        if !self.available(Instant::now()) {
            return None;
        }
        let seen = crate::here::seen(client).ip();
        // The one player seen there; of several (a house, a carrier's NAT), the one whose client
        // said hello from where the echo came.
        let players = self.sessions.players_seen_at(seen);
        // A WARP player's games leave by different addresses of its network (its sign-in by one,
        // the game's own socket by another): where its game asks from may be an address nobody
        // was seen at, and only its hello names it.
        let in_network = if players.is_empty() {
            self.sessions.players_seen_in_network_of(seen)
        } else {
            Vec::new()
        };
        let hello = self.local.as_ref().and_then(|relay| relay.hello_from(client));
        let pid = echo_player(&players, &in_network, hello)?;
        if !(self.all || self.sessions.needs_relay(pid) || relayed_network(seen).is_some()) {
            return None;
        }
        let node = self.home(pid, seen)?;
        let at = match &node {
            NodeId::Local => self.local.as_ref()?.own(pid, seen, client),
            NodeId::Remote(id) => {
                let at = self.nodes().get_mut(id).and_then(|remote| remote.own(pid, seen));
                self.flush();
                at
            }
        }?;
        lock(&self.pins).insert(pid, node);
        Some(at)
    }

    /// Pins `pid` to `node`, as the echo would (tests of the link and the node choice).
    #[cfg(test)]
    pub fn pin(&self, pid: u32, node: NodeId) {
        lock(&self.pins).insert(pid, node);
    }

    /// `pid` signed out.
    pub fn gone(&self, pid: u32) {
        if let Some(relay) = &self.local {
            relay.gone(pid);
        }
        lock(&self.pins).remove(&pid);
        lock(&self.carriers).retain(|&(a, b), _| a != pid && b != pid);
        lock(&self.needing).retain(|&(a, b), _| a != pid && b != pid);
        if self.no_remotes() {
            return;
        }
        lock(&self.conflicts).retain(|&(a, b)| a != pid && b != pid);
        lock(&self.unpinned).retain(|&(a, b), _| a != pid && b != pid);
        self.nodes().gone(pid);
        self.flush();
    }
}

static PLAN: OnceLock<Plan> = OnceLock::new();

/// Starts the plan, with the server's own relay when it's serving.
pub(super) fn start(plan: Plan) {
    let _ = PLAN.set(plan);
}

/// The plan, once the server started it.
#[must_use]
pub fn get() -> Option<&'static Plan> {
    PLAN.get()
}

/// Sets what node ops are handed to as they're made (the link server's sender). It runs on the
/// thread that made them, before that thread answers its player, so it must not block.
pub fn set_push(push: impl Fn(&str, Vec<Op>) + Send + Sync + 'static) {
    if let Some(plan) = PLAN.get() {
        plan.set_push(push);
    }
}

/// Whether `url` is `pid`'s relay URL on the server's own relay.
#[must_use]
pub fn owns_locally(pid: u32, url: &StationURL) -> bool {
    PLAN.get().and_then(|p| p.local.as_ref()).is_some_and(|relay| relay.owns(pid, url))
}

/// The server's address as a game reaching it from `client` does, when it relays.
#[must_use]
pub fn local_server_for(client: IpAddr) -> Option<IpAddr> {
    PLAN.get().and_then(|p| p.local.as_ref()).map(|relay| relay.server_for(client))
}

/// The server's own relay, while serving.
pub(super) fn local() -> Option<&'static Arc<Relay>> {
    PLAN.get().and_then(|p| p.local.as_ref())
}

#[cfg(test)]
mod tests {
    use std::net::UdpSocket;

    use super::super::choice::NodeRules;
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    fn logger() -> Logger {
        Logger::root(slog::Discard, slog::o!())
    }

    fn player(pid: u32, pin: Option<&NodeId>) -> Player<'_> {
        Player { pid, pin, local_only: false }
    }

    fn remote(id: &str) -> NodeId {
        NodeId::Remote(id.to_owned())
    }

    /// Both orders of the pair give the same answer.
    fn both(a: Player<'_>, b: Player<'_>, host: Option<u32>) -> Pairing {
        let unpinned = NodeId::Local;
        let one = pair_node(a, b, || host, &unpinned);
        let other = pair_node(b, a, || host, &unpinned);
        assert_eq!(one, other, "symmetric");
        one
    }

    #[test]
    fn a_pair_meets_on_one_node_whichever_way_round() {
        let seoul = remote("seoul");
        let sg = remote("sg1");
        let local = NodeId::Local;
        // 5: neither pinned.
        assert_eq!(both(player(1, None), player(2, None), None).node, NodeId::Local);
        // 2: one pinned.
        assert_eq!(both(player(1, Some(&seoul)), player(2, None), None).node, seoul);
        // 3: both on one node.
        let p = both(player(1, Some(&seoul)), player(2, Some(&seoul)), None);
        assert_eq!((p.node, p.conflict), (seoul.clone(), None));
        // 4: different nodes: the host's, else the lower pid's; a conflict either way.
        let p = both(player(1, Some(&seoul)), player(2, Some(&sg)), Some(2));
        assert_eq!(p.node, sg);
        assert_eq!(p.conflict, Some((seoul.clone(), sg.clone())));
        assert_eq!(both(player(1, Some(&seoul)), player(2, Some(&sg)), Some(1)).node, seoul);
        assert_eq!(both(player(1, Some(&seoul)), player(2, Some(&sg)), None).node, seoul);
        assert_eq!(
            both(player(9, Some(&seoul)), player(3, Some(&sg)), Some(77)).node,
            sg,
            "a host outside the pair doesn't count"
        );
        // A pin to local is a pin like any other.
        let p = both(player(1, Some(&local)), player(2, Some(&seoul)), Some(2));
        assert_eq!((p.node, p.conflict.is_some()), (seoul.clone(), true));
        // 1: a player that can't leave local.
        let lan = Player {
            pid: 2,
            pin: None,
            local_only: true,
        };
        let p = both(player(1, None), lan, None);
        assert_eq!((p.node, p.strict, p.conflict), (NodeId::Local, true, None));
        let p = both(player(1, Some(&seoul)), lan, Some(1));
        assert_eq!((p.node, p.strict), (NodeId::Local, true), "even against the host's pin");
        assert_eq!(p.conflict, Some((seoul.clone(), NodeId::Local)));
        let p = both(player(1, Some(&local)), lan, None);
        assert_eq!(p.conflict, None, "pinned to local: no conflict");
    }

    #[test]
    fn the_host_is_asked_only_when_the_pins_conflict() {
        let seoul = remote("seoul");
        let asked = std::cell::Cell::new(false);
        let host = || {
            asked.set(true);
            None
        };
        pair_node(player(1, Some(&seoul)), player(2, None), host, &NodeId::Local);
        assert!(!asked.get());
    }

    #[test]
    fn the_valve_keeps_a_party_on_one_node() {
        let seoul = remote("seoul");
        let sg = remote("sg1");
        assert_eq!(valve(&seoul, false, &[]), seoul);
        assert_eq!(valve(&seoul, false, std::slice::from_ref(&seoul)), seoul);
        assert_eq!(valve(&seoul, false, &[seoul.clone(), sg.clone()]), sg, "a friend pinned elsewhere");
        assert_eq!(valve(&seoul, false, &[NodeId::Local]), NodeId::Local);
        assert_eq!(valve(&seoul, true, &[]), NodeId::Local, "relay_all");
        assert_eq!(valve(&NodeId::Local, false, std::slice::from_ref(&seoul)), seoul, "a default-local player follows its mate");
        assert_eq!(valve(&NodeId::Local, false, &[NodeId::Local]), NodeId::Local);
        assert_eq!(valve(&NodeId::Local, false, &[]), NodeId::Local);
    }

    const NODE_IP: &str = "198.51.100.200";

    fn node(nodes: &mut Nodes, id: &str, ports: std::ops::RangeInclusive<u16>, now: Instant) {
        nodes.register(id, ip(NODE_IP), ports.collect());
        nodes.heard(id, now);
    }

    #[test]
    fn a_node_is_up_while_it_reports() {
        let now = Instant::now();
        let mut nodes = Nodes::default();
        assert!(nodes.is_empty() && !nodes.any_up(now));
        nodes.register("seoul", ip(NODE_IP), vec![30000]);
        assert!(!nodes.is_up("seoul", now), "not before it reports");
        nodes.heard("seoul", now);
        assert!(nodes.is_up("seoul", now) && nodes.any_up(now));
        assert!(nodes.is_up("seoul", now + HEALTHY_FOR - Duration::from_millis(1)));
        assert!(!nodes.any_up(now + HEALTHY_FOR), "silent too long");
        assert!(HEALTHY_FOR >= Duration::from_secs(25), "at least 25 s of silence is tolerated");
    }

    #[test]
    fn a_remote_port_is_mirrored_with_its_generation_and_the_node_told() {
        let now = Instant::now();
        let mut nodes = Nodes::default();
        node(&mut nodes, "seoul", 30000..=30001, now);
        let r = nodes.get_mut("seoul").unwrap();
        assert_eq!(r.introduce(1, 2, ip("203.0.113.2")), Some(30000));
        assert_eq!(r.introduce(1, 3, ip("203.0.113.3")), Some(30000), "same owner, same port");
        assert_eq!(r.introduce(1, 1, ip("203.0.113.1")), None, "not to itself");
        let ops = r.take_ops();
        assert!(matches!(
            ops[0],
            Op::Own {
                port: 30000,
                gen: 1,
                pid: 1,
                announced: false,
                ..
            }
        ));
        assert!(matches!(
            ops[1],
            Op::Peer {
                port: 30000,
                gen: 1,
                peer_pid: 2,
                hold_s: 600,
                ..
            }
        ));
        assert!(matches!(
            ops[2],
            Op::Peer {
                port: 30000,
                gen: 1,
                peer_pid: 3,
                ..
            }
        ));
        assert_eq!(ops.len(), 3);
        // The echo: announced, with where the player is seen.
        assert_eq!(r.own(4, ip("203.0.113.4")), Some(SocketAddr::new(ip(NODE_IP), 30001)));
        let ops = r.take_ops();
        assert!(matches!(
            ops.last(),
            Some(Op::Own {
                port: 30001,
                gen: 1,
                pid: 4,
                announced: true,
                seen: Some(_),
                ..
            })
        ));
        // Full: the quietest goes only past the margin over `OWNER_IDLE`.
        assert_eq!(r.introduce(5, 2, ip("203.0.113.2")), None);
        assert_eq!(r.full_to_tell(), Some(1));
        let stale = Instant::now().checked_sub(OWNER_IDLE + Duration::from_secs(1)).unwrap();
        r.mirror.owners[0].as_mut().unwrap().used = stale;
        assert_eq!(r.introduce(5, 2, ip("203.0.113.2")), None, "within the report margin");
        r.mirror.owners[0].as_mut().unwrap().used = Instant::now().checked_sub(RECLAIM_AFTER + Duration::from_secs(1)).unwrap();
        // A late report of traffic keeps it.
        r.report_idle(30000, 1, Duration::ZERO);
        assert_eq!(r.introduce(5, 2, ip("203.0.113.2")), None, "reported in use");
        r.mirror.owners[0].as_mut().unwrap().used = Instant::now().checked_sub(RECLAIM_AFTER + Duration::from_secs(1)).unwrap();
        r.report_idle(30000, 0, Duration::ZERO);
        assert_eq!(r.introduce(5, 2, ip("203.0.113.2")), Some(30000), "a report of the old generation doesn't count");
        assert_eq!(r.port_of(1), None);
        let ops = r.take_ops();
        assert!(matches!(ops[0], Op::Own { port: 30000, gen: 2, pid: 5, .. }), "a new generation");
        // The node refuses: 5 has no port there now.
        r.refused(30000, 1);
        assert_eq!(r.port_of(5), Some(30000), "not for an older generation");
        r.refused(30000, 2);
        assert_eq!(r.port_of(5), None);
    }

    #[test]
    fn owns_is_by_the_nodes_address_and_the_players_port_there() {
        let now = Instant::now();
        let mut nodes = Nodes::default();
        node(&mut nodes, "seoul", 30000..=30003, now);
        nodes.register("sg1", ip("192.0.2.50"), vec![30000, 30001]);
        nodes.get_mut("seoul").unwrap().introduce(7, 8, ip("203.0.113.8"));
        assert_eq!(nodes.owner_of(7, ip(NODE_IP), 30000), Some("seoul"));
        assert_eq!(nodes.owner_of(7, ip("::ffff:198.51.100.200"), 30000), Some("seoul"), "as a dual-stack socket names it");
        assert_eq!(nodes.owner_of(7, ip(NODE_IP), 30001), None, "another port");
        assert_eq!(nodes.owner_of(8, ip(NODE_IP), 30000), None, "another player's port");
        assert_eq!(nodes.owner_of(7, ip("192.0.2.50"), 30000), None, "another node");
        // Down, it's still the URL the player's game announces.
        assert_eq!(nodes.owner_of(7, ip(NODE_IP), 30000), Some("seoul"));
        nodes.gone(7);
        assert_eq!(nodes.owner_of(7, ip(NODE_IP), 30000), None);
        assert!(matches!(nodes.get_mut("seoul").unwrap().take_ops().last(), Some(Op::Gone { pid: 7 })));
        nodes.gone(7);
        assert!(nodes.get_mut("seoul").unwrap().take_ops().is_empty(), "nothing to tell of a stranger");
    }

    #[test]
    fn a_pair_falls_back_to_the_next_node_up_with_room_then_local() {
        let now = Instant::now();
        let seoul = remote("seoul");
        let sg = remote("sg1");
        let mut nodes = Nodes::default();
        node(&mut nodes, "seoul", 30000..=30000, now);
        node(&mut nodes, "sg1", 30000..=30001, now);
        assert_eq!(nodes.settle(&seoul, false, true, &[1], now), Some(seoul.clone()));
        assert_eq!(nodes.settle(&seoul, false, true, &[1, 2], now), Some(sg.clone()), "room for one only");
        assert_eq!(nodes.settle(&seoul, true, true, &[1], now), Some(NodeId::Local), "strict");
        assert_eq!(nodes.settle(&seoul, true, false, &[1], now), None, "strict, and no local relay");
        assert_eq!(nodes.settle(&NodeId::Local, false, true, &[1], now), Some(NodeId::Local));
        assert_eq!(nodes.settle(&NodeId::Local, false, false, &[1], now), Some(seoul.clone()), "no local relay: a node");
        let later = now + HEALTHY_FOR;
        assert_eq!(nodes.settle(&seoul, false, true, &[1], later), Some(NodeId::Local), "all down");
        assert_eq!(nodes.settle(&seoul, false, false, &[1], later), None);
        nodes.heard("sg1", later);
        assert_eq!(nodes.settle(&seoul, false, true, &[1], later), Some(sg));
    }

    #[test]
    fn a_snapshot_has_every_owner_its_generation_and_peers() {
        let now = Instant::now();
        let mut nodes = Nodes::default();
        node(&mut nodes, "seoul", 30000..=30001, now);
        let r = nodes.get_mut("seoul").unwrap();
        r.introduce(1, 2, ip("203.0.113.2"));
        r.own(3, ip("203.0.113.3"));
        let mut snap = r.snapshot();
        snap.sort_by_key(|o| o.port);
        assert_eq!(snap.len(), 2);
        assert_eq!((snap[0].port, snap[0].gen, snap[0].pid, snap[0].announced), (30000, 1, 1, false));
        assert_eq!(snap[0].peers.len(), 1);
        assert!(snap[0].peers[0].hold_left_s > 590);
        assert_eq!((snap[1].pid, snap[1].announced, snap[1].seen), (3, true, Some(ip("203.0.113.3"))));
    }

    /// A relay of the server's own on loopback ports nobody sends to.
    fn local_relay(sessions: &Arc<Sessions>) -> Arc<Relay> {
        let sockets: Vec<UdpSocket> = (0..2).map(|_| UdpSocket::bind("127.0.0.1:0").unwrap()).collect();
        let ports = sockets.iter().map(|s| s.local_addr().unwrap().port()).collect::<Vec<_>>();
        Arc::new(Relay {
            sessions: Arc::clone(sessions),
            state: Mutex::new(State::new(ports.len())),
            ports,
            sockets,
            fallback: ip("192.0.2.1"),
            logger: logger(),
        })
    }

    /// With the server's own relay only, the plan gives what the relay itself does: the same
    /// URLs, ports and ownership, in the same order of calls.
    #[test]
    fn with_only_local_the_plan_is_the_servers_own_relay() {
        let sessions = Arc::new(Sessions::default());
        let plan = Plan::new(Some(local_relay(&sessions)), Arc::clone(&sessions), false, logger());
        let direct = local_relay(&sessions);
        let template: StationURL = "udp:/address=203.0.113.1;port=3074;PID=1;RVCID=5".parse().unwrap();
        let now = Instant::now();
        assert!(plan.available(now));
        assert_eq!(plan.pair(1, None, 2, Some(ip("203.0.113.2")), now), Some(NodeId::Local));
        let client = ip("203.0.113.2");
        let via = plan.url(1, 2, client, client, &template).unwrap();
        let want = direct.url(1, 2, client, client, &template).unwrap();
        assert_eq!(via.node, NodeId::Local);
        // Ports differ between the two relays; everything else is the same.
        assert_eq!(via.url.address, want.address);
        assert_eq!(via.url.port, plan.local.as_ref().unwrap().ports[0]);
        assert_eq!(via.url.params, want.params);
        // The probe: the other's port first, then the caller's URL.
        let url = plan.probe(3, ip("203.0.113.3"), 1, client, client, Some(&template)).unwrap();
        let local = plan.local.as_ref().unwrap();
        assert_eq!(url.port, local.ports[1], "3's port, after 1's");
        assert_eq!(local.port_of(1), Some(local.ports[0]));
        assert!(plan.probe(4, ip("203.0.113.4"), 1, client, client, None).is_none(), "no template: no URL");
        assert!(local.lock().owners[0].as_ref().unwrap().peers.contains_key(&4), "but let in all the same");
        // Ownership is the relay's own.
        assert_eq!(plan.owns(1, &via.url), local.owns(1, &via.url));
        assert!(plan.owns(1, &via.url));
        plan.gone(1);
        assert_eq!(local.port_of(1), None);
        assert!(plan.no_remotes(), "nothing registered");
    }

    #[test]
    fn with_no_relay_at_all_there_is_nothing_to_hand_out() {
        let sessions = Arc::new(Sessions::default());
        let plan = Plan::new(None, sessions, false, logger());
        let now = Instant::now();
        assert!(!plan.available(now));
        assert_eq!(plan.pair(1, None, 2, None, now), None);
        let template: StationURL = "udp:/address=203.0.113.1;port=3074;PID=1;RVCID=5".parse().unwrap();
        assert!(plan.url(1, 2, ip("203.0.113.2"), ip("203.0.113.2"), &template).is_none());
        assert!(!plan.owns(1, &template));
        assert!(plan.echo("203.0.113.2:3074".parse().unwrap()).is_none());
        // A node registered but not up yet carries nobody either.
        plan.nodes().register("seoul", ip(NODE_IP), vec![30000]);
        assert!(!plan.available(now));
        assert_eq!(plan.pair(1, Some(ip("203.0.113.1")), 2, Some(ip("203.0.113.2")), now), None);
    }

    /// A player's ports on every node it has one on are listed, and none is made for it.
    #[test]
    fn a_players_relay_addresses_are_the_ports_it_has_on_every_node() {
        const A: u32 = 0x7e57_0011;
        const B: u32 = 0x7e57_0012;
        let sessions = Arc::new(Sessions::default());
        let relay = local_relay(&sessions);
        let plan = Plan::new(Some(Arc::clone(&relay)), Arc::clone(&sessions), false, logger());
        node(&mut plan.nodes(), "seoul", 30000..=30003, Instant::now());
        let client = ip("203.0.113.2");
        assert!(plan.relay_addresses(A, client).is_empty(), "no port yet, and none is made");
        assert!(plan.nodes().get_mut("seoul").unwrap().port_of(A).is_none());
        let seoul_port = plan.nodes().get_mut("seoul").unwrap().introduce(A, B, ip("203.0.113.9")).unwrap();
        let local_port = relay.introduce(A, B, ip("203.0.113.9")).unwrap();
        let all = plan.relay_addresses(A, client);
        assert_eq!(all.len(), 2, "{all:?}");
        assert!(all
            .iter()
            .any(|(_, p)| *p == seoul_port && ip(NODE_IP) == all.iter().find(|(_, q)| *q == seoul_port).unwrap().0));
        assert!(all.iter().any(|(_, p)| *p == local_port));
        assert!(plan.relay_addresses(B, client).is_empty(), "another player's");
    }

    #[test]
    fn a_remote_pair_gets_urls_at_the_nodes_address_and_ops_are_pushed() {
        // Pids no other test uses: `here` keeps which players are on this machine for all.
        const A: u32 = 0x7e57_0001;
        const B: u32 = 0x7e57_0002;
        const C: u32 = 0x7e57_0003;
        let sessions = Arc::new(Sessions::default());
        let plan = Plan::new(Some(local_relay(&sessions)), Arc::clone(&sessions), false, logger());
        let pushed: Arc<Mutex<Vec<(String, Op)>>> = Arc::default();
        let into = Arc::clone(&pushed);
        let _ = plan
            .push
            .set(Box::new(move |id: &str, ops: Vec<Op>| lock(&into).extend(ops.into_iter().map(|op| (id.to_owned(), op)))));
        let now = Instant::now();
        node(&mut plan.nodes(), "seoul", 30000..=30003, now);
        // Pinned to the node (as the echo would).
        lock(&plan.pins).insert(A, remote("seoul"));
        let template: StationURL = "udp:/address=203.0.113.1;port=3074;PID=1;RVCID=5".parse().unwrap();
        let viewer = ip("203.0.113.2");
        assert_eq!(plan.pair(A, Some(ip("203.0.113.1")), B, Some(viewer), now), Some(remote("seoul")));
        // The owner isn't seen yet (no URLs registered): it stays on local.
        let local_url = plan.url(A, B, viewer, viewer, &template).unwrap();
        assert_eq!(local_url.node, NodeId::Local, "an owner the server sees nowhere stays local");
        sessions.set_urls(A, "prudp:/address=203.0.113.1;port=3074".parse().unwrap(), vec![template.clone()]);
        let relayed = plan.url(A, B, viewer, viewer, &template).unwrap();
        assert_eq!(relayed.node, remote("seoul"));
        assert_eq!((relayed.url.address.as_str(), relayed.url.port), (NODE_IP, 30000));
        assert_eq!(relayed.url.params, template.params);
        assert!(plan.owns(A, &relayed.url));
        assert!(!owns_locally(A, &relayed.url), "not the server's own relay's: not rewritten for a viewer");
        let mut on_local_port = relayed.url.clone();
        on_local_port.address = "192.0.2.1".to_owned();
        assert!(!relayed.is(A, &on_local_port), "same port, another address");
        assert!(relayed.is(A, &relayed.url));
        {
            let pushed = lock(&pushed);
            assert!(pushed.iter().all(|(id, _)| id == "seoul"));
            assert!(matches!(pushed[0].1, Op::Own { port: 30000, pid: A, .. }));
            assert!(matches!(pushed[1].1, Op::Peer { port: 30000, peer_pid: B, .. }));
        }
        // A probe: both ports on the node.
        let url = plan.probe(B, viewer, A, ip("203.0.113.1"), ip("203.0.113.1"), Some(&template)).unwrap();
        assert_eq!((url.address.as_str(), url.port), (NODE_IP, 30001), "2's port on the node");
        // A LAN player meets anyone on local.
        assert_eq!(plan.pair(A, Some(ip("203.0.113.1")), C, Some(ip("192.168.1.3")), now), Some(NodeId::Local));
        // Down: local.
        assert_eq!(plan.pair(A, Some(ip("203.0.113.1")), B, Some(viewer), now + HEALTHY_FOR), Some(NodeId::Local));
        plan.gone(A);
        assert!(lock(&pushed).iter().any(|(_, op)| *op == Op::Gone { pid: A }));
        assert!(!plan.owns(A, &relayed.url));
    }

    /// Where the server reads a player's URLs (`sessions`, the NAT probe's own-station check,
    /// `host_first`), a relay URL on a node counts as the player's: kept when registered, not
    /// put behind its public address, and never rewritten to the server's address.
    #[test]
    fn a_relay_url_on_a_node_is_kept_and_recognised_where_urls_are_read() {
        // The server-wide plan, with no relay of its own and a node that never reported: no
        // other test's answers change (nothing is available, no pid or address is shared).
        const PID: u32 = 0x7e57_0010;
        let node_ip = "192.0.2.77";
        let plan = PLAN.get_or_init(|| Plan::new(None, Arc::new(Sessions::default()), false, logger()));
        {
            let mut nodes = plan.nodes();
            nodes.register("t2-test", ip(node_ip), vec![30100, 30101]);
            nodes.get_mut("t2-test").unwrap().own(PID, ip("203.0.113.10"));
        }
        let url: StationURL = format!("udp:/address={node_ip};port=30100;PID={PID};RVCID=9").parse().unwrap();
        assert!(crate::relay::owns(PID, &url), "as nat's own-station check and host_first ask");
        assert!(!crate::relay::owns_locally(PID, &url), "so urls_for leaves its address");
        assert!(!crate::relay::available(), "a node that never reported carries nobody");
        let mut elsewhere = url.clone();
        elsewhere.port = 30101;
        assert!(!crate::relay::owns(PID, &elsewhere));
        let sessions = Sessions::default();
        sessions.set_urls(PID, "prudp:/address=203.0.113.10;port=3074".parse().unwrap(), vec![url.clone()]);
        let kept: Vec<String> = sessions.urls(PID).iter().map(ToString::to_string).collect();
        assert_eq!(kept, vec![url.to_string()], "kept as registered");
        let given: Vec<String> = sessions.urls_seen_from(PID, ip("198.51.100.9")).iter().map(ToString::to_string).collect();
        assert_eq!(given, vec![url.to_string()], "first, as its game announces it");
    }

    /// A choice for the tests: homes by address only (TEST-NET addresses are in no country), and
    /// players forced by address and by account.
    fn test_choice(ids: &[&str], homes: &[(&str, &str)], force: &[(Option<&str>, Option<&str>, &str)]) -> Choice {
        let none: Vec<String> = Vec::new();
        let rules: Vec<NodeRules<'_>> = ids
            .iter()
            .map(|id| NodeRules {
                id,
                countries: &none,
                registries: &none,
                except_countries: &none,
            })
            .collect();
        let homes: Vec<crate::config::RelayHome> = homes
            .iter()
            .map(|(address, node)| crate::config::RelayHome {
                address: (*address).into(),
                node: (*node).into(),
            })
            .collect();
        let force: Vec<crate::config::RelayForce> = force
            .iter()
            .map(|(account, address, node)| crate::config::RelayForce {
                account: account.map(Into::into),
                address: address.map(Into::into),
                node: (*node).into(),
            })
            .collect();
        Choice::from_settings(&rules, None, &homes, &force, |_| true).unwrap()
    }

    /// A plan with the server's own relay and nodes seoul and sg1 up, homing 203.0.113.0/26 on
    /// seoul and 203.0.113.64/26 on sg1, and forcing 198.51.100.77 and account "bot-sg" onto sg1.
    fn chosen(all: bool) -> (Plan, Arc<Sessions>) {
        let sessions = Arc::new(Sessions::default());
        let plan = Plan::new(Some(local_relay(&sessions)), Arc::clone(&sessions), all, logger());
        let now = Instant::now();
        node(&mut plan.nodes(), "seoul", 30000..=30003, now);
        plan.nodes().register("sg1", ip("192.0.2.50"), (30000..=30003).collect());
        plan.nodes().heard("sg1", now);
        plan.set_choice(test_choice(
            &["seoul", "sg1"],
            &[("203.0.113.0/26", "seoul"), ("203.0.113.64/26", "sg1")],
            &[(None, Some("198.51.100.77"), "sg1"), (Some("bot-sg"), None, "sg1")],
        ));
        (plan, sessions)
    }

    /// `pid`'s home, pinned as the echo pins it.
    fn homed(plan: &Plan, pid: u32, seen: &str) -> Option<NodeId> {
        let home = plan.home(pid, ip(seen));
        if let Some(home) = &home {
            plan.pin(pid, home.clone());
        }
        home
    }

    #[test]
    fn a_players_home_is_by_its_address_kept_with_its_friends_and_kept_while_up() {
        const A: u32 = 0x7e57_0601;
        const B: u32 = 0x7e57_0602;
        const C: u32 = 0x7e57_0603;
        const D: u32 = 0x7e57_0604;
        const E: u32 = 0x7e57_0605;
        let (plan, sessions) = chosen(false);
        plan.set_related(|pid| if pid == B { vec![A] } else { Vec::new() });
        plan.set_names(|pid| (pid == E).then(|| "Bot-SG".to_owned()));
        assert_eq!(homed(&plan, A, "203.0.113.1"), Some(remote("seoul")), "its address's home");
        assert_eq!(homed(&plan, B, "203.0.113.65"), Some(remote("seoul")), "with its friend, not on sg1");
        // A session mate counts as a friend does.
        let key = sessions.create(A, 1, &[(3, 6), (7, 1)]).unwrap();
        sessions.join(C, key).unwrap();
        assert_eq!(plan.home(C, ip("203.0.113.66")), Some(remote("seoul")));
        assert_eq!(homed(&plan, D, "203.0.113.200"), Some(NodeId::Local), "nobody's home: the default");
        assert_eq!(homed(&plan, D, "198.51.100.77"), Some(NodeId::Local), "kept, as its game announces it");
        // Forced, past the valve: by address, and by account name.
        assert_eq!(plan.home(0x7e57_0606, ip("198.51.100.77")), Some(remote("sg1")));
        assert_eq!(plan.home(E, ip("203.0.113.5")), Some(remote("sg1")));
        // A player who can't use a remote node, forced or not.
        assert_eq!(plan.home(0x7e57_0607, ip("192.168.1.7")), Some(NodeId::Local));
        // Seoul goes down: A's home moves (to the next node up), and seoul forgets it.
        let _ = plan.nodes().get_mut("seoul").unwrap().own(A, ip("203.0.113.1"));
        let _ = plan.nodes().get_mut("seoul").unwrap().take_ops();
        plan.nodes().get_mut("seoul").unwrap().heard = Instant::now().checked_sub(HEALTHY_FOR);
        assert_eq!(homed(&plan, A, "203.0.113.1"), Some(remote("sg1")));
        assert_eq!(plan.nodes().get("seoul").unwrap().port_of(A), None);
        assert!(plan.nodes().get_mut("seoul").unwrap().take_ops().contains(&Op::Gone { pid: A }));
    }

    #[test]
    fn a_stale_pin_follows_the_session_mates_so_a_pair_announces_on_one_node() {
        const X: u32 = 0x7e57_0621;
        const Y: u32 = 0x7e57_0622;
        let (plan, sessions) = chosen(false);
        // Each pinned on its own node by an earlier match, with others.
        assert_eq!(homed(&plan, X, "203.0.113.1"), Some(remote("seoul")));
        assert_eq!(homed(&plan, Y, "203.0.113.65"), Some(remote("sg1")));
        let key = sessions.create(X, 1, &[(3, 6), (7, 1)]).unwrap();
        sessions.join(Y, key).unwrap();
        // Asked again for the new lobby, the joiner goes where the host is; the host stays.
        assert_eq!(homed(&plan, X, "203.0.113.1"), Some(remote("seoul")), "the host keeps its pin");
        assert_eq!(homed(&plan, Y, "203.0.113.65"), Some(remote("seoul")), "the joiner follows the host");
        assert_eq!(plan.nodes().get("sg1").unwrap().port_of(Y), None, "sg1 forgets it");
        // Forced for testing: stays, whoever its mates are.
        let (plan, sessions) = chosen(false);
        let f = 0x7e57_0623;
        assert_eq!(homed(&plan, f, "198.51.100.77"), Some(remote("sg1")));
        assert_eq!(homed(&plan, X, "203.0.113.1"), Some(remote("seoul")));
        let key = sessions.create(X, 1, &[(3, 6), (7, 1)]).unwrap();
        sessions.join(f, key).unwrap();
        assert_eq!(homed(&plan, f, "198.51.100.77"), Some(remote("sg1")));
    }

    #[test]
    fn with_relay_all_only_forced_players_leave_local() {
        let (plan, _) = chosen(true);
        assert_eq!(plan.home(0x7e57_0611, ip("203.0.113.1")), Some(NodeId::Local));
        assert_eq!(plan.home(0x7e57_0612, ip("198.51.100.77")), Some(remote("sg1")), "forced");
    }

    #[test]
    fn an_unpinned_pair_meets_where_both_are_homed_and_a_conflict_goes_to_the_host() {
        const A: u32 = 0x7e57_0621;
        const B: u32 = 0x7e57_0622;
        const C: u32 = 0x7e57_0623;
        let (plan, sessions) = chosen(false);
        let now = Instant::now();
        let seen = |s: &str| Some(ip(s));
        // Neither pinned: the node both are homed on, else local.
        assert_eq!(plan.pair(A, seen("203.0.113.1"), B, seen("203.0.113.2"), now), Some(remote("seoul")));
        assert_eq!(plan.pair(A, seen("203.0.113.1"), C, seen("203.0.113.65"), now), Some(NodeId::Local));
        assert_eq!(plan.pair(A, seen("203.0.113.1"), C, seen("192.168.1.3"), now), Some(NodeId::Local), "a LAN player");
        assert!(!plan.conflicted(A, C));
        // Seoul fills after A's port there is given: B's way to A is still through Seoul.
        {
            let mut nodes = plan.nodes();
            let seoul = nodes.get_mut("seoul").unwrap();
            assert!(seoul.introduce(A, B, ip("203.0.113.2")).is_some());
            for owner in 0x7e57_0631..=0x7e57_0633 {
                assert!(seoul.introduce(owner, A, ip("203.0.113.1")).is_some());
            }
            assert_eq!(seoul.room(), 0);
        }
        assert_eq!(plan.pair(B, seen("203.0.113.2"), A, seen("203.0.113.1"), now), Some(remote("seoul")), "kept for the pair");
        assert_eq!(
            plan.pair(B, seen("203.0.113.2"), 0x7e57_0634, seen("203.0.113.3"), now),
            Some(remote("sg1")),
            "a new pair: full"
        );
        // Pinned to different nodes: the host's, counted as a conflict.
        plan.pin(A, remote("seoul"));
        plan.pin(C, remote("sg1"));
        // C hosts a lobby a search offers: found by A's search, before A chose it, they already
        // meet on C's node (not on the lower pid's).
        let key = sessions.create(C, 1, &[(3, 6), (7, 0)]).unwrap();
        assert_eq!(plan.pair(A, seen("203.0.113.1"), C, seen("203.0.113.65"), now), Some(remote("sg1")), "found by a search");
        sessions.join(A, key).unwrap();
        assert_eq!(plan.pair(A, seen("203.0.113.1"), C, seen("203.0.113.65"), now), Some(remote("sg1")));
        assert!(plan.conflicted(A, C) && plan.conflicted(C, A));
        assert!(!plan.conflicted(A, B));
        plan.gone(C);
        assert!(!plan.conflicted(A, C), "forgotten as either signs out");
    }
}
