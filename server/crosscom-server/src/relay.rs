//! The relay: match traffic between players whose games can't reach each other, through the
//! server.
//!
//! Matches are peer to peer, and the server only introduces players (`nat`). Two players behind
//! routers that give each destination its own port (a symmetric NAT: Cloudflare's WARP, many
//! mobile carriers) can't punch through to each other, and a player behind one can reach only a
//! host whose router forwards its port. The relay is the way round: no client is needed for it,
//! as the game only ever sends to station URLs.
//!
//! - A player whose station URLs the server gives another player gets a relay port of its own
//!   (from `relay_ports`), and the URLs it's given end with one more: the server's address at that
//!   port, with the same parameters (`PID`, `RVCID`) as its own. Whatever the other player's game
//!   sends there goes to it.
//! - The server forwards a packet that arrives at player B's port from player A to B, sending it
//!   from A's port, to the address B's game last sent to A's port from. So each game sees the
//!   other at the relay URL it was given, and each router lets the answers in: they come from
//!   where its game sent to. A packet is only forwarded once both have sent to each other's port.
//! - Only between players the server introduced: each port takes packets from the players it
//!   was given to (`introduce`, as their URLs are handed out or a NAT probe is set up), known by
//!   the address the server sees their games at, and for as long as they keep sending. So the
//!   relay reaches no one a direct connection couldn't, and the ports are no use to anyone else.
//! - A player whose own router needs it is told its relay URL by the address echo, as where the
//!   server sees it: its client reports a symmetric NAT and no forward, or a join between it and
//!   another player failed within seconds (`failed_join`: clients can't tell every router that
//!   keeps a port per destination, so a failed join is the surer sign), or its game reached
//!   another through the relay (from the URL it was given last), or `relay_all` is on. Its
//!   game then announces that URL itself, first, to the server and to the players it plays with:
//!   when a party's host starts a match, its players look for it where it says it is, and a host
//!   behind such a router would otherwise name an address nobody reaches. A player's packets to
//!   its own port come back to it, as its router would loop them back.
//! - A port goes back to the pool when its player signs out, or has been quiet a while and
//!   another player needs one; packets over a port's limits are dropped.

use std::collections::HashMap;
use std::net::IpAddr;
use std::net::SocketAddr;
use std::net::UdpSocket;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::time::Duration;
use std::time::Instant;

use quazal::rmc::types::StationURL;
use slog::debug;
use slog::info;
use slog::warn;
use slog::Logger;

/// The most relay ports a setting may ask for.
pub const MAX_PORTS: usize = 256;
/// The relay ports when `relay_ports` isn't set: this many after the secure server's port.
pub const DEFAULT_PORTS: u16 = 16;
/// How long a peer is let in after its introduction, or after its last packet.
const PEER_HOLDS: Duration = Duration::from_secs(10 * 60);
/// How long players whose join failed, or who reached another player through the relay, are
/// relayed.
const AFTER_FAILED_JOIN: Duration = Duration::from_secs(2 * 3600);
/// How long a port's player has been quiet when another player may have its port, with every
/// port taken.
const OWNER_IDLE: Duration = Duration::from_secs(2 * 60);
/// The most a port forwards a second: packets and bytes. A match's traffic between two games is
/// a few dozen packets a second.
const PACKETS_PER_SECOND: u32 = 2000;
const BYTES_PER_SECOND: u32 = 4 * 1024 * 1024;
/// The largest packet forwarded: any UDP datagram. The game sends some of several KiB, in
/// fragments, as a match loads.
const MAX_PACKET: usize = 65_507;
/// How often a port tells what it didn't forward.
const DROPS_EVERY: Duration = Duration::from_secs(10);
/// How often the relay says players went without a port because every one was taken.
const FULL_EVERY: Duration = Duration::from_secs(60);
/// The most players one port takes packets from.
const MAX_PEERS: usize = 32;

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

/// The tag in a hello packet, if `data` is one.
fn hello_tag(data: &[u8]) -> Option<u64> {
    (data.len() == HELLO_LEN && data[..4] == HELLO_MAGIC).then(|| u64::from_le_bytes(data[4..].try_into().expect("8 bytes")))
}

