//! In the game: keeps the game's peer-to-peer port forwarded on the router while it runs, and
//! tells the server.
//!
//! The server introduces players to each other and has their games punch through their
//! routers, which works for most. A forward makes this PC reachable whatever the other player's
//! router does. On a thread of its own:
//!
//! 1. how the router maps ports (`check::mapping`), for the server's connection records;
//! 2. waits until the game has registered its peer-to-peer socket, which the server then knows
//!    the public port of (`api::forward` answers it);
//! 3. asks the router to forward that public port to the socket (the port the router already
//!    gives it, so a forward never takes another PC's), and checks once that a forward lets the
//!    server's packet in (`check::forwarding`): a router behind another one agrees to forwards
//!    that are no use;
//! 4. tells the server the forward, which it gives other players, and renews both while the
//!    game runs. The forward's lease ends half an hour after the game closes.
//!
//! Nothing is done for a server on a private network, nor when `port_forwarding = false`.
//!
//! A server that can't be reached at first is asked again (after 15 s, 30 s, a minute, then every
//! two), and it all starts again when this PC's address towards the server changes (a VPN turned
//! on or off): the server then learns how this connection maps ports, which decides whether the
//! player's matches go through its relay.
//!
//! What it finds ([`Connection`]: how the router maps ports, the forward, and whether the server
//! reached the game from outside) is kept for the overlay ([`connection`]) and written to
//! [`STATUS_FILE`] in the game's folder for the launcher.

use std::net::IpAddr;
use std::net::Ipv4Addr;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::AtomicU16;
use std::sync::atomic::Ordering;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use log::debug;
use log::info;
use log::warn;
use serde::Deserialize;
use serde::Serialize;

use crate::api;
use crate::check;
use crate::portmap;

/// The port the game binds for its peer-to-peer traffic.
pub const GAME_PEER_PORT: u16 = 2346;

/// The port this game really has: [`GAME_PEER_PORT`], unless another game on this PC held it and
/// the client gave this one another (`set_peer_port`), which the game then tells other players.
static PEER_PORT: AtomicU16 = AtomicU16::new(GAME_PEER_PORT);

/// The port this game's peer-to-peer socket is on.
#[must_use]
pub fn peer_port() -> u16 {
    PEER_PORT.load(Ordering::Relaxed)
}

/// This game's peer-to-peer socket is on `port`, not the game's own.
pub fn set_peer_port(port: u16) {
    PEER_PORT.store(port, Ordering::Relaxed);
}
/// How long the router is asked to keep the forward, and how often it's renewed.
const LEASE: u32 = 30 * 60;
const RENEW: Duration = Duration::from_secs(10 * 60);
/// How often the server is asked whether the game has registered yet: the forward follows as
/// soon as it has, and until then the server finds the game unreachable (it checks the game as
/// it registers). Behind one address, the server takes 30 reports a minute (12 before 0.1.3).
const WAIT_FOR_GAME: Duration = Duration::from_secs(10);
/// After the server couldn't be asked: when to ask again.
const WAIT_AFTER_ERROR: Duration = Duration::from_secs(60);
/// After the server couldn't be reached at the start: the waits before asking again, the last
/// repeated.
const FIRST_RETRIES: [Duration; 4] = [Duration::from_secs(15), Duration::from_secs(30), Duration::from_secs(60), Duration::from_secs(120)];
/// How often, while waiting, this PC's address towards the server is looked at again.
const LOOK_AGAIN: Duration = Duration::from_secs(15);
/// After the router refused, or a forward let nothing in: when to try again.
const RETRY: Duration = Duration::from_secs(30 * 60);
const DESCRIPTION: &str = "Cross-Com (Future Soldier)";
/// How long after a report the server is asked again for what its check found: it probes the
/// game when the report comes, and waits up to 1.5 s for the answer.
const VERDICT_AFTER: Duration = Duration::from_secs(3);
/// What starts a hello packet (see [`hello`]); the server's relay knows it (`relay.rs`).
pub const HELLO_MAGIC: [u8; 4] = [0xC7, 0x0C, 0x4E, 0x11];

/// The file in the game's folder the launcher reads the last game's connection from.
pub const STATUS_FILE: &str = "crosscom-connection.json";

