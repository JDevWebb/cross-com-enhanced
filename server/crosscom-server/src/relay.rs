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

pub mod choice;
pub mod plan;
mod state;

use std::collections::HashMap;
use std::net::IpAddr;
use std::net::SocketAddr;
use std::net::UdpSocket;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use quazal::rmc::types::StationURL;
use slog::debug;
use slog::info;
use slog::warn;
use slog::Logger;

use self::state::configure as configure_state;
use self::state::hello_tag;
pub use self::state::relayed_network;
use self::state::Route;
use self::state::State;
use self::state::Why;

/// The most relay ports a setting may ask for.
pub const MAX_PORTS: usize = 256;
/// The relay ports when `relay_ports` isn't set: this many after the secure server's port.
pub const DEFAULT_PORTS: u16 = 16;
/// How long players whose join failed, or who reached another player through the relay, are
/// relayed.
const AFTER_FAILED_JOIN: Duration = Duration::from_secs(2 * 3600);
/// The largest packet forwarded: any UDP datagram. The game sends some of several KiB, in
/// fragments, as a match loads.
const MAX_PACKET: usize = 65_507;
/// How often a port tells what it didn't forward.
const DROPS_EVERY: Duration = Duration::from_secs(10);
/// How often the relay says players went without a port because every one was taken.
const FULL_EVERY: Duration = Duration::from_secs(60);

/// Sets the relay behaviours the settings ask for (`[relay]`), for the server's own relay and the
/// mirror of each node's ports; call before [`start`].
pub fn configure(tuning: crate::config::RelayTuning) {
    configure_state(tuning.forward_early, tuning.sticky_ports);
}