/// The relay ports: `relay_ports` as set (`"21032-21047"`, `"off"`), or unset, the
/// [`DEFAULT_PORTS`] after `secure_port`.
///
/// # Errors
/// The setting isn't a port range or `off`, or is too long.
pub fn ports_from(setting: Option<&str>, secure_port: u16) -> Result<Vec<u16>, String> {
    let bad = |s: &str| format!("relay_ports {s:?} isn't a range of ports (such as 21032-21047) or \"off\"");
    let (first, last) = match setting.map(str::trim) {
        None | Some("") => (secure_port.saturating_add(1), secure_port.saturating_add(DEFAULT_PORTS)),
        Some(off) if off.eq_ignore_ascii_case("off") => return Ok(Vec::new()),
        Some(range) => {
            let (a, b) = range.split_once('-').unwrap_or((range, range));
            let a: u16 = a.trim().parse().map_err(|_| bad(range))?;
            let b: u16 = b.trim().parse().map_err(|_| bad(range))?;
            if a == 0 || b < a {
                return Err(bad(range));
            }
            (a, b)
        }
    };
    let ports: Vec<u16> = (first..=last).collect();
    if ports.len() > MAX_PORTS {
        return Err(format!("relay_ports has {} ports; at most {MAX_PORTS}", ports.len()));
    }
    Ok(ports)
}

/// A player let in at a port.
struct Peer {
    /// Where the server sees its game (`here::seen`).
    seen: IpAddr,
    /// The address its packets to this port come from, once one has.
    at: Option<SocketAddr>,
    /// Its introduction, or its last packet.
    heard: Instant,
    /// Whether a packet from it has been forwarded yet (for the log).
    relayed: bool,
}

/// A port's player, and who may send to it.
struct Owner {
    pid: u32,
    /// Where the server sees its game, once the address echo gave it its relay URL.
    seen: Option<IpAddr>,
    /// The server's address in the relay URL its game announces (see [`Relay::echo`]).
    announced: Option<IpAddr>,
    peers: HashMap<u32, Peer>,
    used: Instant,
    /// This second's packets and bytes.
    second: Instant,
    packets: u32,
    bytes: u32,
}

impl Owner {
    fn new(pid: u32) -> Self {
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
}

#[derive(Default)]
struct State {
    /// Players relayed since a join of theirs failed or their games reached each other through
    /// the relay, and when.
    failed: HashMap<u32, Instant>,
    /// By port index.
    owners: Vec<Option<Owner>>,
    /// Each player's port index.
    port_of: HashMap<u32, usize>,
    /// The player each address said hello from, and when.
    hellos: HashMap<SocketAddr, (u32, Instant)>,
    /// Players who needed a port while every one was taken and in use, since the relay last
    /// said so, and when it did.
    turned_away: u32,
    told_full: Option<Instant>,
}

impl State {
    /// `pid`'s client said hello from `from`.
    fn said_hello(&mut self, from: SocketAddr, pid: u32) {
        if self.hellos.len() >= MAX_HELLOS && !self.hellos.contains_key(&from) {
            self.hellos.retain(|_, (_, at)| at.elapsed() < HELLO_HOLDS);
            if self.hellos.len() >= MAX_HELLOS {
                return;
            }
        }
        self.hellos.insert(from, (pid, Instant::now()));
    }

    /// The player whose client said hello from `from` lately.
    fn hello_from(&self, from: SocketAddr) -> Option<u32> {
        self.hellos.get(&from).filter(|(_, at)| at.elapsed() < HELLO_HOLDS).map(|(pid, _)| *pid)
    }