/// What the client found about reaching this PC's game.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Connection {
    /// How the router maps ports: `consistent`, `symmetric` or `unknown`.
    pub nat: String,
    /// The router's forward of the game's port: how, and the public address (`UPnP
    /// 203.0.113.7:2346`).
    pub forward: Option<String>,
    /// Whether the server reached the game from outside, at the address other players get first
    /// (none until it has checked). For a server on this network, which can't check: `false` once
    /// the router refused to forward the game's port.
    pub open: Option<bool>,
    /// When it was found (Unix time).
    pub at: u64,
    /// The server is on this PC's network (hosted here): it can't check the game from outside.
    pub beside: bool,
}

/// How reachable this PC's game is, for the player.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reachable {
    /// Any player can join its matches.
    Open,
    /// Most can: those who can punch through.
    Moderate,
    /// Few can, and it can join only hosts anyone can reach.
    Strict,
    /// The router forwards the game's port, for a server on this network, which can't check it
    /// from outside (hosting from the launcher).
    Forwarded,
    /// Not known yet.
    Checking,
}

impl Connection {
    #[must_use]
    pub fn reachable(&self) -> Reachable {
        if self.beside {
            return match (&self.forward, self.open) {
                (Some(_), _) => Reachable::Forwarded,
                (None, Some(false)) => Reachable::Moderate,
                (None, _) => Reachable::Checking,
            };
        }
        match self.open {
            Some(true) => Reachable::Open,
            Some(false) if self.nat == "symmetric" && self.forward.is_none() => Reachable::Strict,
            Some(false) => Reachable::Moderate,
            None => Reachable::Checking,
        }
    }
}

impl Reachable {
    #[must_use]
    pub fn title(self) -> &'static str {
        match self {
            Reachable::Open => "Open",
            Reachable::Moderate => "Moderate",
            Reachable::Strict => "Strict",
            Reachable::Forwarded => "Forwarded",
            Reachable::Checking => "Checking...",
        }
    }

    /// What it means, and what to do about it.
    #[must_use]
    pub fn advice(self) -> &'static str {
        match self {
            Reachable::Open => "Any player can join the matches you host.",
            Reachable::Moderate => "Most players can join the matches you host, but players behind strict routers can't (they aren't sent to your lobbies). Turning on UPnP in your router opens it to everyone.",
            Reachable::Strict => "Your router gives each connection a different port and doesn't forward the game's, so few players can join the matches you host, and Quick Match only sends you to hosts anyone can reach. Turn on UPnP in your router (often under Advanced or NAT).",
            Reachable::Forwarded => "Your router forwards your game's port, so players on the internet can join the matches you host. Your own server can't check it from inside your network: a friend joining is the test.",
            Reachable::Checking => "The server checks once the game is in Multiplayer.",
        }
    }
}

static CONNECTION: Mutex<Option<Connection>> = Mutex::new(None);
/// The addresses the server says the game is not to send to (see [`api::avoid`]), and when it
/// last said.
static AVOID: Mutex<AvoidList> = Mutex::new((None, Vec::new()));
/// When the list was last answered, and the list: an address and the route its packets go to instead, if any.
type AvoidList = (Option<Instant>, Vec<(std::net::SocketAddrV4, Option<std::net::SocketAddrV4>)>);
/// The relay route to each player the pair reaches through a relay, by its game's connection ID.
static ROUTES: Mutex<RouteList> = Mutex::new((None, Vec::new()));
/// When the routes were last answered, and the routes: a connection ID and its relay address.
type RouteList = (Option<Instant>, Vec<(u32, std::net::SocketAddrV4)>);
/// How often the server is asked, how soon again when it couldn't be (the last list is kept), and
/// how long a list is trusted without hearing again.
const AVOID_EVERY: Duration = Duration::from_secs(3);
const AVOID_AFTER_ERROR: Duration = Duration::from_secs(5);
const AVOID_TRUSTED: Duration = Duration::from_secs(90);

/// Wakes the loop that asks the server for the list (see [`route_when_fresh`]).
static ASK_NOW: (Mutex<bool>, std::sync::Condvar) = (Mutex::new(false), std::sync::Condvar::new());
/// Whether that loop runs in this process (no waiting for it when it doesn't).
static ASKING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// A table this young is as good as one just asked for.
const FRESH: Duration = Duration::from_secs(4);