/// Lets a datagram of any size through this socket in pieces: no "don't fragment" flag on what it
/// sends, wherever the kernel's own setting would put one. The game's packets are up to 2048
/// bytes, so a full one is sent in two pieces on an ordinary path, and a relay that sent
/// them whole or not at all would lose the matches of players whose route has a smaller limit.
/// Only Linux sets the flag by default; elsewhere this does nothing.
#[cfg(target_os = "linux")]
pub(crate) fn allow_fragments(socket: &UdpSocket) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    let (level, name) = if socket.local_addr()?.is_ipv4() {
        (libc::IPPROTO_IP, libc::IP_MTU_DISCOVER)
    } else {
        (libc::IPPROTO_IPV6, libc::IPV6_MTU_DISCOVER)
    };
    let value: libc::c_int = libc::IP_PMTUDISC_DONT;
    // SAFETY: the socket is open for the whole call, and `value` is an int as the option takes.
    let result = unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            level,
            name,
            std::ptr::from_ref(&value).cast::<libc::c_void>(),
            libc::socklen_t::try_from(std::mem::size_of::<libc::c_int>()).unwrap_or(4),
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn allow_fragments(_socket: &UdpSocket) -> std::io::Result<()> {
    Ok(())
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

/// The server's own relay: the node `local` of the plan (see `plan`).
pub struct Relay {
    sessions: Arc<crate::sessions::Sessions>,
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
        state.let_in(i, peer, seen).then(|| self.ports[i])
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

    /// The player whose client said hello from `from` lately.
    fn hello_from(&self, from: SocketAddr) -> Option<u32> {
        self.lock().hello_from(from)
    }

    /// Whether `url` is `pid`'s relay URL here: at its relay port, and not at an address of the
    /// player's own. (A game on the server's own machine is seen at the server's address, and
    /// can't have the relay's port itself: there, the port alone tells.)
    fn owns(&self, pid: u32, url: &StationURL) -> bool {
        self.port_of(pid) == Some(url.port)
            && (crate::here::player_on_machine(pid) || url.address.parse::<IpAddr>().is_ok_and(|ip| !self.sessions.players_seen_at(ip).contains(&pid)))
    }

    /// The address echo's answer for `pid`, seen at `seen` and asking from `client`, once the
    /// plan put it here (see [`plan::Plan::echo`]): its relay URL's address, giving it a port.
    fn own(&self, pid: u32, seen: IpAddr, client: SocketAddr) -> Option<SocketAddr> {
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
            let (route, ended, recycled) = {
                let mut state = self.lock();
                let route = state.route(i, from, seen, n);
                (route, state.take_ended(), state.take_recycled())
            };
            for pair in ended {
                info!(logger, "{pair}");
            }
            if recycled > 0 {
                warn!(
                    logger,
                    "Relay: {recycled} player(s) were given a port that was freed less than 35 s ago, with no other free (sticky_ports)"
                );
            }
            match route {
                Route::Forward { from_port, to, first } => {
                    if let Some((a, b)) = first {
                        info!(logger, "Relaying {a:#x}'s game to {b:#x}'s (ports {} and {})", self.ports[from_port], self.ports[i]);
                        // Their games took the relay: from now on they announce it too.
                        if let Some(plan) = plan::get() {
                            plan.needs(logger, a, b, "reached each other through the relay");
                            plan.relayed_by(a, b, plan::NodeId::Local);
                        }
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

/// Opens the relay's ports on `listen` and serves them, each on a thread of its own. A port
/// that can't be opened is left out. With `all`, every player's matches go through it.
pub fn start(logger: &Logger, listen: IpAddr, ports: &[u16], public: IpAddr, sessions: Arc<crate::sessions::Sessions>, all: bool) {
    let mut opened = Vec::new();
    let mut sockets = Vec::new();
    for &port in ports {
        match UdpSocket::bind(SocketAddr::new(listen, port)) {
            Ok(socket) => {
                if let Err(e) = allow_fragments(&socket) {
                    warn!(logger, "Relay port {port}: couldn't allow fragments: {e}");
                }
                opened.push(port);
                sockets.push(socket);
            }
            Err(e) => warn!(logger, "Relay port {port} couldn't be opened: {e}"),
        }
    }
    let plan_logger = logger.new(slog::o!("service" => "relay"));
    if sockets.is_empty() {
        if !ports.is_empty() {
            warn!(logger, "No relay: none of its ports could be opened");
        }
        plan::start(plan::Plan::new(None, sessions, all, plan_logger));
        return;
    }
    let count = sockets.len();
    let relay = Arc::new(Relay {
        sessions: Arc::clone(&sessions),
        state: Mutex::new(State::new(count)),
        ports: opened.clone(),
        sockets,
        fallback: public,
        logger: logger.new(slog::o!("service" => "relay")),
    });
    if plan::get().is_some() {
        return;
    }
    plan::start(plan::Plan::new(Some(Arc::clone(&relay)), sessions, all, plan_logger));
    for (i, port) in opened.iter().enumerate() {
        let relay = Arc::clone(&relay);
        let serving = logger.new(slog::o!("service" => "relay"));
        let spawned = std::thread::Builder::new().name(format!("relay {port}")).spawn(move || relay.serve(&serving, i));
        if let Err(e) = spawned {
            warn!(logger, "Relay port {port} couldn't be served: {e}");
        }
    }
    let tuning = relay.lock();
    if tuning.forward_early || tuning.sticky {
        info!(logger, "Relay switches: forward_early {}, sticky_ports {}", tuning.forward_early, tuning.sticky);
    }
    drop(tuning);
    info!(
        logger,
        "Relaying for {}, on UDP {}-{} ({} at once)",
        if all { "every player (relay_all)" } else { "players who can't reach each other" },
        opened[0],
        opened[opened.len() - 1],
        count
    );
}

/// Whether a relay can carry players: the server's own, or a node that's up (see `plan`).
#[must_use]
pub fn available() -> bool {
    plan::get().is_some_and(|plan| plan.available(Instant::now()))
}

/// Whether `url` is `pid`'s relay URL, on the server's own relay (see [`Relay::owns`]) or at a
/// node's address and the player's port there.
#[must_use]
pub fn owns(pid: u32, url: &StationURL) -> bool {
    plan::get().is_some_and(|plan| plan.owns(pid, url))
}

/// Every relay address and port `pid` has now, on any node (see [`plan::Plan::relay_addresses`]).
#[must_use]
pub fn relay_addresses(pid: u32, client: IpAddr) -> Vec<(IpAddr, u16)> {
    plan::get().map(|plan| plan.relay_addresses(pid, client)).unwrap_or_default()
}

pub use plan::local_server_for;
pub use plan::owns_locally;
pub use plan::RelayUrl;

/// `owner`'s relay URL for `peer` (seen by the server at `seen`, its game reaching the server
/// from `client`), on the node the two meet on: `template` (one of `owner`'s own URLs, for its
/// scheme and parameters) at that node's address and `owner`'s port there.
#[must_use]
pub fn url(owner: u32, peer: u32, seen: IpAddr, client: IpAddr, template: &StationURL) -> Option<RelayUrl> {
    let plan = plan::get()?;
    // Only a pair the relay carries is given its route: any other plays directly, and is not
    // offered a route its game might take instead.
    if !plan.pair_relayed(owner, peer) {
        return None;
    }
    plan.url(owner, peer, seen, client, template)
}

/// For a NAT probe of `other` for `caller`: lets `caller` send to `other`'s port, and gives
/// `caller`'s relay URL for `other` (with `template`), both on the node the two meet on.
pub fn probe(caller: u32, caller_seen: IpAddr, other: u32, other_seen: IpAddr, other_client: IpAddr, template: Option<&StationURL>) -> Option<StationURL> {
    let plan = plan::get()?;
    if !plan.pair_relayed(caller, other) {
        return None;
    }
    plan.probe(caller, caller_seen, other, other_seen, other_client, template)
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

/// Where the address echo tells a game asking from `client` it's seen: its relay URL's address
/// when the relay carries it (see [`plan::Plan::echo`]).
#[must_use]
pub fn echo(client: SocketAddr) -> Option<SocketAddr> {
    plan::get()?.echo(client)
}

/// A datagram to the secure service, before it's read as PRUDP: a client's hello is taken (and
/// noted, when there's a relay), anything else is left.
pub fn hello_packet(data: &[u8], client: SocketAddr) -> bool {
    let Some(tag) = hello_tag(data) else { return false };
    if let Some(relay) = plan::local() {
        relay.hello(client, tag);
    }
    true
}

/// A join between `a` and `b`, on different networks, failed within seconds: their games can't
/// reach each other directly, so the relay carries them from now on (see [`plan::Plan::echo`]).
pub fn failed_join(logger: &Logger, a: u32, b: u32) {
    if let Some(plan) = plan::get().filter(|plan| plan.available(Instant::now())) {
        plan.needs(logger, a, b, "couldn't keep a join");
    }
}

/// `pid` signed out.
pub fn gone(pid: u32) {
    if let Some(plan) = plan::get() {
        plan.gone(pid);
    }
}

/// The relay `a`'s and `b`'s games last reached each other through since both signed in, if
/// they did: `local` (the server's own) or a relay node's id.
#[must_use]
pub fn carrier(a: u32, b: u32) -> Option<String> {
    plan::get()?.carrier(a, b).map(|node| node.to_string())
}

/// Whether `a` and `b` were pinned to different relay nodes when they met, since both signed in
/// (the `relay_conflict` log line; see [`plan::pair_node`]).
#[must_use]
pub fn conflicted(a: u32, b: u32) -> bool {
    plan::get().is_some_and(|plan| plan.conflicted(a, b))
}

/// A relay of the server's own on `ports` loopback ports nobody sends to, for tests.
#[cfg(test)]
pub(crate) fn loopback_for_tests(sessions: &Arc<crate::sessions::Sessions>, ports: usize) -> Arc<Relay> {
    let sockets: Vec<UdpSocket> = (0..ports).map(|_| UdpSocket::bind("127.0.0.1:0").unwrap()).collect();
    let ports = sockets.iter().map(|s| s.local_addr().unwrap().port()).collect::<Vec<_>>();
    Arc::new(Relay {
        sessions: Arc::clone(sessions),
        state: Mutex::new(State::new(ports.len())),
        ports,
        sockets,
        fallback: "192.0.2.1".parse().unwrap(),
        logger: Logger::root(slog::Discard, slog::o!()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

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

    /// The kernel's default sets "don't fragment" on what fits the path; the relay's sockets don't.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_relay_socket_sets_no_dont_fragment_flag() {
        use std::os::fd::AsRawFd;
        let discover = |socket: &UdpSocket| {
            let mut value: libc::c_int = -1;
            let mut len = libc::socklen_t::try_from(std::mem::size_of::<libc::c_int>()).unwrap();
            // SAFETY: the socket is open, and `value` and `len` are an int and its size, as the option reads.
            let result = unsafe {
                libc::getsockopt(
                    socket.as_raw_fd(),
                    libc::IPPROTO_IP,
                    libc::IP_MTU_DISCOVER,
                    std::ptr::from_mut(&mut value).cast::<libc::c_void>(),
                    &mut len,
                )
            };
            assert_eq!(result, 0);
            value
        };
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        allow_fragments(&socket).unwrap();
        assert_eq!(discover(&socket), libc::IP_PMTUDISC_DONT);
    }
}