    /// `pid`'s port index, giving it one if it has none: a free one, or the one whose player has
    /// been quiet longest, past [`OWNER_IDLE`].
    fn port_for(&mut self, pid: u32) -> Option<usize> {
        if let Some(&i) = self.port_of.get(&pid) {
            return Some(i);
        }
        let i = match self.owners.iter().position(Option::is_none) {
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
        Some(i)
    }

    /// Where a packet that came to port `i` from `from` (seen by the server at `seen`) goes: the
    /// port to send it from and the address to send it to, once both players have sent to each
    /// other's port. Notes where the sender's packets come from.
    fn route(&mut self, i: usize, from: SocketAddr, seen: IpAddr, len: usize) -> Route {
        let Some(owner) = self.owners.get_mut(i).and_then(Option::as_mut) else {
            return Route::Drop(Why::NoPlayer);
        };
        let to_pid = owner.pid;
        let hello = self.hellos.get(&from).filter(|(_, at)| at.elapsed() < HELLO_HOLDS).map(|(pid, _)| *pid);
        // The player sending from this address; else the one whose client said hello from it
        // (none, when that's the port's own player); else one seen at its address.
        let sender = match owner.peers.iter().find(|(_, p)| p.at == Some(from)) {
            Some((pid, _)) => Some(*pid),
            None => match hello {
                Some(pid) => owner.peers.contains_key(&pid).then_some(pid),
                None => owner
                    .peers
                    .iter()
                    .filter(|(_, p)| p.seen == seen && p.heard.elapsed() < PEER_HOLDS)
                    .max_by_key(|(_, p)| p.heard)
                    .map(|(pid, _)| *pid),
            },
        };
        let Some(sender) = sender else {
            // The player itself, trying the URL it announces: back to it, as its own router
            // would send a packet to its public address back in.
            if owner.seen == Some(seen) && hello.is_none_or(|pid| pid == to_pid) && owner.allow(len) {
                return Route::Forward {
                    from_port: i,
                    to: from,
                    first: None,
                };
            }
            return Route::Drop(Why::Stranger);
        };
        if !owner.allow(len) {
            return Route::Drop(Why::OverLimit);
        }
        let first;
        {
            let peer = owner.peers.get_mut(&sender).expect("found above");
            peer.at = Some(from);
            peer.heard = Instant::now();
            first = !peer.relayed;
        }
        owner.used = Instant::now();
        // Sent from the sender's own port, to where the owner sends to that port from.
        let Some(&j) = self.port_of.get(&sender) else {
            return Route::Drop(Why::NotYet);
        };
        let Some(back) = self.owners[j].as_ref().and_then(|o| o.peers.get(&to_pid)).and_then(|p| p.at) else {
            return Route::Drop(Why::NotYet);
        };
        if first {
            if let Some(peer) = self.owners[i].as_mut().and_then(|o| o.peers.get_mut(&sender)) {
                peer.relayed = true;
            }
        }
        Route::Forward {
            from_port: j,
            to: back,
            first: first.then_some((sender, to_pid)),
        }
    }

    /// `pid` signed out: its port goes back, and it's let in nowhere.
    fn gone(&mut self, pid: u32) {
        if let Some(i) = self.port_of.remove(&pid) {
            self.owners[i] = None;
        }
        for owner in self.owners.iter_mut().flatten() {
            owner.peers.remove(&pid);
        }
    }
}

/// Why a packet wasn't forwarded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Why {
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
enum Route {
    Drop(Why),
    /// Send from port index `from_port` to `to`; `first` names the two players the first time a
    /// packet goes from one to the other.
    Forward {
        from_port: usize,
        to: SocketAddr,
        first: Option<(u32, u32)>,
    },
}

pub struct Relay {
    sessions: Arc<crate::sessions::Sessions>,
    /// Whether every player is told its relay URL by the address echo, not only those whose
    /// routers need it.
    all: bool,
    ports: Vec<u16>,
    sockets: Vec<UdpSocket>,
    state: Mutex<State>,
    /// The server's address when it isn't serving with a public one yet (tests).
    fallback: IpAddr,
    logger: Logger,
}

impl Relay {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Lets `peer`, seen by the server at `seen`, send to `owner`'s port, giving `owner` one if it
    /// has none; its port, if there's one to be had.
    pub fn introduce(&self, owner: u32, peer: u32, seen: IpAddr) -> Option<u16> {
        if owner == peer {
            return None;
        }
        let seen = crate::here::same_machine_as_one(seen);
        let mut state = self.lock();
        let Some(i) = state.port_for(owner) else {
            drop(state);
            self.tell_if_full();
            return None;
        };
        let entry = state.owners[i].as_mut()?;
        entry.used = Instant::now();
        entry.peers.retain(|_, p| p.heard.elapsed() < PEER_HOLDS);
        if !entry.peers.contains_key(&peer) && entry.peers.len() >= MAX_PEERS {
            return None;
        }
        let p = entry.peers.entry(peer).or_insert(Peer {
            seen,
            at: None,
            heard: Instant::now(),
            relayed: false,
        });
        if p.seen != seen {
            p.seen = seen;
            p.at = None;
        }
        p.heard = Instant::now();
        Some(self.ports[i])
    }