/// [`route_for_rvcid`], for a game that is about to dial that player: the table the server last
/// gave must be a few seconds old at most, else the server is asked now and up to `wait` is given
/// for the answer (a game that joined a match late learns its routes after it is told the other
/// games' addresses, and a pair can move to another node while a match loads). Whatever is known
/// then, if the server doesn't answer in time.
#[must_use]
pub fn route_when_fresh(rvcid: u32, wait: Duration) -> Option<std::net::SocketAddrV4> {
    let age = || ROUTES.lock().unwrap_or_else(std::sync::PoisonError::into_inner).0.map(|at| at.elapsed());
    if ASKING.load(std::sync::atomic::Ordering::Relaxed) && age().is_none_or(|a| a >= FRESH) {
        let asked = Instant::now();
        {
            *ASK_NOW.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = true;
            ASK_NOW.1.notify_all();
        }
        let until = asked + wait;
        while Instant::now() < until && ROUTES.lock().unwrap_or_else(std::sync::PoisonError::into_inner).0.is_none_or(|at| at < asked) {
            thread::sleep(Duration::from_millis(50));
        }
        info!(
            "The relay routes were {} when the game's peers' addresses came in",
            if age().is_some_and(|a| a < FRESH) {
                "asked for again and answered"
            } else {
                "asked for again, and not answered in time"
            }
        );
    }
    route_for_rvcid(rvcid)
}

/// Whether the server says the game is not to send to `address`.
#[must_use]
pub fn avoided(address: std::net::SocketAddrV4) -> bool {
    let list = AVOID.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    list.0.is_some_and(|at| at.elapsed() < AVOID_TRUSTED) && list.1.iter().any(|(a, _)| *a == address)
}

/// The relay route to the player whose game's connection ID is `rvcid`, when the server names one
/// (the game dials a peer by that ID, at the addresses the peer announced).
#[must_use]
pub fn route_for_rvcid(rvcid: u32) -> Option<std::net::SocketAddrV4> {
    let list = ROUTES.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if list.0.is_some_and(|at| at.elapsed() < AVOID_TRUSTED) {
        list.1.iter().find(|(id, _)| *id == rvcid).map(|(_, r)| *r)
    } else {
        None
    }
}

/// The relay address a packet for `address` goes to instead, when the server says not to send to
/// `address` and names one (a game that announced its direct addresses before its pair had a
/// relay dials them again when a match loads; the relay carries the match).
#[must_use]
pub fn route_of(address: std::net::SocketAddrV4) -> Option<std::net::SocketAddrV4> {
    let list = AVOID.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if list.0.is_some_and(|at| at.elapsed() < AVOID_TRUSTED) {
        list.1.iter().find(|(a, _)| *a == address).and_then(|(_, r)| *r)
    } else {
        None
    }
}

/// Asks the server for the addresses the game is not to send to, every few seconds, for as long
/// as the process runs; says in the log when the list changes.
fn keep_avoiding(server: &str, account: &str, token: Option<&str>) {
    let mut failed = false;
    ASKING.store(true, std::sync::atomic::Ordering::Relaxed);
    loop {
        match api::avoid(server, account, token) {
            Ok(answer) => {
                let list = answer.addresses;
                {
                    let mut routes = ROUTES.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    if routes.1 != answer.rvcids {
                        if !answer.rvcids.is_empty() {
                            info!(
                                "The server names relay routes by connection ID: {}",
                                answer.rvcids.iter().map(|(id, r)| format!("{id} -> {r}")).collect::<Vec<_>>().join(", ")
                            );
                        }
                        routes.1 = answer.rvcids;
                    }
                    routes.0 = Some(Instant::now());
                }
                if failed {
                    debug!("avoid list: the server answers again");
                }
                failed = false;
                let mut now = AVOID.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                if now.1 != list {
                    if list.is_empty() {
                        info!("The server no longer names addresses the game is not to send to");
                    } else {
                        info!(
                            "The server names addresses the game is not to send to (players it reaches through the relay announce others that carry nothing): {}",
                            list.iter()
                                .map(|(a, r)| r.map_or_else(|| a.to_string(), |r| format!("{a} (sent to {r} instead)")))
                                .collect::<Vec<_>>()
                                .join(", ")
                        );
                    }
                    now.1 = list;
                }
                now.0 = Some(Instant::now());
            }
            Err(e) => {
                // The last list is kept (and trusted for a while): an error is not "avoid nothing".
                if !failed {
                    debug!("avoid list: {e}");
                }
                failed = true;
            }
        }
        // Until the next time, or until somebody needs the answer now.
        let wait = if failed { AVOID_AFTER_ERROR } else { AVOID_EVERY };
        let mut asked = ASK_NOW.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if !*asked {
            asked = ASK_NOW.1.wait_timeout(asked, wait).unwrap_or_else(std::sync::PoisonError::into_inner).0;
        }
        *asked = false;
    }
}
static STATUS_PATH: OnceLock<PathBuf> = OnceLock::new();

