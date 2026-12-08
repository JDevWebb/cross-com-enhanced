//! The relay's ports and who may send to them, and where each packet goes: no sockets, sessions
//! or logging, so whatever serves the ports (the server's own relay, or later a relay on a
//! machine of its own) keeps the same rules.

use std::collections::HashMap;
use std::net::IpAddr;
use std::net::SocketAddr;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

/// How long a peer is let in after its introduction, or after its last packet.
pub(super) const PEER_HOLDS: Duration = Duration::from_secs(10 * 60);
/// How long a port's player has been quiet when another player may have its port, with every
/// port taken.
pub(super) const OWNER_IDLE: Duration = Duration::from_secs(2 * 60);
/// The most a port forwards a second: packets and bytes. A match's traffic between two games is
/// a few dozen packets a second.
pub(super) const PACKETS_PER_SECOND: u32 = 2000;
pub(super) const BYTES_PER_SECOND: u32 = 4 * 1024 * 1024;
/// The most players one port takes packets from.
pub(super) const MAX_PEERS: usize = 32;

/// How long an address learnt from a player's packet to another port, to its own port or from its
/// hello may stand in for the one it sends to a port from (`forward_early`).
const EARLY_HOLDS: Duration = Duration::from_secs(60);
/// How long a freed port is kept for its last player and for nobody else (`sticky_ports`): the
/// game's pending-connection timeout of 30 s, and a margin.
pub(super) const PORT_COOLDOWN: Duration = Duration::from_secs(35);
/// How long a pair of players is quiet before its counters are told and dropped.
const PAIR_QUIET: Duration = Duration::from_secs(60);
/// How often pairs are looked at for quiet ones.
const SWEEP_EVERY: Duration = Duration::from_secs(5);
/// The most pairs kept counters for at once, and the most told ones waiting to be read.
const MAX_PAIRS: usize = 4096;
const MAX_ENDED: usize = 256;

static FORWARD_EARLY: AtomicBool = AtomicBool::new(false);
static STICKY_PORTS: AtomicBool = AtomicBool::new(false);

/// Sets the switches every state made from now on starts with (`[relay]` in the settings).
pub(super) fn configure(forward_early: bool, sticky_ports: bool) {
    FORWARD_EARLY.store(forward_early, Ordering::Relaxed);
    STICKY_PORTS.store(sticky_ports, Ordering::Relaxed);
}

/// What starts a client's hello packet: then its tag (u64, little-endian), 12 bytes in all.
/// Clients send one from the game's peer-to-peer socket just before the game's own packets to a
/// port of the server (its address echo, the relay), so the server knows that public address and
/// port as the player's whose report gave the tag: two players behind one public address are told
/// apart (`crosscom_client_net::keep::hello`).
const HELLO_MAGIC: [u8; 4] = [0xC7, 0x0C, 0x4E, 0x11];
const HELLO_LEN: usize = 12;
/// How long a hello holds (clients send one every 20 s to a port they keep sending to).
const HELLO_HOLDS: Duration = Duration::from_secs(2 * 60);
/// The most addresses known by their hellos at once.
const MAX_HELLOS: usize = 10_000;
/// The most matches by a nearby address kept until they're told.
const MAX_NEARBY: usize = 64;

/// The tag in a hello packet, if `data` is one.
pub(super) fn hello_tag(data: &[u8]) -> Option<u64> {
    (data.len() == HELLO_LEN && data[..4] == HELLO_MAGIC).then(|| u64::from_le_bytes(data[4..].try_into().expect("8 bytes")))
}

/// The networks whose players are relayed from their first lobby, whatever their client says:
/// their connections give each destination a port of their own (so two of them can't punch
/// through to each other), and their clients can't tell, as their check asks only the server.
/// Cloudflare's WARP (its addresses for players' traffic, `104.28.0.0/16`).
const RELAYED_NETWORKS: [(&str, [u8; 4], u8); 1] = [("Cloudflare WARP", [104, 28, 0, 0], 16)];

/// The network `ip` is on, if its players are relayed whatever their client says.
#[must_use]
pub fn relayed_network(ip: IpAddr) -> Option<&'static str> {
    let IpAddr::V4(ip) = ip.to_canonical() else { return None };
    let ip = u32::from(ip);
    RELAYED_NETWORKS.iter().find_map(|&(name, net, bits)| {
        let mask = u32::MAX.checked_shl(32 - u32::from(bits)).unwrap_or(0);
        (ip & mask == u32::from_be_bytes(net) & mask).then_some(name)
    })
}

/// Whether `a` and `b` are near enough for a packet from one to be taken for a peer seen at the
/// other (see [`State::nearby`]): one IPv4 /24, or one relayed network.
fn near(a: IpAddr, b: IpAddr) -> bool {
    let (IpAddr::V4(a4), IpAddr::V4(b4)) = (a.to_canonical(), b.to_canonical()) else {
        return false;
    };
    u32::from(a4) >> 8 == u32::from(b4) >> 8 || relayed_network(a).is_some_and(|n| relayed_network(b) == Some(n))
}

/// A player let in at a port.
pub(super) struct Peer {
    /// Where the server sees its game (`here::seen`).
    pub(super) seen: IpAddr,
    /// The address its packets to this port come from, once one has.
    pub(super) at: Option<SocketAddr>,
    /// Its introduction, or its last packet.
    pub(super) heard: Instant,
    /// Whether a packet from it has been forwarded yet (for the log).
    pub(super) relayed: bool,
    /// Whether `at` was filled in from the player's packets to other ports (`forward_early`),
    /// not yet from one to this port.
    pub(super) seeded: bool,
}

/// A port's player, and who may send to it.
pub(super) struct Owner {
    pub(super) pid: u32,
    /// Where the server sees its game, once the address echo gave it its relay URL.
    pub(super) seen: Option<IpAddr>,
    /// The server's address in the relay URL its game announces (see `Relay::echo`).
    pub(super) announced: Option<IpAddr>,
    pub(super) peers: HashMap<u32, Peer>,
    pub(super) used: Instant,
    /// This second's packets and bytes.
    second: Instant,
    packets: u32,
    bytes: u32,
}

impl Owner {
    pub(super) fn new(pid: u32) -> Self {
        let now = Instant::now();
        Self {
            pid,
            seen: None,
            announced: None,
            peers: HashMap::new(),
            used: now,
            second: now,
            packets: 0,
            bytes: 0,
        }
    }