    /// `owner`'s relay URL for `peer` (seen by the server at `seen`, its game reaching the server
    /// from `client`): `template` (one of `owner`'s own URLs, for its scheme and parameters) at the
    /// server's address and `owner`'s port.
    pub fn url(&self, owner: u32, peer: u32, seen: IpAddr, client: IpAddr, template: &StationURL) -> Option<StationURL> {
        let port = self.introduce(owner, peer, seen)?;
        let mut url = template.clone();
        // A game on this machine reaches the server at every one of its addresses: it's given
        // the one `owner`'s game announces, the address its game looks for `owner` at when a
        // match starts. Two addresses for one port would be two peers to it, and the relay
        // answers a game where it last sent from.
        let announced = if crate::here::on_this_machine(client) {
            let state = self.lock();
            state.port_of.get(&owner).and_then(|&i| state.owners[i].as_ref()).and_then(|o| o.announced)
        } else {
            None
        };
        url.address = announced.unwrap_or_else(|| crate::here::server_as_reached(client, self.fallback)).to_string();
        url.port = port;
        Some(url)
    }

    /// The server's address as a game reaching it from `client` does.
    pub fn server_for(&self, client: IpAddr) -> IpAddr {
        crate::here::server_as_reached(client, self.fallback)
    }

    fn gone(&self, pid: u32) {
        self.lock().gone(pid);
    }

    /// Says, at most every [`FULL_EVERY`], how many players needed a port while every one was
    /// taken and in use: they weren't relayed, and their joins may fail. More ports
    /// (`relay_ports`) are the answer.
    fn tell_if_full(&self) {
        let turned_away = {
            let mut state = self.lock();
            let due = state.told_full.is_none_or(|at| at.elapsed() >= FULL_EVERY);
            if state.turned_away == 0 || !due {
                return;
            }
            state.told_full = Some(Instant::now());
            std::mem::take(&mut state.turned_away)
        };
        warn!(
            self.logger,
            "Relay full: {turned_away} player(s) needed a relay port while all {} were in use, and weren't relayed (more ports: relay_ports)",
            self.ports.len()
        );
    }

    /// `a` and `b` need the relay (see [`Relay::echo`]): told once, with `why`.
    fn needs(&self, logger: &Logger, a: u32, b: u32, why: &str) {
        let mut state = self.lock();
        state.failed.retain(|_, at| at.elapsed() < AFTER_FAILED_JOIN);
        let now = Instant::now();
        let new = [a, b].into_iter().filter(|p| state.failed.insert(*p, now).is_none()).count();
        if new > 0 && !self.all {
            info!(logger, "{a:#x} and {b:#x} {why}: the relay carries their games from their next lobby");
        }
    }

    /// A client said hello with `tag` from `from`: noted as its player's, when the tag was said
    /// from where `from` is seen.
    fn hello(&self, from: SocketAddr, tag: u64) {
        if let Some(pid) = self.sessions.relay_tag(tag, crate::here::seen(from).ip()) {
            self.lock().said_hello(from, pid);
        }
    }

    /// `pid`'s relay port, if it has one.
    fn port_of(&self, pid: u32) -> Option<u16> {
        self.lock().port_of.get(&pid).map(|&i| self.ports[i])
    }

    /// What the address echo tells a game asking from `client`: its relay URL's address, for the
    /// one player seen there whose router needs it (or any, with `relay_all`).
    fn echo(&self, client: SocketAddr) -> Option<SocketAddr> {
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
        let hello = self.lock().hello_from(client);
        let pid = echo_player(&players, &in_network, hello)?;
        let failed = self.lock().failed.get(&pid).is_some_and(|at| at.elapsed() < AFTER_FAILED_JOIN);
        if !(self.all || failed || self.sessions.needs_relay(pid) || relayed_network(seen).is_some()) {
            return None;
        }
        // For other players to reach, not this game: a game on the server's own machine names
        // the address they reach the machine at.
        let address = crate::here::server_to_announce(client.ip(), self.fallback);
        let port = {
            let mut state = self.lock();
            let Some(i) = state.port_for(pid) else {
                drop(state);
                self.tell_if_full();
                return None;
            };
            if let Some(owner) = state.owners[i].as_mut() {
                owner.used = Instant::now();
                owner.seen = Some(crate::here::same_machine_as_one(seen));
                owner.announced = Some(address);
            }
            self.ports[i]
        };
        Some(SocketAddr::new(address, port))
    }