/// What the client found so far (none before it has looked at the router).
#[must_use]
pub fn connection() -> Option<Connection> {
    CONNECTION.try_lock().ok().and_then(|c| c.clone())
}

/// This client's tag: random, the same while the game runs. Its reports give it to the server
/// (as theirs only from where the player's game is seen), and its hello packets carry it.
#[must_use]
pub fn relay_tag() -> u64 {
    static TAG: OnceLock<u64> = OnceLock::new();
    *TAG.get_or_init(|| {
        use std::hash::BuildHasher;
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        std::collections::hash_map::RandomState::new().hash_one((now, std::process::id()))
    })
}

/// A hello packet: sent from the game's peer-to-peer socket to a port of the server just before
/// the game's own packets there (its address echo, a player through the relay), and again every
/// so often. A router sends both out from the same public port, even one that gives each
/// destination a port of its own, so the server knows that port as this player's: two players
/// behind one public address (a house, a carrier's NAT) are told apart, which the server can't
/// do from the game's own packets.
#[must_use]
pub fn hello() -> [u8; 12] {
    let mut packet = [0u8; 12];
    packet[..4].copy_from_slice(&HELLO_MAGIC);
    packet[4..].copy_from_slice(&relay_tag().to_le_bytes());
    packet
}

/// Changes what's known, and writes it for the launcher.
fn update(change: impl FnOnce(&mut Connection)) {
    let now = {
        let Ok(mut c) = CONNECTION.lock() else { return };
        let c = c.get_or_insert_with(Connection::default);
        change(c);
        c.at = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
        c.clone()
    };
    if let Some(path) = STATUS_PATH.get() {
        if let Ok(json) = serde_json::to_vec_pretty(&now) {
            if let Err(e) = std::fs::write(path, json) {
                warn!("port forward: couldn't write {}: {e}", path.display());
            }
        }
    }
}

/// Starts keeping the forward for the game's connection to `server`, as `account`, writing what
/// it finds into `game_dir` (see [`STATUS_FILE`]).
pub fn spawn(server: String, account: String, token: Option<String>, game_dir: Option<PathBuf>) {
    if let Some(dir) = game_dir {
        let _ = STATUS_PATH.set(dir.join(STATUS_FILE));
    }
    // With the player's token if it has one: the server then knows the call is the player's own;
    // without, it takes it from where the player's game is seen.
    {
        let (server, account, token) = (server.clone(), account.clone(), token.clone());
        let _ = thread::Builder::new()
            .name("avoid list".into())
            .spawn(move || keep_avoiding(&server, &account, token.as_deref()));
    }
    let started = thread::Builder::new().name("port forward".into()).spawn(move || run(&server, &account, token.as_deref()));
    if let Err(e) = started {
        warn!("port forward: couldn't start: {e}");
    }
}

/// How [`keep`] ended.
enum Ended {
    /// Nothing to do for this server.
    Done,
    /// The server couldn't be reached (why): asked again later.
    Unreachable(String),
    /// This PC's address towards the server changed: start again.
    Moved,
}

/// What [`spawn`]'s thread does, until the process ends (the test bot runs it too).
/// `token`: the game token, sent with each report as proof it's this player's (never a password).
pub fn run(server: &str, account: &str, token: Option<&str>) {
    let mut failures = 0;
    loop {
        match keep(server, account, token) {
            Ended::Done => return,
            Ended::Unreachable(e) => {
                let wait = FIRST_RETRIES[failures.min(FIRST_RETRIES.len() - 1)];
                if failures == 0 {
                    info!(
                        "port forward: not used for now: {e}. Trying again in {} s, and every {} s after a while",
                        wait.as_secs(),
                        FIRST_RETRIES[FIRST_RETRIES.len() - 1].as_secs()
                    );
                } else {
                    debug!("port forward: still not used: {e}");
                }
                failures += 1;
                thread::sleep(wait);
            }
            Ended::Moved => {
                info!("port forward: this PC's address towards the server changed (a VPN turned on or off?): looking again");
                failures = 0;
            }
        }
    }
}