    /// Counts a packet of `len` bytes: whether it's within the limits.
    fn allow(&mut self, len: usize) -> bool {
        if self.second.elapsed() >= Duration::from_secs(1) {
            self.second = Instant::now();
            self.packets = 0;
            self.bytes = 0;
        }
        self.packets += 1;
        self.bytes = self.bytes.saturating_add(u32::try_from(len).unwrap_or(u32::MAX));
        self.packets <= PACKETS_PER_SECOND && self.bytes <= BYTES_PER_SECOND
    }

    /// The one peer seen near `seen` (see [`near`]) and heard lately; none if there are several.
    fn nearby_peer(&self, seen: IpAddr) -> Option<u32> {
        let mut near_there = self.peers.iter().filter(|(_, p)| p.heard.elapsed() < PEER_HOLDS && near(p.seen, seen)).map(|(pid, _)| *pid);
        let pid = near_there.next()?;
        near_there.next().is_none().then_some(pid)
    }
}

/// A packet taken for a peer's by a nearby address, not the one the peer is seen at.
#[cfg_attr(not(test), allow(dead_code))] // Read by a relay of its own, which isn't built yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Nearby {
    pub(super) pid: u32,
    /// Where the peer is seen.
    pub(super) seen: IpAddr,
    /// Where the packet came from.
    pub(super) from: SocketAddr,
}

#[derive(Default)]
pub(super) struct State {
    /// By port index.
    pub(super) owners: Vec<Option<Owner>>,
    /// Each player's port index.
    pub(super) port_of: HashMap<u32, usize>,
    /// The player each address said hello from, and when.
    hellos: HashMap<SocketAddr, (u32, Instant)>,
    /// Players who needed a port while every one was taken and in use, since the relay last
    /// said so, and when it did.
    pub(super) turned_away: u32,
    pub(super) told_full: Option<Instant>,
    /// Whether a packet from an address no peer of the port is seen at, and no hello names, is
    /// taken for the one peer seen in the same /24 or relayed network (refused if there are
    /// several). For a relay that doesn't see players' sign-ins, where a game's packets may come
    /// from another address of its network than the server saw (WARP, some carriers). Off in the
    /// server's own relay.
    pub(super) nearby: bool,
    /// Packets taken for a peer's that way, until they're told ([`State::take_nearby`]).
    nearby_matches: Vec<Nearby>,
    /// Whether a packet goes on at once to an address known from the other player's other
    /// packets (see [`State::route`]). Off: only once it has sent to the sender's port.
    pub(super) forward_early: bool,
    /// Whether ports are kept for their players and rest after a close (see
    /// [`State::port_for`]).
    pub(super) sticky: bool,
    /// By port index: who last had the port free, and when it went.
    freed: Vec<Option<(u32, Instant)>>,
    /// Players given a port that was still resting, since the last call of [`State::take_recycled`].
    recycled: u32,
    /// Where each player's identified packets came from lately, to any port (only learnt with
    /// `forward_early`).
    known: HashMap<u32, Known>,
    /// Counters of each pair of players whose packets were identified, by the lower pid first.
    pairs: HashMap<(u32, u32), Pair>,
    /// Pairs that ended, until they're told ([`State::take_ended`]).
    ended: Vec<PairSummary>,
    swept: Option<Instant>,
}

/// Where a player's packets come from, as learnt from any of them.
#[derive(Clone, Copy)]
struct Known {
    at: SocketAddr,
    when: Instant,
    /// Where the server saw the game when the packet came; none for a client's hello, whose tag
    /// names the player whatever address it came from.
    seen: Option<IpAddr>,
}

/// What passed between two players, for the log.
struct Pair {
    started: Instant,
    last: Instant,
    forwarded: u32,
    /// Of those, forwarded before the destination had sent to the sender's port.
    early: u32,
    not_yet: u32,
    over_limit: u32,
    /// The largest datagram of either, in bytes.
    max_len: usize,
    /// When the first packet went through, after the pair's first packet.
    first_forward: Option<Duration>,
}

/// A pair's counters when it ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PairSummary {
    pub(super) a: u32,
    pub(super) b: u32,
    pub(super) age: Duration,
    pub(super) forwarded: u32,
    pub(super) early: u32,
    pub(super) not_yet: u32,
    pub(super) over_limit: u32,
    pub(super) max_len: usize,
    pub(super) first_forward: Option<Duration>,
}

impl std::fmt::Display for PairSummary {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Relay pair {:#x}/{:#x} ended after {} s: {} forwarded ({} early), dropped {} not yet and {} over the limits, largest datagram {} bytes, first forwarded {}",
            self.a,
            self.b,
            self.age.as_secs(),
            self.forwarded,
            self.early,
            self.not_yet,
            self.over_limit,
            self.max_len,
            self.first_forward.map_or_else(|| "never".to_owned(), |d| format!("after {} ms", d.as_millis()))
        )
    }
}

impl Pair {
    fn new(now: Instant) -> Self {
        Self {
            started: now,
            last: now,
            forwarded: 0,
            early: 0,
            not_yet: 0,
            over_limit: 0,
            max_len: 0,
            first_forward: None,
        }
    }

    fn summary(&self, a: u32, b: u32) -> PairSummary {
        PairSummary {
            a,
            b,
            age: self.last.saturating_duration_since(self.started),
            forwarded: self.forwarded,
            early: self.early,
            not_yet: self.not_yet,
            over_limit: self.over_limit,
            max_len: self.max_len,
            first_forward: self.first_forward,
        }
    }
}

impl State {
    /// A state for `ports` ports, none of them given yet.
    pub(super) fn new(ports: usize) -> Self {
        Self {
            owners: (0..ports).map(|_| None).collect(),
            freed: (0..ports).map(|_| None).collect(),
            forward_early: FORWARD_EARLY.load(Ordering::Relaxed),
            sticky: STICKY_PORTS.load(Ordering::Relaxed),
            ..Self::default()
        }
    }

    /// `pid`'s client said hello from `from`.
    pub(super) fn said_hello(&mut self, from: SocketAddr, pid: u32) {
        if self.hellos.len() >= MAX_HELLOS && !self.hellos.contains_key(&from) {
            self.hellos.retain(|_, (_, at)| at.elapsed() < HELLO_HOLDS);
            if self.hellos.len() >= MAX_HELLOS {
                return;
            }
        }
        self.hellos.insert(from, (pid, Instant::now()));
        if self.forward_early {
            self.learn(pid, from, None);
        }
    }

    /// Notes where `pid`'s packets come from (`forward_early`). Only called for packets whose
    /// sender was identified by the rules of [`State::route`], or by a hello's tag.
    fn learn(&mut self, pid: u32, at: SocketAddr, seen: Option<IpAddr>) {
        if self.known.len() >= MAX_HELLOS && !self.known.contains_key(&pid) {
            self.known.retain(|_, k| k.when.elapsed() < EARLY_HOLDS);
            if self.known.len() >= MAX_HELLOS {
                return;
            }
        }
        // The latest says where it is now, whichever way it was learnt.
        self.known.insert(pid, Known { at, seen, when: Instant::now() });
    }