    fn serve(&self, logger: &Logger, i: usize) {
        let mut buf = vec![0u8; MAX_PACKET + 1];
        // Packets not forwarded, by why, told every [`DROPS_EVERY`].
        let mut dropped: HashMap<Why, u32> = HashMap::new();
        let mut since = Instant::now();
        loop {
            let (n, from) = match self.sockets[i].recv_from(&mut buf) {
                Ok(r) => r,
                // A packet's sender saying it couldn't be reached (Windows), and the like.
                Err(_) => continue,
            };
            if n > MAX_PACKET {
                continue;
            }
            if let Some(tag) = hello_tag(&buf[..n]) {
                self.hello(from, tag);
                continue;
            }
            let seen = crate::here::same_machine_as_one(crate::here::seen(from).ip());
            let route = self.lock().route(i, from, seen, n);
            match route {
                Route::Forward { from_port, to, first } => {
                    if let Some((a, b)) = first {
                        info!(logger, "Relaying {a:#x}'s game to {b:#x}'s (ports {} and {})", self.ports[from_port], self.ports[i]);
                        // Their games took the relay: from now on they announce it too.
                        self.needs(logger, a, b, "reached each other through the relay");
                    }
                    let _ = self.sockets[from_port].send_to(&buf[..n], to);
                }
                Route::Drop(why) => *dropped.entry(why).or_default() += 1,
            }
            if !dropped.is_empty() && since.elapsed() >= DROPS_EVERY {
                let mut counts: Vec<String> = dropped.iter().map(|(why, n)| format!("{n} {why:?}")).collect();
                counts.sort();
                debug!(logger, "Relay port {} didn't forward: {}", self.ports[i], counts.join(", "));
                if let Some(n) = dropped.get(&Why::OverLimit) {
                    warn!(logger, "Relay port {} dropped {n} packets over its limits", self.ports[i]);
                }
                dropped.clear();
                since = Instant::now();
            }
        }
    }
}

static RELAY: OnceLock<Arc<Relay>> = OnceLock::new();

/// Opens the relay's ports on `listen` and serves them, each on a thread of its own. A port
/// that can't be opened is left out. With `all`, every player's matches go through it.
pub fn start(logger: &Logger, listen: IpAddr, ports: &[u16], public: IpAddr, sessions: Arc<crate::sessions::Sessions>, all: bool) {
    let mut opened = Vec::new();
    let mut sockets = Vec::new();
    for &port in ports {
        match UdpSocket::bind(SocketAddr::new(listen, port)) {
            Ok(socket) => {
                opened.push(port);
                sockets.push(socket);
            }
            Err(e) => warn!(logger, "Relay port {port} couldn't be opened: {e}"),
        }
    }
    if sockets.is_empty() {
        if !ports.is_empty() {
            warn!(logger, "No relay: none of its ports could be opened");
        }
        return;
    }
    let count = sockets.len();
    let relay = Arc::new(Relay {
        sessions,
        all,
        state: Mutex::new(State {
            owners: (0..count).map(|_| None).collect(),
            port_of: HashMap::new(),
            failed: HashMap::new(),
            hellos: HashMap::new(),
            turned_away: 0,
            told_full: None,
        }),
        ports: opened.clone(),
        sockets,
        fallback: public,
        logger: logger.new(slog::o!("service" => "relay")),
    });
    if RELAY.set(Arc::clone(&relay)).is_err() {
        return;
    }
    for (i, port) in opened.iter().enumerate() {
        let relay = Arc::clone(&relay);
        let serving = logger.new(slog::o!("service" => "relay"));
        let spawned = std::thread::Builder::new().name(format!("relay {port}")).spawn(move || relay.serve(&serving, i));
        if let Err(e) = spawned {
            warn!(logger, "Relay port {port} couldn't be served: {e}");
        }
    }
    info!(
        logger,
        "Relaying for {}, on UDP {}-{} ({} at once)",
        if all { "every player (relay_all)" } else { "players who can't reach each other" },
        opened[0],
        opened[opened.len() - 1],
        count
    );
}

/// The relay, while serving.
#[must_use]
pub fn get() -> Option<&'static Arc<Relay>> {
    RELAY.get()
}

/// Whether `url` is `pid`'s relay URL: at its relay port, and not at an address of the player's
/// own. (A game on the server's own machine is seen at the server's address, and can't have the
/// relay's port itself: there, the port alone tells.)
#[must_use]
pub fn owns(pid: u32, url: &StationURL) -> bool {
    RELAY.get().is_some_and(|relay| {
        relay.port_of(pid) == Some(url.port)
            && (crate::here::player_on_machine(pid) || url.address.parse::<IpAddr>().is_ok_and(|ip| !relay.sessions.players_seen_at(ip).contains(&pid)))
    })
}

/// The player an address echo is for: the one seen at the address it came from; of several, the one
/// whose client said hello from it; of none, the one that did, if it's seen elsewhere in the same
/// relayed network (`in_network`).
fn echo_player(seen_there: &[u32], in_network: &[u32], hello: Option<u32>) -> Option<u32> {
    match seen_there {
        [pid] => Some(*pid),
        [] => hello.filter(|pid| in_network.contains(pid)),
        _ => hello.filter(|pid| seen_there.contains(pid)),
    }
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

/// Where the address echo tells a game asking from `client` it's seen: its relay URL's address
/// when the relay carries it (see [`Relay::echo`]).
#[must_use]
pub fn echo(client: SocketAddr) -> Option<SocketAddr> {
    RELAY.get()?.echo(client)
}

/// A datagram to the secure service, before it's read as PRUDP: a client's hello is taken (and
/// noted, when there's a relay), anything else is left.
pub fn hello_packet(data: &[u8], client: SocketAddr) -> bool {
    let Some(tag) = hello_tag(data) else { return false };
    if let Some(relay) = RELAY.get() {
        relay.hello(client, tag);
    }
    true
}

/// A join between `a` and `b`, on different networks, failed within seconds: their games can't
/// reach each other directly, so the relay carries them from now on (see [`Relay::echo`]).
pub fn failed_join(logger: &Logger, a: u32, b: u32) {
    if let Some(relay) = RELAY.get() {
        relay.needs(logger, a, b, "couldn't keep a join");
    }
}

/// `pid` signed out.
pub fn gone(pid: u32) {
    if let Some(relay) = RELAY.get() {
        relay.gone(pid);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addr(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    fn state(ports: usize) -> State {
        State {
            owners: (0..ports).map(|_| None).collect(),
            port_of: HashMap::new(),
            failed: HashMap::new(),
            hellos: HashMap::new(),
            turned_away: 0,
            told_full: None,
        }
    }

    #[test]
    fn an_echo_from_another_address_of_the_same_network_is_told_apart_by_hello() {
        // Seen at the address: that player. Several: the one that said hello.
        assert_eq!(echo_player(&[7], &[], None), Some(7));
        assert_eq!(echo_player(&[7, 8], &[], Some(8)), Some(8));
        assert_eq!(echo_player(&[7, 8], &[], Some(9)), None);
        // Nobody seen there (a WARP player's game left by another exit than its sign-in): only a
        // hello from a player seen in that network names it, never the mere presence of one.
        assert_eq!(echo_player(&[], &[7], Some(7)), Some(7));
        assert_eq!(echo_player(&[], &[7], None), None);
        assert_eq!(echo_player(&[], &[7], Some(9)), None);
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
            },
        );
        i
    }

    #[test]
    fn the_setting_is_a_range_off_or_the_ports_after_the_secure_one() {
        assert_eq!(ports_from(None, 21031).unwrap(), (21032..=21047).collect::<Vec<_>>());
        assert_eq!(ports_from(Some(" "), 21127).unwrap().first(), Some(&21128));
        assert_eq!(ports_from(Some("21130-21133"), 21031).unwrap(), vec![21130, 21131, 21132, 21133]);
        assert_eq!(ports_from(Some("21130"), 21031).unwrap(), vec![21130]);
        assert!(ports_from(Some("OFF"), 21031).unwrap().is_empty());
        assert!(ports_from(Some("21133-21130"), 21031).is_err());
        assert!(ports_from(Some("lots"), 21031).is_err());
        assert!(ports_from(Some("1000-2000"), 21031).is_err(), "too many");
    }

    /// Two players behind symmetric NATs: each port takes the other's packets once it's sent
    /// there, and a packet goes from the sender's port to where the receiver sends to it from.
    #[test]
    fn packets_go_between_introduced_players_once_both_have_sent() {
        let mut s = state(4);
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
        let mut s = state(4);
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
        let mut s = state(2);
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
        let mut s = state(4);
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
        let mut s = state(2);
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
}