/// Waits `total`, and says whether this PC's address towards `towards` stopped being `local`
/// meanwhile (looked at every [`LOOK_AGAIN`]; no address at all, offline for a moment, isn't a
/// change).
fn moved_while_waiting(total: Duration, towards: Ipv4Addr, local: Ipv4Addr) -> bool {
    let end = Instant::now() + total;
    loop {
        let now = Instant::now();
        if now >= end {
            return false;
        }
        thread::sleep(LOOK_AGAIN.min(end - now));
        if portmap::local_ip_towards(towards).is_some_and(|l| l != local) {
            return true;
        }
    }
}

/// [`run`], once: until the server can't be reached, or this PC's address towards it changes.
fn keep(server: &str, account: &str, token: Option<&str>) -> Ended {
    let ports = match check::server_udp(server) {
        Ok(p) => p,
        Err(e) => return Ended::Unreachable(e.to_string()),
    };
    let Some(server_ip) = ports.first().map(SocketAddr::ip) else {
        return Ended::Done;
    };
    // A server on this network needs no forward, unless it's hosted here for players on the
    // internet too (it says its public address): then the game is reached as for any other.
    let towards = if check::private(server_ip) {
        match check::hosted_publicly(server) {
            Some(public) => {
                info!("port forward: the server on this network ({server_ip}) is reached from the internet at {public}");
                IpAddr::V4(public)
            }
            None => {
                info!("port forward: not needed for a server on this network ({server_ip})");
                return Ended::Done;
            }
        }
    } else {
        server_ip
    };
    // The server is on this network: it can't test the forward from outside (its packet would
    // come straight across the network), so the router's word is taken.
    let beside = towards != server_ip;
    let IpAddr::V4(towards) = towards else {
        return Ended::Done;
    };
    let Some(local) = portmap::local_ip_towards(towards) else {
        return Ended::Unreachable(format!("no local address towards {server_ip}"));
    };
    let (_, nat) = check::mapping(&ports);
    info!("port forward: the router maps ports {}", nat.as_str());
    update(|c| {
        c.nat = nat.as_str().into();
        c.beside = beside;
    });
    let report = |forward: Option<api::Forward>| api::ForwardReport {
        account: account.to_owned(),
        token: token.filter(|t| crosscom_client_common::config::is_game_token(t)).map(str::to_owned),
        local: format!("{local}:{}", peer_port()),
        forward,
        nat: nat.as_str().into(),
        relay_tag: Some(format!("{:016x}", relay_tag())),
    };

    // The game's socket's public port, once the game has registered it.
    let seen = loop {
        match api::forward(server, &report(None)) {
            Ok(api::ForwardAnswer { port: Some(port), .. }) => break port,
            Ok(_) => {
                if moved_while_waiting(WAIT_FOR_GAME, towards, local) {
                    return Ended::Moved;
                }
            }
            Err(e) => {
                warn!("port forward: {e}");
                if moved_while_waiting(WAIT_AFTER_ERROR, towards, local) {
                    return Ended::Moved;
                }
            }
        }
    };
    let game_port = peer_port();
    let mut ask = portmap::port_to_ask(game_port, Some(seen));
    let mut checked = false;
    // What the server last said about reaching the game from outside, logged as it changes.
    let mut open = None;
    let mut said = |answer: Result<api::ForwardAnswer, String>| match answer {
        Ok(a) => {
            if a.open.is_some() && a.open != open {
                open = a.open;
                update(|c| c.open = a.open);
                if a.open == Some(true) {
                    info!("port forward: the server reached the game from outside: anyone can join its matches");
                } else {
                    info!("port forward: the server couldn't reach the game from outside: only players who can punch through can join its matches");
                }
            }
        }
        Err(e) => warn!("port forward: couldn't tell the server: {e}"),
    };
    loop {
        match portmap::map_as(game_port, ask, Some(local), LEASE, DESCRIPTION) {
            Ok(mapping) => {
                if !checked && beside {
                    checked = true;
                    info!(
                        "port forward: {} forwards {} to {local}:{game_port} (not tested: the server is on this network)",
                        mapping.how, mapping.public
                    );
                }
                if !checked {
                    let (_, works) = check::forwarding(server, Some(local));
                    if works != Some(true) {
                        info!(
                            "port forward: the router agreed ({}), but the server's packet didn't come in through it (Windows Firewall not letting the game in, or another router in front); not used",
                            mapping.how
                        );
                        mapping.remove();
                        if moved_while_waiting(RETRY, towards, local) {
                            return Ended::Moved;
                        }
                        continue;
                    }
                    checked = true;
                    info!("port forward: {} forwards {} to {local}:{game_port}", mapping.how, mapping.public);
                }
                // Renewed as it is: the same port each time.
                ask = mapping.public.port();
                let forward = api::Forward {
                    port: mapping.public.port(),
                    how: mapping.how.into(),
                };
                update(|c| c.forward = Some(format!("{} {}", mapping.how, mapping.public)));
                said(api::forward(server, &report(Some(forward.clone()))));
                // The server checks the game when the report comes: what it found, a moment on.
                thread::sleep(VERDICT_AFTER);
                said(api::forward(server, &report(Some(forward))));
                // Kept until its lease ends: dropping it doesn't take it away.
                drop(mapping);
                if moved_while_waiting(RENEW, towards, local) {
                    return Ended::Moved;
                }
            }
            Err(e) => {
                info!("port forward: the router didn't forward the game's port: {e}");
                update(|c| {
                    c.forward = None;
                    // The server on this network can't check: no forward is all there is to say.
                    if beside {
                        c.open = Some(false);
                    }
                });
                said(api::forward(server, &report(None)));
                thread::sleep(VERDICT_AFTER);
                said(api::forward(server, &report(None)));
                if moved_while_waiting(RETRY, towards, local) {
                    return Ended::Moved;
                }
            }
        }
    }
}