    /// The player whose client said hello from `from` lately.
    pub(super) fn hello_from(&self, from: SocketAddr) -> Option<u32> {
        self.hellos.get(&from).filter(|(_, at)| at.elapsed() < HELLO_HOLDS).map(|(pid, _)| *pid)
    }

    /// The packets taken for a peer's by a nearby address since the last call.
    #[cfg_attr(not(test), allow(dead_code))] // Called by a relay of its own, which isn't built yet.
    pub(super) fn take_nearby(&mut self) -> Vec<Nearby> {
        std::mem::take(&mut self.nearby_matches)
    }

    /// `pid`'s port index, giving it one if it has none: a free one, or the one whose player has
    /// been quiet longest, past [`OWNER_IDLE`].
    ///
    /// With `sticky`, a port freed in the last [`PORT_COOLDOWN`] is kept for the player it had
    /// (who gets it back if it asks again) and goes to nobody else while another is free. With
    /// every other port taken, the one freed longest ago is given anyway (counted, see
    /// [`State::take_recycled`]) before another player's port is taken for being quiet: no port
    /// is worse for a join than one that rested a little less.
    pub(super) fn port_for(&mut self, pid: u32) -> Option<usize> {
        if let Some(&i) = self.port_of.get(&pid) {
            return Some(i);
        }
        let i = match self.free_port(pid) {
            Some(i) => i,
            None => {
                let i = self
                    .owners
                    .iter()
                    .enumerate()
                    .filter_map(|(i, o)| o.as_ref().map(|o| (i, o.used)))
                    .filter(|(_, used)| used.elapsed() > OWNER_IDLE)
                    .min_by_key(|(_, used)| *used);
                let Some((i, _)) = i else {
                    self.turned_away = self.turned_away.saturating_add(1);
                    return None;
                };
                if let Some(old) = self.owners[i].take() {
                    self.port_of.remove(&old.pid);
                }
                i
            }
        };
        self.owners[i] = Some(Owner::new(pid));
        self.port_of.insert(pid, i);
        if let Some(f) = self.freed.get_mut(i) {
            *f = None;
        }
        Some(i)
    }

    /// A free port for `pid`: without `sticky`, the first; with it, the port `pid` had, else one
    /// not resting, else the one resting longest.
    fn free_port(&mut self, pid: u32) -> Option<usize> {
        if !self.sticky {
            return self.owners.iter().position(Option::is_none);
        }
        let resting = |f: &Option<(u32, Instant)>| f.is_some_and(|(_, at)| at.elapsed() < PORT_COOLDOWN);
        let free = |i: usize, o: &Option<Owner>| o.is_none().then_some(i);
        if let Some(i) = self.freed.iter().position(|f| f.is_some_and(|(p, _)| p == pid)).filter(|&i| self.owners[i].is_none()) {
            return Some(i);
        }
        if let Some(i) = self.owners.iter().enumerate().find_map(|(i, o)| free(i, o).filter(|&i| !resting(&self.freed[i]))) {
            return Some(i);
        }
        let i = self
            .owners
            .iter()
            .enumerate()
            .filter_map(|(i, o)| free(i, o))
            .min_by_key(|&i| self.freed[i].map(|(_, at)| at))?;
        self.recycled = self.recycled.saturating_add(1);
        Some(i)
    }

    /// How many players were given a port that was still resting since the last call.
    pub(super) fn take_recycled(&mut self) -> u32 {
        std::mem::take(&mut self.recycled)
    }

    /// Lets `peer`, seen at `seen`, send to port `i`: whether it is (not when the port has no
    /// player, or already takes [`MAX_PEERS`] others).
    pub(super) fn let_in(&mut self, i: usize, peer: u32, seen: IpAddr) -> bool {
        let Some(entry) = self.owners.get_mut(i).and_then(Option::as_mut) else {
            return false;
        };
        entry.used = Instant::now();
        entry.peers.retain(|_, p| p.heard.elapsed() < PEER_HOLDS);
        if !entry.peers.contains_key(&peer) && entry.peers.len() >= MAX_PEERS {
            return false;
        }
        let p = entry.peers.entry(peer).or_insert(Peer {
            seen,
            at: None,
            heard: Instant::now(),
            relayed: false,
            seeded: false,
        });
        if p.seen != seen {
            p.seen = seen;
            p.at = None;
            p.seeded = false;
        }
        p.heard = Instant::now();
        true
    }

    /// Where a packet that came to port `i` from `from` (seen by the server at `seen`) goes: the
    /// port to send it from and the address to send it to, once both players have sent to each
    /// other's port. Notes where the sender's packets come from.
    ///
    /// With `forward_early`, a packet whose destination hasn't sent to the sender's port yet goes
    /// on at once if the destination's address is known from its other packets (to another port,
    /// to its own, or its hello), and that address stands for its packets to the sender's port
    /// until one comes. Only players the sender's port was introduced to count, and only
    /// addresses learnt from packets that were taken for them by the rules above.
    pub(super) fn route(&mut self, i: usize, from: SocketAddr, seen: IpAddr, len: usize) -> Route {
        let now = Instant::now();
        self.sweep(now);
        let Some(owner) = self.owners.get_mut(i).and_then(Option::as_mut) else {
            return Route::Drop(Why::NoPlayer);
        };
        let to_pid = owner.pid;
        let hello = self.hellos.get(&from).filter(|(_, at)| at.elapsed() < HELLO_HOLDS).map(|(pid, _)| *pid);
        // The player sending from this address; else the one whose client said hello from it
        // (none, when that's the port's own player); else one seen at its address; else, with
        // `nearby`, the one seen near it (never for the port's own player's address).
        let mut by_nearby = false;
        let sender = match owner.peers.iter().find(|(_, p)| p.at == Some(from)) {
            Some((pid, _)) => Some(*pid),
            None => match hello {
                Some(pid) => owner.peers.contains_key(&pid).then_some(pid),
                None => owner
                    .peers
                    .iter()
                    .filter(|(_, p)| p.seen == seen && p.heard.elapsed() < PEER_HOLDS)
                    .max_by_key(|(_, p)| p.heard)
                    .map(|(pid, _)| *pid)
                    .or_else(|| {
                        let pid = (self.nearby && owner.seen != Some(seen)).then(|| owner.nearby_peer(seen)).flatten();
                        by_nearby = pid.is_some();
                        pid
                    }),
            },
        };
        let Some(sender) = sender else {
            // The player itself, trying the URL it announces: back to it, as its own router
            // would send a packet to its public address back in.
            if owner.seen == Some(seen) && hello.is_none_or(|pid| pid == to_pid) && owner.allow(len) {
                if self.forward_early {
                    self.learn(to_pid, from, Some(seen));
                }
                return Route::Forward {
                    from_port: i,
                    to: from,
                    first: None,
                };
            }
            return Route::Drop(Why::Stranger);
        };
        if by_nearby && self.nearby_matches.len() < MAX_NEARBY {
            let peer_seen = owner.peers[&sender].seen;
            self.nearby_matches.push(Nearby {
                pid: sender,
                seen: peer_seen,
                from,
            });
        }
        if !owner.allow(len) {
            self.note(sender, to_pid, len, now, Why::OverLimit.into());
            return Route::Drop(Why::OverLimit);
        }
        let first;
        {
            let peer = owner.peers.get_mut(&sender).expect("found above");
            peer.at = Some(from);
            peer.seeded = false;
            peer.heard = now;
            first = !peer.relayed;
        }
        owner.used = now;
        if self.forward_early {
            self.learn(sender, from, Some(seen));
        }
        // Sent from the sender's own port, to where the owner sends to that port from.
        let Some(&j) = self.port_of.get(&sender) else {
            self.note(sender, to_pid, len, now, Why::NotYet.into());
            return Route::Drop(Why::NotYet);
        };
        let direct = self.owners[j].as_ref().and_then(|o| o.peers.get(&to_pid)).and_then(|p| p.at);
        let back = match direct {
            Some(back) => back,
            None => match self.early_back(j, to_pid, now) {
                Some(back) => {
                    if let Some(peer) = self.owners[j].as_mut().and_then(|o| o.peers.get_mut(&to_pid)) {
                        peer.at = Some(back);
                        peer.seeded = true;
                    }
                    back
                }
                None => {
                    self.note(sender, to_pid, len, now, Why::NotYet.into());
                    return Route::Drop(Why::NotYet);
                }
            },
        };
        // Until the destination has sent to the sender's port itself, the two haven't reached
        // each other through the relay: that isn't told (and doesn't pin them to it) yet.
        let seeded = self.owners[j].as_ref().and_then(|o| o.peers.get(&to_pid)).is_some_and(|p| p.seeded);
        let first = (first && !seeded).then_some((sender, to_pid));
        if first.is_some() {
            if let Some(peer) = self.owners[i].as_mut().and_then(|o| o.peers.get_mut(&sender)) {
                peer.relayed = true;
            }
        }
        self.note(sender, to_pid, len, now, Outcome::Forwarded { early: seeded });
        Route::Forward { from_port: j, to: back, first }
    }

    /// The address to send `to_pid`'s packets from sender's port `j` to when it hasn't sent there
    /// yet: where its other packets came from lately, if it may send to port `j` and was seen at
    /// the address it's known at (or its hello said it).
    fn early_back(&self, j: usize, to_pid: u32, now: Instant) -> Option<SocketAddr> {
        if !self.forward_early {
            return None;
        }
        let peer = self.owners[j].as_ref()?.peers.get(&to_pid).filter(|p| p.heard.elapsed() < PEER_HOLDS)?;
        let known = self.known.get(&to_pid).filter(|k| now.saturating_duration_since(k.when) < EARLY_HOLDS)?;
        known.seen.is_none_or(|seen| seen == peer.seen).then_some(known.at)
    }

    /// Counts a packet between `a` and `b`.
    fn note(&mut self, a: u32, b: u32, len: usize, now: Instant, outcome: Outcome) {
        let key = (a.min(b), a.max(b));
        if !self.pairs.contains_key(&key) && self.pairs.len() >= MAX_PAIRS {
            return;
        }
        let pair = self.pairs.entry(key).or_insert_with(|| Pair::new(now));
        pair.last = now;
        pair.max_len = pair.max_len.max(len);
        match outcome {
            Outcome::Forwarded { early } => {
                pair.forwarded = pair.forwarded.saturating_add(1);
                pair.early = pair.early.saturating_add(u32::from(early));
                pair.first_forward.get_or_insert_with(|| now.saturating_duration_since(pair.started));
            }
            Outcome::Dropped(Why::OverLimit) => pair.over_limit = pair.over_limit.saturating_add(1),
            Outcome::Dropped(_) => pair.not_yet = pair.not_yet.saturating_add(1),
        }
    }

    /// Ends the pairs quiet for [`PAIR_QUIET`], looking every [`SWEEP_EVERY`], and forgets
    /// addresses nobody will use.
    fn sweep(&mut self, now: Instant) {
        if self.swept.is_some_and(|at| now.saturating_duration_since(at) < SWEEP_EVERY) {
            return;
        }
        self.swept = Some(now);
        let quiet: Vec<(u32, u32)> = self
            .pairs
            .iter()
            .filter(|(_, p)| now.saturating_duration_since(p.last) >= PAIR_QUIET)
            .map(|(k, _)| *k)
            .collect();
        for key in quiet {
            self.end_pair(key);
        }
        self.known.retain(|_, k| now.saturating_duration_since(k.when) < EARLY_HOLDS);
    }

    fn end_pair(&mut self, key: (u32, u32)) {
        if let Some(pair) = self.pairs.remove(&key) {
            if self.ended.len() >= MAX_ENDED {
                self.ended.remove(0);
            }
            self.ended.push(pair.summary(key.0, key.1));
        }
    }

    /// Looks for pairs gone quiet now, not only when the next packet comes.
    #[allow(dead_code)] // The relay node uses it; the server's own relay shares this file.
    pub(super) fn sweep_now(&mut self) {
        self.sweep(Instant::now());
    }

    /// The counters of the pairs still going.
    #[allow(dead_code)] // The relay node uses it; the server's own relay shares this file.
    pub(super) fn running(&self) -> Vec<PairSummary> {
        self.pairs.iter().map(|(k, p)| p.summary(k.0, k.1)).collect()
    }

    /// The pairs that ended (their players signed out, or both fell quiet) since the last call.
    pub(super) fn take_ended(&mut self) -> Vec<PairSummary> {
        std::mem::take(&mut self.ended)
    }