/// Whether the client may keep a forward for `server`: any server set up. One on this network
/// says whether it needs one (`run`: only when it's hosted here for players on the internet).
#[must_use]
pub fn wanted(server: &str) -> bool {
    !crosscom_client_common::server_info::address(server).0.is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn connection(nat: &str, forward: bool, open: Option<bool>) -> Connection {
        Connection {
            nat: nat.into(),
            forward: forward.then(|| "UPnP 203.0.113.7:2346".into()),
            open,
            ..Connection::default()
        }
    }

    #[test]
    fn how_reachable_the_game_is() {
        assert_eq!(connection("consistent", true, Some(true)).reachable(), Reachable::Open);
        assert_eq!(connection("symmetric", true, Some(true)).reachable(), Reachable::Open, "forwarded");
        assert_eq!(connection("consistent", false, Some(false)).reachable(), Reachable::Moderate);
        assert_eq!(connection("symmetric", false, Some(false)).reachable(), Reachable::Strict);
        assert_eq!(
            connection("symmetric", true, Some(false)).reachable(),
            Reachable::Moderate,
            "a forward that let nothing in yet"
        );
        assert_eq!(connection("consistent", false, None).reachable(), Reachable::Checking);
        // Hosting from the launcher: the server, on this network, can't check from outside.
        let beside = |forward| Connection {
            beside: true,
            ..connection("consistent", forward, None)
        };
        assert_eq!(beside(true).reachable(), Reachable::Forwarded);
        assert_eq!(beside(false).reachable(), Reachable::Checking, "the router not asked yet");
        let refused = Connection {
            open: Some(false),
            ..beside(false)
        };
        assert_eq!(refused.reachable(), Reachable::Moderate, "refused: UPnP is the advice");
    }

    #[test]
    fn the_launcher_reads_what_the_client_writes() {
        let c = connection("symmetric", false, Some(false));
        let json = serde_json::to_string(&c).unwrap();
        assert_eq!(serde_json::from_str::<Connection>(&json).unwrap(), c);
        assert_eq!(serde_json::from_str::<Connection>("{}").unwrap().reachable(), Reachable::Checking);
    }
}