    /// `pid` signed out: its port goes back, and it's let in nowhere.
    pub(super) fn gone(&mut self, pid: u32) {
        if let Some(i) = self.port_of.remove(&pid) {
            self.owners[i] = None;
            if self.sticky {
                if let Some(f) = self.freed.get_mut(i) {
                    *f = Some((pid, Instant::now()));
                }
            }
        }
        for owner in self.owners.iter_mut().flatten() {
            owner.peers.remove(&pid);
        }
        self.known.remove(&pid);
        let ended: Vec<(u32, u32)> = self.pairs.keys().filter(|(a, b)| *a == pid || *b == pid).copied().collect();
        for key in ended {
            self.end_pair(key);
        }
    }
}

/// What became of a packet, for a pair's counters.
#[derive(Clone, Copy)]
enum Outcome {
    Forwarded { early: bool },
    Dropped(Why),
}

impl From<Why> for Outcome {
    fn from(why: Why) -> Self {
        Self::Dropped(why)
    }
}

/// Why a packet wasn't forwarded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Why {
    /// The port has no player.
    NoPlayer,
    /// From no one the port's player was introduced to.
    Stranger,
    /// Over the port's limits this second.
    OverLimit,
    /// The other player hasn't sent to the sender's port yet.
    NotYet,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Route {
    Drop(Why),
    /// Send from port index `from_port` to `to`; `first` names the two players the first time a
    /// packet goes from one to the other.
    Forward {
        from_port: usize,
        to: SocketAddr,
        first: Option<(u32, u32)>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addr(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn warp_players_are_relayed_whatever_their_client_says() {
        assert_eq!(relayed_network("104.28.202.217".parse().unwrap()), Some("Cloudflare WARP"));
        assert_eq!(relayed_network("104.28.0.1".parse().unwrap()), Some("Cloudflare WARP"));
        assert_eq!(relayed_network("104.29.0.1".parse().unwrap()), None);
        assert_eq!(relayed_network("114.23.110.139".parse().unwrap()), None);
        assert_eq!(
            relayed_network("::ffff:104.28.1.1".parse().unwrap()),
            Some("Cloudflare WARP"),
            "as a dual-stack socket sees it"
        );
        assert_eq!(relayed_network("2606:4700::1".parse().unwrap()), None);
    }

    fn introduce(state: &mut State, owner: u32, peer: u32, seen: &str) -> usize {
        let i = state.port_for(owner).unwrap();
        state.owners[i].as_mut().unwrap().peers.insert(
            peer,
            Peer {
                seen: seen.parse().unwrap(),
                at: None,
                heard: Instant::now(),
                relayed: false,
                seeded: false,
            },
        );
        i
    }

    /// Two players behind symmetric NATs: each port takes the other's packets once it's sent
    /// there, and a packet goes from the sender's port to where the receiver sends to it from.
    #[test]
    fn packets_go_between_introduced_players_once_both_have_sent() {
        let mut s = State::new(4);
        // A (1) is given B's (2) URL, and B A's.
        let b_port = introduce(&mut s, 2, 1, "198.51.100.1");
        let a_port = introduce(&mut s, 1, 2, "203.0.113.2");
        let a_at_b = addr("198.51.100.1:40001");
        let b_at_a = addr("203.0.113.2:50002");
        // A sends first: B hasn't sent to A's port, so there's nowhere to send it yet.
        assert_eq!(s.route(b_port, a_at_b, "198.51.100.1".parse().unwrap(), 20), Route::Drop(Why::NotYet));
        // B sends to A's port: it goes to A, from B's port, where A sent to B's port from.
        assert_eq!(
            s.route(a_port, b_at_a, "203.0.113.2".parse().unwrap(), 20),
            Route::Forward {
                from_port: b_port,
                to: a_at_b,
                first: Some((2, 1))
            }
        );
        // And now A's packets go to B, from A's port.
        assert_eq!(
            s.route(b_port, a_at_b, "198.51.100.1".parse().unwrap(), 20),
            Route::Forward {
                from_port: a_port,
                to: b_at_a,
                first: Some((1, 2))
            }
        );
        assert_eq!(
            s.route(b_port, a_at_b, "198.51.100.1".parse().unwrap(), 20),
            Route::Forward {
                from_port: a_port,
                to: b_at_a,
                first: None
            }
        );
    }

    /// Two players behind one address (1 and 3, at 198.51.100.1) both play 2 through the relay:
    /// their hellos tell their packets apart, where the address alone would take the latest.
    #[test]
    fn hellos_tell_apart_players_behind_one_address() {
        let mut s = State::new(4);
        let house = "198.51.100.1";
        let b_port = introduce(&mut s, 2, 1, house);
        introduce(&mut s, 2, 3, house);
        let one = addr("198.51.100.1:40001");
        let three = addr("198.51.100.1:40003");
        s.said_hello(one, 1);
        s.said_hello(three, 3);
        let one_port = introduce(&mut s, 1, 2, "203.0.113.2");
        let three_port = introduce(&mut s, 3, 2, "203.0.113.2");
        // 2 sends to 1's and 3's ports, so both have somewhere to go.
        let _ = s.route(one_port, addr("203.0.113.2:50001"), "203.0.113.2".parse().unwrap(), 20);
        let _ = s.route(three_port, addr("203.0.113.2:50003"), "203.0.113.2".parse().unwrap(), 20);
        // 3 sends first (the latest heard at the address would be either), then 1.
        let Route::Forward { from_port, .. } = s.route(b_port, three, house.parse().unwrap(), 20) else {
            panic!("3's packet is forwarded");
        };
        assert_eq!(from_port, three_port, "from 3's own port");
        let Route::Forward { from_port, .. } = s.route(b_port, one, house.parse().unwrap(), 20) else {
            panic!("1's packet is forwarded");
        };
        assert_eq!(from_port, one_port, "from 1's own port");
        // A hello of a player 2 was never introduced to: dropped, not taken for 1 or 3.
        let four = addr("198.51.100.1:40004");
        s.said_hello(four, 4);
        assert_eq!(s.route(b_port, four, house.parse().unwrap(), 20), Route::Drop(Why::Stranger));
        assert_eq!(hello_tag(&[0xC7, 0x0C, 0x4E, 0x11, 1, 0, 0, 0, 0, 0, 0, 0]), Some(1));
        assert_eq!(hello_tag(&[0xC7, 0x0C, 0x4E, 0x11, 1]), None);
    }

    #[test]
    fn a_player_sending_to_its_own_port_gets_it_back() {
        let mut s = State::new(2);
        let i = s.port_for(1).unwrap();
        s.owners[i].as_mut().unwrap().seen = Some("198.51.100.1".parse().unwrap());
        let me = addr("198.51.100.1:40001");
        assert_eq!(
            s.route(i, me, "198.51.100.1".parse().unwrap(), 14),
            Route::Forward {
                from_port: i,
                to: me,
                first: None
            }
        );
        assert_eq!(s.route(i, addr("203.0.113.9:1"), "203.0.113.9".parse().unwrap(), 14), Route::Drop(Why::Stranger));
    }

    #[test]
    fn strangers_and_players_never_introduced_are_dropped() {
        let mut s = State::new(4);
        let b_port = introduce(&mut s, 2, 1, "198.51.100.1");
        introduce(&mut s, 1, 2, "203.0.113.2");
        let stranger = addr("192.0.2.9:1234");
        assert_eq!(s.route(b_port, stranger, "192.0.2.9".parse().unwrap(), 20), Route::Drop(Why::Stranger));
        // A third player at its own address, introduced to nobody.
        assert_eq!(s.route(b_port, addr("203.0.113.3:1"), "203.0.113.3".parse().unwrap(), 20), Route::Drop(Why::Stranger));
        assert_eq!(
            s.route(3, addr("198.51.100.1:1"), "198.51.100.1".parse().unwrap(), 20),
            Route::Drop(Why::NoPlayer),
            "a port nobody has"
        );
    }

    #[test]
    fn a_port_is_taken_back_when_its_player_signs_out_or_from_the_quietest_when_all_are_taken() {
        let mut s = State::new(2);
        let a = s.port_for(1).unwrap();
        let b = s.port_for(2).unwrap();
        assert_ne!(a, b);
        assert_eq!(s.port_for(1), Some(a), "kept");
        assert_eq!(s.turned_away, 0);
        assert_eq!(s.port_for(3), None, "all taken, none quiet long enough");
        assert_eq!(s.turned_away, 1, "counted, for the warning");
        s.owners[b].as_mut().unwrap().used = Instant::now().checked_sub(OWNER_IDLE * 2).unwrap();
        assert_eq!(s.port_for(3), Some(b), "the quiet player's");
        assert!(!s.port_of.contains_key(&2));
        introduce(&mut s, 3, 1, "198.51.100.1");
        s.gone(1);
        assert_eq!(s.port_of.get(&1), None);
        assert!(s.owners[b].as_ref().unwrap().peers.is_empty(), "let in nowhere");
    }

    #[test]
    fn a_port_forwards_only_so_much_a_second() {
        let mut owner = Owner::new(1);
        assert!((0..PACKETS_PER_SECOND).all(|_| owner.allow(10)));
        assert!(!owner.allow(10));
        let mut owner = Owner::new(1);
        assert!(!owner.allow(BYTES_PER_SECOND as usize + 1));
    }

    #[test]
    fn a_port_lets_in_so_many_peers_and_a_new_address_forgets_the_old_one() {
        let mut s = State::new(1);
        assert!(!s.let_in(0, 2, ip("198.51.100.1")), "a port nobody has");
        let i = s.port_for(1).unwrap();
        assert!(s.let_in(i, 2, ip("198.51.100.1")));
        s.owners[i].as_mut().unwrap().peers.get_mut(&2).unwrap().at = Some(addr("198.51.100.1:40001"));
        assert!(s.let_in(i, 2, ip("198.51.100.1")));
        assert!(s.owners[i].as_ref().unwrap().peers[&2].at.is_some(), "same address: kept");
        assert!(s.let_in(i, 2, ip("198.51.100.7")));
        assert!(s.owners[i].as_ref().unwrap().peers[&2].at.is_none(), "another address: learned again");
        for peer in 3..=u32::try_from(MAX_PEERS).unwrap() + 1 {
            assert!(s.let_in(i, peer, ip("203.0.113.1")));
        }
        assert!(!s.let_in(i, 1000, ip("203.0.113.1")), "full");
        assert!(s.let_in(i, 2, ip("198.51.100.7")), "one already in still is");
    }

    /// A WARP player's game reaches the relay from another exit of its network than the one the
    /// server saw: with `nearby`, taken for it, and told.
    #[test]
    fn nearby_takes_a_packet_from_the_same_relayed_network_or_24() {
        let mut s = State::new(4);
        let b_port = introduce(&mut s, 2, 1, "104.28.10.1");
        let a_port = introduce(&mut s, 1, 2, "203.0.113.2");
        let b_at_a = addr("203.0.113.2:50002");
        let _ = s.route(a_port, b_at_a, ip("203.0.113.2"), 20);
        let warp = addr("104.28.200.9:40001");
        assert_eq!(s.route(b_port, warp, ip("104.28.200.9"), 20), Route::Drop(Why::Stranger), "off: as the server's own relay");
        s.nearby = true;
        assert_eq!(
            s.route(b_port, warp, ip("104.28.200.9"), 20),
            Route::Forward {
                from_port: a_port,
                to: b_at_a,
                first: Some((1, 2))
            }
        );
        assert_eq!(
            s.take_nearby(),
            vec![Nearby {
                pid: 1,
                seen: ip("104.28.10.1"),
                from: warp
            }]
        );
        // From then on it's known by the address its packets come from.
        assert!(matches!(s.route(b_port, warp, ip("104.28.200.9"), 20), Route::Forward { .. }));
        assert!(s.take_nearby().is_empty());

        // The same /24 (a carrier's NAT), not the same /16.
        let mut s = State::new(4);
        s.nearby = true;
        let b_port = introduce(&mut s, 2, 1, "198.51.100.1");
        assert_eq!(s.route(b_port, addr("198.51.100.77:1"), ip("198.51.100.77"), 20), Route::Drop(Why::NotYet), "taken for 1");
        assert_eq!(s.take_nearby().len(), 1);
        assert_eq!(s.route(b_port, addr("198.51.101.1:1"), ip("198.51.101.1"), 20), Route::Drop(Why::Stranger), "another /24");
        assert!(!near(ip("2001:db8::1"), ip("2001:db8::2")), "IPv4 only");
        assert!(near(ip("::ffff:198.51.100.1"), ip("198.51.100.200")));
    }

    #[test]
    fn nearby_refuses_when_several_peers_could_be_meant_or_it_is_the_ports_own_player() {
        let mut s = State::new(4);
        s.nearby = true;
        let b_port = introduce(&mut s, 2, 1, "198.51.100.1");
        introduce(&mut s, 2, 3, "198.51.100.2");
        assert_eq!(
            s.route(b_port, addr("198.51.100.9:1"), ip("198.51.100.9"), 20),
            Route::Drop(Why::Stranger),
            "1 or 3: neither"
        );
        assert!(s.take_nearby().is_empty());
        // An exact address still wins over a nearby one.
        assert_eq!(s.route(b_port, addr("198.51.100.2:1"), ip("198.51.100.2"), 20), Route::Drop(Why::NotYet), "3's");
        assert!(s.take_nearby().is_empty());
        // The port's own player, trying its own URL, isn't taken for a peer near it.
        let mut s = State::new(4);
        s.nearby = true;
        let b_port = introduce(&mut s, 2, 1, "198.51.100.1");
        s.owners[b_port].as_mut().unwrap().seen = Some(ip("198.51.100.50"));
        let me = addr("198.51.100.50:40001");
        assert_eq!(
            s.route(b_port, me, ip("198.51.100.50"), 20),
            Route::Forward {
                from_port: b_port,
                to: me,
                first: None
            }
        );
        assert!(s.take_nearby().is_empty());
    }

    /// A joiner (1) and a host (2), each introduced to the other's port; the host has sent only to
    /// its own port (a probe of the URL it announces) so far. Returns (host's port, joiner's port).
    fn joiner_and_host(s: &mut State) -> (usize, usize) {
        let host_port = introduce(s, 2, 1, "198.51.100.1");
        let joiner_port = introduce(s, 1, 2, "203.0.113.2");
        s.owners[host_port].as_mut().unwrap().seen = Some(ip("203.0.113.2"));
        (host_port, joiner_port)
    }

    const JOINER: &str = "198.51.100.1:40001";
    const HOST: &str = "203.0.113.2:50002";

    #[test]
    fn without_forward_early_a_packet_waits_for_the_other_to_send_to_its_port() {
        let mut s = State::new(4);
        assert!(!s.forward_early, "off by default");
        let (host_port, _) = joiner_and_host(&mut s);
        // The host's probe of its own URL, then the joiner's packets: all dropped as before.
        let _ = s.route(host_port, addr(HOST), ip("203.0.113.2"), 20);
        for _ in 0..3 {
            assert_eq!(s.route(host_port, addr(JOINER), ip("198.51.100.1"), 20), Route::Drop(Why::NotYet));
        }
        assert!(s.known.is_empty(), "nothing is learnt either");
    }

    #[test]
    fn with_forward_early_a_packet_goes_on_at_once_to_the_address_the_other_probed_from() {
        let mut s = State::new(4);
        s.forward_early = true;
        let (host_port, joiner_port) = joiner_and_host(&mut s);
        // Nothing known of the host yet: dropped.
        assert_eq!(s.route(host_port, addr(JOINER), ip("198.51.100.1"), 20), Route::Drop(Why::NotYet));
        // The host's packet to its own port tells where it is.
        let _ = s.route(host_port, addr(HOST), ip("203.0.113.2"), 20);
        // The joiner's next packet goes on, from the joiner's port, to the host. Nothing is told
        // as reached yet.
        assert_eq!(
            s.route(host_port, addr(JOINER), ip("198.51.100.1"), 20),
            Route::Forward {
                from_port: joiner_port,
                to: addr(HOST),
                first: None
            }
        );
        assert!(!s.owners[host_port].as_ref().unwrap().peers[&1].relayed);
        // The return path is seeded: the host's packet from there to the joiner's port is the host's.
        assert_eq!(s.owners[joiner_port].as_ref().unwrap().peers[&2].at, Some(addr(HOST)));
        // When the host really sends to the joiner's port, they have reached each other.
        assert_eq!(
            s.route(joiner_port, addr(HOST), ip("203.0.113.2"), 20),
            Route::Forward {
                from_port: host_port,
                to: addr(JOINER),
                first: Some((2, 1))
            }
        );
        assert!(!s.owners[joiner_port].as_ref().unwrap().peers[&2].seeded);
        assert_eq!(
            s.route(host_port, addr(JOINER), ip("198.51.100.1"), 20),
            Route::Forward {
                from_port: joiner_port,
                to: addr(HOST),
                first: Some((1, 2))
            }
        );
    }

    #[test]
    fn a_seeded_address_gives_way_to_the_one_the_other_really_sends_to_the_port_from() {
        let mut s = State::new(4);
        s.forward_early = true;
        let (host_port, joiner_port) = joiner_and_host(&mut s);
        let _ = s.route(host_port, addr(HOST), ip("203.0.113.2"), 20);
        let _ = s.route(host_port, addr(JOINER), ip("198.51.100.1"), 20);
        // The host's router gave this port another mapping than its probe had.
        let real = addr("203.0.113.2:50999");
        assert!(matches!(s.route(joiner_port, real, ip("203.0.113.2"), 20), Route::Forward { .. }));
        assert_eq!(s.owners[joiner_port].as_ref().unwrap().peers[&2].at, Some(real));
        let Route::Forward { to, .. } = s.route(host_port, addr(JOINER), ip("198.51.100.1"), 20) else {
            panic!("forwarded");
        };
        assert_eq!(to, real);
    }

    #[test]
    fn a_hello_or_a_packet_to_another_port_also_tells_where_a_player_is() {
        // The host's hello.
        let mut s = State::new(4);
        s.forward_early = true;
        let (host_port, joiner_port) = joiner_and_host(&mut s);
        s.said_hello(addr(HOST), 2);
        // Another address of the host's network than the server saw it at: a hello names it anyway.
        s.said_hello(addr("192.0.2.77:50002"), 2);
        let Route::Forward { to, .. } = s.route(host_port, addr(JOINER), ip("198.51.100.1"), 20) else {
            panic!("forwarded on the hello");
        };
        assert_eq!(to, addr("192.0.2.77:50002"));
        // A packet to a port of a third player, from where the host is seen.
        let mut s = State::new(4);
        s.forward_early = true;
        let (host_port, _) = joiner_and_host(&mut s);
        let third_port = introduce(&mut s, 3, 2, "203.0.113.2");
        let _ = s.route(third_port, addr("203.0.113.2:50077"), ip("203.0.113.2"), 20);
        let Route::Forward { to, .. } = s.route(host_port, addr(JOINER), ip("198.51.100.1"), 20) else {
            panic!("forwarded on the packet to another port");
        };
        assert_eq!(to, addr("203.0.113.2:50077"));
        let _ = joiner_port;
    }

    #[test]
    fn nothing_is_forwarded_from_or_learnt_from_a_stranger() {
        let mut s = State::new(4);
        s.forward_early = true;
        let (host_port, joiner_port) = joiner_and_host(&mut s);
        let _ = s.route(host_port, addr(HOST), ip("203.0.113.2"), 20);
        // A stranger sends to the host's port: dropped, not taken for the joiner.
        let stranger = addr("192.0.2.9:1234");
        assert_eq!(s.route(host_port, stranger, ip("192.0.2.9"), 20), Route::Drop(Why::Stranger));
        // A stranger sending to the joiner's port from the host's address is not the host: seen
        // elsewhere, so not identified, and the address isn't learnt for anyone.
        assert_eq!(s.route(joiner_port, addr("192.0.2.9:50002"), ip("192.0.2.9"), 20), Route::Drop(Why::Stranger));
        assert_eq!(s.known[&2].at, addr(HOST), "still the host's own");
        assert!(!s.known.contains_key(&1), "the joiner has sent nothing identified");
        // A hello of a player the port was never introduced to, naming another address.
        s.said_hello(addr("192.0.2.9:50002"), 9);
        assert_eq!(s.route(host_port, addr("192.0.2.9:50002"), ip("192.0.2.9"), 20), Route::Drop(Why::Stranger));
    }

    #[test]
    fn an_address_is_used_only_for_a_player_introduced_to_the_port_and_seen_there_and_not_too_old() {
        // The destination may not send to the sender's port: nothing goes on.
        let mut s = State::new(4);
        s.forward_early = true;
        let host_port = introduce(&mut s, 2, 1, "198.51.100.1");
        let joiner_port = s.port_for(1).unwrap(); // 1 has a port, but 2 was never let in at it
        let _ = joiner_port;
        s.owners[host_port].as_mut().unwrap().seen = Some(ip("203.0.113.2"));
        let _ = s.route(host_port, addr(HOST), ip("203.0.113.2"), 20);
        assert_eq!(s.route(host_port, addr(JOINER), ip("198.51.100.1"), 20), Route::Drop(Why::NotYet));
        // Known at another address than the one it's introduced as: not used (but a hello's is).
        let mut s = State::new(4);
        s.forward_early = true;
        let (host_port, _) = joiner_and_host(&mut s);
        s.learn(2, addr("192.0.2.5:1"), Some(ip("192.0.2.5")));
        assert_eq!(s.route(host_port, addr(JOINER), ip("198.51.100.1"), 20), Route::Drop(Why::NotYet));
        // Too old.
        let mut s = State::new(4);
        s.forward_early = true;
        let (host_port, _) = joiner_and_host(&mut s);
        let _ = s.route(host_port, addr(HOST), ip("203.0.113.2"), 20);
        s.known.get_mut(&2).unwrap().when = Instant::now().checked_sub(EARLY_HOLDS * 2).unwrap();
        assert_eq!(s.route(host_port, addr(JOINER), ip("198.51.100.1"), 20), Route::Drop(Why::NotYet));
    }

    #[test]
    fn a_pairs_counters_are_told_when_a_player_signs_out_or_both_fall_quiet() {
        let mut s = State::new(4);
        s.forward_early = true;
        let (host_port, joiner_port) = joiner_and_host(&mut s);
        let _ = s.route(host_port, addr(JOINER), ip("198.51.100.1"), 100); // not yet
        let _ = s.route(host_port, addr(HOST), ip("203.0.113.2"), 20); // the host's probe: no pair
        let _ = s.route(host_port, addr(JOINER), ip("198.51.100.1"), 1500); // early
        let _ = s.route(joiner_port, addr(HOST), ip("203.0.113.2"), 20); // direct
        assert!(s.take_ended().is_empty());
        s.gone(2);
        let ended = s.take_ended();
        assert_eq!(ended.len(), 1);
        let pair = &ended[0];
        assert_eq!(
            (pair.a, pair.b, pair.forwarded, pair.early, pair.not_yet, pair.over_limit, pair.max_len),
            (1, 2, 2, 1, 1, 0, 1500)
        );
        assert!(pair.first_forward.is_some());
        assert!(pair.to_string().contains("largest datagram 1500 bytes"));
        assert!(s.take_ended().is_empty() && s.pairs.is_empty());
        // Quiet: swept.
        let mut s = State::new(4);
        let (host_port, _) = joiner_and_host(&mut s);
        let _ = s.route(host_port, addr(JOINER), ip("198.51.100.1"), 10);
        s.pairs.get_mut(&(1, 2)).unwrap().last = Instant::now().checked_sub(PAIR_QUIET * 2).unwrap();
        s.swept = None;
        let _ = s.route(host_port, addr("192.0.2.9:1"), ip("192.0.2.9"), 10);
        assert_eq!(s.take_ended().len(), 1);
    }

    #[test]
    fn ports_are_given_in_order_and_at_once_again_when_not_sticky() {
        let mut s = State::new(3);
        assert_eq!(s.port_for(1), Some(0));
        assert_eq!(s.port_for(2), Some(1));
        s.gone(1);
        assert_eq!(s.port_for(3), Some(0), "the freed port goes straight to the next player");
    }

    #[test]
    fn a_sticky_port_rests_for_everyone_else_and_goes_back_to_its_player() {
        let mut s = State::new(3);
        s.sticky = true;
        assert_eq!(s.port_for(1), Some(0));
        assert_eq!(s.port_for(2), Some(1));
        assert_eq!(s.port_for(1), Some(0), "kept while it lives");
        s.gone(1);
        assert_eq!(s.port_for(3), Some(2), "another free port, not the one resting");
        s.gone(3);
        assert_eq!(s.port_for(1), Some(0), "back to its player, even though 2 is free too");
        s.gone(1);
        s.gone(3);
        // 0 and 2 rest, 1 is taken: another player gets the one that rested longest.
        s.freed[0] = Some((1, Instant::now().checked_sub(Duration::from_secs(20)).unwrap()));
        assert_eq!(s.take_recycled(), 0);
        assert_eq!(s.port_for(4), Some(0), "nothing else free: the one resting longest");
        assert_eq!(s.take_recycled(), 1, "counted");
        // Rested long enough: a port like any other.
        s.gone(4);
        s.freed[0] = Some((4, Instant::now().checked_sub(PORT_COOLDOWN + Duration::from_secs(1)).unwrap()));
        assert_eq!(s.port_for(5), Some(0));
        assert_eq!(s.take_recycled(), 0);
        assert_eq!(s.freed[0], None, "no longer anyone's");
    }

    #[test]
    fn a_resting_port_is_used_before_another_players_is_taken_for_being_quiet() {
        let mut s = State::new(2);
        s.sticky = true;
        s.port_for(1).unwrap();
        s.port_for(2).unwrap();
        s.owners[1].as_mut().unwrap().used = Instant::now().checked_sub(OWNER_IDLE * 2).unwrap();
        s.gone(1);
        assert_eq!(s.port_for(3), Some(0), "the one 1 left, not 2's");
        assert!(s.port_of.contains_key(&2));
        assert_eq!(s.take_recycled(), 1);
    }
}
