//! Game sessions (`GameSessionProtocol`): what the game makes when a player opens Multiplayer,
//! and finds, joins and leaves. The sessions themselves are in `sessions`.

use std::net::IpAddr;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use grfs_protocols::game_session_service::game_session_protocol::*;
use grfs_protocols::game_session_service::types::GameSessionInvitationReceived;
use grfs_protocols::game_session_service::types::GameSessionInvitationSent;
use grfs_protocols::game_session_service::types::GameSessionKey;
use grfs_protocols::game_session_service::types::GameSessionParticipant;
use grfs_protocols::game_session_service::types::GameSessionSearchResult;
use grfs_protocols::game_session_service::types::GameSessionSearchWithParticipantsResult;
use quazal::prudp::ClientRegistry;
use quazal::rmc::types::DateTime;
use quazal::rmc::types::Property;
use quazal::rmc::types::QList;
use quazal::rmc::types::StationURL;
use quazal::rmc::Error;
use quazal::rmc::Protocol;
use quazal::ClientInfo;
use quazal::Context;
use slog::info;
use slog::Logger;

use crate::accounts::Accounts;
use crate::connections;
use crate::friends::Friends;
use crate::invitations::Invitations;
use crate::notify;
use crate::packs::Packs;
use crate::sessions;
use crate::sessions::Sessions;
use crate::ticket::player;

/// How long a host's game has been silent when another player may take over hosting, unless
/// `session.gone_after_secs` says another. A game asks about 10 s after losing its host, and
/// pings every 10 s: so with this old value a live host may now and then have been quiet this
/// long too. That's accepted, and bounded: only a player in the match may, once a minute
/// (`Sessions::take_over`). What it gains is the session's listing here (its settings and who is
/// listed in it), not the match itself, which the players' games run between them.
const GONE_AFTER_DEFAULT: u64 = 8;
static GONE_AFTER_SECS: AtomicU64 = AtomicU64::new(GONE_AFTER_DEFAULT);

/// A host quiet longer than this is not a live one: the game pings every 10 s, so even a late
/// ping keeps it below. With a takeover threshold above this, refusing a member that asks too
/// early costs nothing but a short wait, instead of the minute that keeps a quiet-but-live
/// host's listing from being taken by a spammer.
const LIVE_HOST_QUIET_MAX: Duration = Duration::from_secs(15);

/// The takeover threshold.
fn gone_after() -> Duration {
    Duration::from_secs(GONE_AFTER_SECS.load(Ordering::Relaxed))
}

/// How long a member refused a takeover waits before asking again (see `Sessions::take_over`).
fn takeover_retry() -> Duration {
    if gone_after() > LIVE_HOST_QUIET_MAX {
        Duration::from_secs(5)
    } else {
        sessions::RETRY_AFTER
    }
}

/// Whether `pid`'s game has gone: not heard from for the takeover threshold, or never. Heard
/// from is any packet of its connections to the server, pings included (`quazal::last_heard`), so
/// a host whose link is alive is never gone, however quiet its match.
fn gone(pid: u32) -> bool {
    quazal::last_heard(pid).is_none_or(|t| t.elapsed() > gone_after())
}

/// How long a host's game may have been silent and its lobby still be offered. A search mustn't
/// miss a live host between two pings (every 10 s, so two of them fit). A host whose game has
/// gone (it crashed, or its PC lost the connection) keeps its listing for host migration, until
/// its connection expires, but nobody new is sent to it. (With a takeover threshold above this,
/// a lobby stops being offered a while before its host may be replaced.)
const OFFERED_WHILE_HEARD: Duration = Duration::from_secs(20);

/// Whether `pid`'s game was heard from lately enough for its lobby to be offered (to a search,
/// and in `/api/info`'s waiting lobbies).
pub(crate) fn heard_lately(pid: u32) -> bool {
    quazal::last_heard(pid).is_some_and(|t| t.elapsed() < OFFERED_WHILE_HEARD)
}

/// Whether searches leave out sessions their host closed, or whose member just left
/// (`session.hide_closed`), and the properties that mean closed (`session.closed_properties`).
static HIDE_CLOSED: AtomicBool = AtomicBool::new(false);
/// Whether a pair on a relay is given the relay's address and no other (`session.trim_urls`).
static TRIM_URLS: AtomicBool = AtomicBool::new(true);

/// `session.trim_urls`.
pub(crate) fn trimming() -> bool {
    TRIM_URLS.load(Ordering::Relaxed)
}
static CLOSED_PROPERTIES: Mutex<Vec<(u32, u32)>> = Mutex::new(Vec::new());

fn closed_properties() -> Vec<(u32, u32)> {
    CLOSED_PROPERTIES.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
}

/// Whether a search leaves `s` out for being closed to joiners (see
/// [`sessions::Session::hidden_from_search`]); never without `session.hide_closed`.
fn hidden(s: &sessions::Session) -> bool {
    HIDE_CLOSED.load(Ordering::Relaxed) && s.hidden_from_search(&closed_properties())
}

/// Whether a lobby is listed in `/api/info` and offered to searches as far as its host goes: heard
/// lately, and not closed (see [`hidden`]).
pub(crate) fn offerable(s: &sessions::Session) -> bool {
    heard_lately(s.host) && !hidden(s)
}

/// Sets what the settings ask for (`[session]`): the takeover threshold, and what a search
/// leaves out.
pub fn configure(tuning: &crate::config::SessionTuning) {
    GONE_AFTER_SECS.store(tuning.gone_after_secs, Ordering::Relaxed);
    HIDE_CLOSED.store(tuning.hide_closed, Ordering::Relaxed);
    TRIM_URLS.store(tuning.trim_urls, Ordering::Relaxed);
    *CLOSED_PROPERTIES.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = tuning.closed().unwrap_or_default();
}

/// Results a search returns at most, and players one invitation may go to.
const MAX_RESULTS: usize = 100;
const MAX_RECIPIENTS: usize = 16;

/// The player a session's URLs are given to.
#[derive(Clone, Copy)]
struct Viewer {
    pid: Option<u32>,
    /// Where the server sees its game (`here::seen`).
    seen: IpAddr,
    /// The address its game reaches the server from.
    client: IpAddr,
}

impl Viewer {
    fn of<CI>(ci: &ClientInfo<CI>) -> Self {
        Self {
            pid: ci.user_id,
            seen: crate::here::seen(*ci.address()).ip(),
            client: ci.address().ip(),
        }
    }
}

struct GameSessions {
    sessions: Arc<Sessions>,
    accounts: Arc<Accounts>,
    friends: Arc<Friends>,
    packs: Arc<Packs>,
    invitations: Invitations,
}

/// The lobbies a search offers (at most [`MAX_RESULTS`]), and how many were held back because the
/// player can't punch through (`strict`) and their host can't be reached (`open`, by host).
/// `open` is asked after the sessions are looked at, not while: it looks at them itself.
fn offered(
    sessions: &Sessions,
    type_id: u32,
    parameters: &[(u32, u32)],
    strict: bool,
    playable: impl Fn(&sessions::Session) -> bool,
    open: impl Fn(u32) -> Option<bool>,
) -> (Vec<(sessions::Key, sessions::Session)>, usize) {
    let limit = if strict { MAX_RESULTS * 4 } else { MAX_RESULTS };
    let candidates = sessions.find_where(type_id, parameters, limit, playable);
    if !strict {
        return (candidates, 0);
    }
    let (mut found, held): (Vec<_>, Vec<_>) = candidates.into_iter().partition(|(_, s)| offered_to_strict(open(s.host)));
    found.truncate(MAX_RESULTS);
    (found, held.len())
}

/// Whether a lobby is offered to a player who can't punch through, by what its host's announced
/// address answered: not when it was checked and didn't answer; when it did, or it wasn't
/// checked (a server on a private network, a check under way), it is.
fn offered_to_strict(host_open: Option<bool>) -> bool {
    host_open != Some(false)
}

/// Of the players a host just added to `session`, those joining it: who chose it from a search or
/// accepted an invitation into it (they're `joined` now). Only their joins are recorded
/// (`connections`): a host may add any PID, and those would be records of joins that never were.
fn joining(session: &sessions::Session, added: impl Iterator<Item = u32>) -> Vec<u32> {
    added.filter(|&p| p != session.host && session.joined(p)).collect()
}

/// Station URLs for the log: their addresses and ports, in order, without parameters.
fn urls_text(urls: &[StationURL]) -> String {
    let shown: Vec<String> = urls.iter().map(|u| format!("{}:{}", u.address, u.port)).collect();
    if shown.is_empty() {
        "no address".to_owned()
    } else {
        shown.join(", ")
    }
}

fn key(k: &GameSessionKey) -> sessions::Key {
    (k.type_id, k.session_id)
}

fn properties(list: &QList<Property>) -> Vec<(u32, u32)> {
    list.0.iter().map(|p| (p.id, p.value)).collect()
}

fn error(e: sessions::Error) -> Error {
    match e {
        sessions::Error::NotFound => Error::AccessDenied,
        sessions::Error::NotHost | sessions::Error::NotAllowed => Error::AccessDenied,
        sessions::Error::Full => Error::InternalError,
    }
}

/// Whether `url` is at a loopback address (127.x, ::1).
fn loopback(url: &StationURL) -> bool {
    url.address.parse::<IpAddr>().is_ok_and(|ip| ip.to_canonical().is_loopback())
}

/// `urls`, a game's as `viewer` is given them, with a game on the server's own machine first at
/// `at` (where the viewer reaches this machine; `local_port`: its socket's port on this machine,
/// not one a router forwards), and no address of this machine itself for any other viewer.
fn host_first(urls: &mut Vec<StationURL>, pid: u32, at: Option<IpAddr>, local_port: Option<u16>, viewer: IpAddr) {
    if let Some(at) = at.map(|at| at.to_string()) {
        let own = urls.iter().find(|u| u.scheme == "udp" && !crate::relay::owns(pid, u)).cloned();
        if let Some(mut url) = own.filter(|_| urls.first().is_none_or(|u| u.address != at)) {
            url.port = local_port.unwrap_or(url.port);
            url.address = at;
            urls.retain(|u| !(u.address == url.address && u.port == url.port));
            urls.insert(0, url);
            urls.truncate(crate::sessions::MAX_URLS);
        }
    }
    // This machine's own address reaches only a game on this machine: for any other viewer
    // it names the viewer's own PC, whose game would answer its own probes.
    if !viewer.to_canonical().is_loopback() && urls.iter().any(|u| !loopback(u)) {
        urls.retain(|u| !loopback(u));
    }
}

/// `urls` (one player's, as a viewer is given them) cut to the route the pair's relay gives: the
/// pair's relay address; and, for two players behind one public address, the addresses on their
/// network too, which they reach each other at. Nothing is cut when that would leave none.
fn trim_to_route(urls: Vec<StationURL>, relayed: &crate::relay::RelayUrl, pid: u32, same_public: bool) -> Vec<StationURL> {
    let is_route = |u: &StationURL| u.address == relayed.url.address && u.port == relayed.url.port || relayed.is(pid, u);
    let keep = |u: &StationURL| is_route(u) || (same_public && !crate::relay::owns(pid, u) && !loopback(u) && private(u));
    let kept: Vec<StationURL> = urls.iter().filter(|u| keep(u)).cloned().collect();
    if kept.iter().any(is_route) {
        kept
    } else {
        urls
    }
}

/// Whether `url` is at a private address (an address on a home or office network).
pub(crate) fn private(url: &StationURL) -> bool {
    match url.address.parse::<IpAddr>().map(|ip| ip.to_canonical()) {
        Ok(IpAddr::V4(ip)) => ip.is_private() || ip.is_link_local(),
        Ok(IpAddr::V6(ip)) => (ip.segments()[0] & 0xfe00) == 0xfc00,
        Err(_) => false,
    }
}

/// Tells the log which addresses each participant was given to `viewer` (what the game dials).
fn log_participants(logger: &Logger, viewer: u32, call: &str, participants: &[GameSessionParticipant]) {
    for p in participants.iter().filter(|p| p.pid != viewer) {
        info!(logger, "{viewer:#x} is given {:#x}'s addresses ({call}): {}", p.pid, urls_text(&p.station_urls.0));
    }
}

/// Whether `u`, one of `mate`'s registered URLs, is the relay route itself.
fn is_route_url(u: &StationURL, relayed: &crate::relay::RelayUrl, mate: u32) -> bool {
    (u.address == relayed.url.address && u.port == relayed.url.port) || relayed.is(mate, u)
}

/// The addresses in `all` (a mate's registered URLs) a game is not to send to when the pair is
/// on the relay `relayed`: every UDP one but the relay route, and (for two players behind one
/// public address) the private ones. The route need not be in `all`: the mate may be homed on
/// another node, and it is never what is avoided.
fn avoided(all: &[StationURL], relayed: &crate::relay::RelayUrl, mate: u32, same_public: bool) -> Vec<String> {
    let is_route = |u: &StationURL| is_route_url(u, relayed, mate);
    let kept_private = |u: &StationURL| same_public && !crate::relay::owns(mate, u) && !loopback(u) && private(u);
    all.iter()
        .filter(|u| u.scheme == "udp" && !is_route(u) && !kept_private(u))
        .map(|u| format!("{}:{}", u.address, u.port))
        .collect()
}

/// Where `viewer` (seen at `seen`) reaches `mate` directly: the address of its game as the
/// viewer is given it, a public one before a private one, as `address:port`.
fn direct_route(sessions: &Sessions, mate: u32, seen: IpAddr) -> Option<String> {
    let urls = sessions.urls_seen_from(mate, seen);
    let udp = || urls.iter().filter(|u| u.scheme == "udp" && !loopback(u));
    // Two players behind one public address reach each other on their network's.
    let best = if sessions.seen(mate) == Some(seen) {
        udp().find(|u| private(u))
    } else {
        udp().find(|u| !private(u))
    }
    .or_else(|| udp().next())?;
    Some(format!("{}:{}", best.address, best.port))
}

/// The addresses `pid`'s game is not to send to, as `address:port`: for each player it shares a
/// session with and reaches through a relay (a pair on the same relay node), that player's
/// registered addresses other than the relay route (see [`trim_to_route`]): the game takes them
/// from the player's own announcement and probes them all, and none of them carries the match.
/// `client` is where the server sees `pid`'s game connect from, and `seen` its public address.
/// With, for each address, the relay route of the player it belongs to (`address:port`): where
/// a packet meant for the address goes instead; none when the route is one of that player's own
/// registered addresses. A game that announced
/// its direct addresses before the pair had a relay (the relay is only learned when a lobby
/// forms) is dialled at them again when a match loads, and a client that sends them on to the
/// route is answered there.
pub(crate) fn avoid_routes(sessions: &Sessions, pid: u32, client: IpAddr, seen: IpAddr) -> Vec<(String, Option<String>)> {
    let mut avoid: Vec<(String, Option<String>)> = Vec::new();
    if !trimming() {
        return avoid;
    }
    for mate in sessions.mates(pid) {
        let all = sessions.urls(mate);
        let Some(template) = all.iter().find(|u| u.scheme == "udp").cloned() else { continue };
        let Some(relayed) = crate::relay::url(mate, pid, seen, client, &template) else {
            // A pair that plays directly: the mate's ports on the relay are for its other pairs
            // (the host's list names one for another player, say), and a packet meant for one
            // goes to the mate's own address.
            if let Some(direct) = direct_route(sessions, mate, seen) {
                for (address, port) in crate::relay::relay_addresses(mate, client) {
                    let text = format!("{address}:{port}");
                    if text != direct && !avoid.iter().any(|(t, _)| *t == text) {
                        avoid.push((text, Some(direct.clone())));
                    }
                }
            }
            continue;
        };
        let same_public = sessions.seen(mate) == Some(seen);
        // The route is one of the mate's own registered addresses (the game already has a live
        // connection to it, which redirected replies would starve): its other addresses are
        // dropped, not sent on.
        let route = (!all.iter().any(|u| is_route_url(u, &relayed, mate))).then(|| format!("{}:{}", relayed.url.address, relayed.url.port));
        for text in avoided(&all, &relayed, mate, same_public) {
            if !avoid.iter().any(|(t, _)| *t == text) {
                avoid.push((text, route.clone()));
            }
        }
        // The mate's ports on the other nodes (it has one for each pair it is in): a game that
        // was handed one (another player's list, forwarded, names the route of that pair) dials
        // it, and nothing there answers for this pair. Packets meant for one go to the route.
        let on_route = format!("{}:{}", relayed.url.address, relayed.url.port);
        for (address, port) in crate::relay::relay_addresses(mate, client) {
            let text = format!("{address}:{port}");
            if text != on_route && !avoid.iter().any(|(t, _)| *t == text) {
                avoid.push((text, route.clone()));
            }
        }
    }
    avoid
}

/// For each player `pid` shares a session with and reaches through a relay: that player's
/// connection ID (the `RVCID` its game announces in its URLs) and the relay route to it
/// (`address:port`). The game dials a peer by that ID when a match loads, at the addresses the
/// peer announced; a client that knows the ID puts the route there.
pub(crate) fn route_by_rvcid(sessions: &Sessions, pid: u32, client: IpAddr, seen: IpAddr) -> Vec<(String, String)> {
    let mut routes: Vec<(String, String)> = Vec::new();
    if !trimming() {
        return routes;
    }
    for mate in sessions.mates(pid) {
        let all = sessions.urls(mate);
        let Some(template) = all.iter().find(|u| u.scheme == "udp").cloned() else { continue };
        let Some(rvcid) = all.iter().find_map(|u| u.params.get("RVCID").cloned()) else {
            continue;
        };
        let Some(relayed) = crate::relay::url(mate, pid, seen, client, &template) else {
            // Plays directly: the game dials it at its own address, not at a relay address
            // another player's list names for it.
            if crate::relay::relay_addresses(mate, client).is_empty() {
                continue;
            }
            if let Some(direct) = direct_route(sessions, mate, seen) {
                if !routes.iter().any(|(r, _)| *r == rvcid) {
                    routes.push((rvcid, direct));
                }
            }
            continue;
        };
        if !routes.iter().any(|(r, _)| *r == rvcid) {
            routes.push((rvcid, format!("{}:{}", relayed.url.address, relayed.url.port)));
        }
    }
    routes
}

impl GameSessions {
    /// `pid`'s URLs as `viewer` is given them: [`Sessions::urls_seen_from`], and its relay URL
    /// last (see `relay`), which lets the viewer's packets through to it. (A player the relay
    /// carries has it first: its game announces it.)
    fn urls_for(&self, pid: u32, viewer: Viewer) -> Vec<StationURL> {
        let mut urls = self.sessions.urls_seen_from(pid, viewer.seen);
        // Its relay URL as its game announced it names the server as that game was told to;
        // this viewer is given the server's address as it reaches it. A viewer on this machine
        // reaches every one of its addresses, and keeps the URL as announced: it's where the
        // other game says it is when a match starts, and one address for both keeps it one peer.
        let viewer_here = crate::here::on_this_machine(viewer.client);
        // (Only the server's own relay's: a node's URL names the node, as everyone reaches it.)
        if !viewer_here {
            for url in urls.iter_mut().filter(|u| crate::relay::owns_locally(pid, u)) {
                if let Some(server) = crate::relay::local_server_for(viewer.client) {
                    url.address = server.to_string();
                }
            }
        }
        // A game on the server's own machine (the hosting player's): first at the server's
        // address as the viewer reaches it, on its LAN or the VPN it came by. The game announces
        // one adapter's address only, which a friend on another of its networks can't reach.
        let at = crate::here::host_game_for(pid, viewer.client);
        host_first(&mut urls, pid, at, at.and_then(|_| self.sessions.local_port(pid)), viewer.client);
        if let Some(asking) = viewer.pid {
            let template = urls.iter().find(|u| u.scheme == "udp").or(urls.first()).cloned();
            if let Some(relayed) = template.and_then(|t| crate::relay::url(pid, asking, viewer.seen, viewer.client, &t)) {
                // Not twice, for a game that announces it itself.
                if !urls.iter().any(|u| relayed.is(pid, u)) {
                    urls.push(relayed.url.clone());
                }
                // The pair is on a relay: the game is given that route and no other. Every other
                // address is one it would dial too, and one that answers handshakes and then
                // carries nothing, or names another node, ends the match.
                if TRIM_URLS.load(Ordering::Relaxed) && !viewer_here {
                    let same_public = self.sessions.seen(pid) == Some(viewer.seen);
                    urls = trim_to_route(urls, &relayed, pid, same_public);
                }
            }
        }
        urls
    }

    /// A session as `viewer` is given it.
    fn result(&self, viewer: Viewer, (k, session): (sessions::Key, sessions::Session)) -> GameSessionSearchResult {
        GameSessionSearchResult {
            session_key: GameSessionKey { type_id: k.0, session_id: k.1 },
            host_pid: session.host,
            host_urls: QList(self.urls_for(session.host, viewer)),
            attributes: QList(session.properties().into_iter().map(|(id, value)| Property { id, value }).collect()),
        }
    }

    /// A participant as other members see them: name and addresses only for those who joined
    /// themselves.
    fn participant(&self, viewer: Viewer, session: &sessions::Session, pid: u32) -> GameSessionParticipant {
        let joined = session.joined(pid);
        GameSessionParticipant {
            pid,
            name: if joined {
                self.accounts.name(pid).ok().flatten().unwrap_or_default()
            } else {
                String::new()
            },
            station_urls: QList(if joined { self.urls_for(pid, viewer) } else { vec![] }),
        }
    }

    /// `pid` leaves `k` on its own: its join's record ends only if it's in it (a player that never
    /// joined, or already left, has nothing to end).
    fn leave(&self, logger: &Logger, pid: u32, k: sessions::Key, how: &str) -> Result<(), Error> {
        if self.sessions.get(k).is_some_and(|s| s.has(pid)) {
            connections::ended(logger, pid, k, connections::End::Left);
        }
        // A session that's gone already (the game asks to leave one twice, or after its last
        // player ended it) is what leaving is after: nothing to refuse.
        let left = match self.sessions.remove(k, &[pid]) {
            Err(sessions::Error::NotFound) => Ok(()),
            other => other.map_err(error),
        };
        let now = self
            .sessions
            .get(k)
            .map_or_else(|| "it's ended".to_owned(), |s| format!("{} left in it", s.participants.len()));
        info!(logger, "{pid:#x} {how} session {k:?} ({now})");
        left
    }

    /// The session, if `pid` is in it: only members see who else is.
    fn member_of(&self, pid: u32, k: sessions::Key) -> Result<sessions::Session, Error> {
        self.sessions.get(k).filter(|s| s.has(pid)).ok_or(Error::AccessDenied)
    }
}

impl<CI> GameSessionProtocolServerTrait<CI> for GameSessions {
    fn create_session(
        &self,
        logger: &Logger,
        _ctx: &Context,
        ci: &mut ClientInfo<CI>,
        request: CreateSessionRequest,
        _client_registry: &ClientRegistry<CI>,
        _socket: &std::net::UdpSocket,
    ) -> Result<CreateSessionResponse, Error> {
        let pid = player(ci)?;
        let attributes = properties(&request.game_session.attributes);
        let (type_id, session_id) = self.sessions.create(pid, request.game_session.type_id, &attributes).map_err(error)?;
        info!(logger, "{pid:#x} created session {type_id}/{session_id} {attributes:?}");
        Ok(CreateSessionResponse {
            game_session_key: GameSessionKey { type_id, session_id },
        })
    }

    fn update_session(
        &self,
        logger: &Logger,
        _ctx: &Context,
        ci: &mut ClientInfo<CI>,
        request: UpdateSessionRequest,
        _client_registry: &ClientRegistry<CI>,
        _socket: &std::net::UdpSocket,
    ) -> Result<UpdateSessionResponse, Error> {
        let pid = player(ci)?;
        let update = &request.game_session_update;
        match self.sessions.update(pid, key(&update.session_key), &properties(&update.attributes)) {
            // The game updates a match once more as it leaves it, after the session ended with
            // its last player: there's nothing left to update, and that's not an error.
            Err(sessions::Error::NotFound) => Ok(UpdateSessionResponse),
            // With `session.hide_closed`, what changed is told: that is how the property a host
            // sets when it stops taking joiners is found (`session.closed_properties`).
            Ok(changed) => {
                if HIDE_CLOSED.load(Ordering::Relaxed) && !changed.is_empty() {
                    let list: Vec<String> = changed
                        .iter()
                        .map(|(id, before, after)| format!("{id}: {} -> {after}", before.map_or_else(|| "unset".to_owned(), |b| b.to_string())))
                        .collect();
                    info!(logger, "{pid:#x} updated session {:?}: {}", key(&update.session_key), list.join(", "));
                }
                Ok(UpdateSessionResponse)
            }
            Err(e) => Err(error(e)),
        }
    }

    fn delete_session(
        &self,
        logger: &Logger,
        _ctx: &Context,
        ci: &mut ClientInfo<CI>,
        request: DeleteSessionRequest,
        _client_registry: &ClientRegistry<CI>,
        _socket: &std::net::UdpSocket,
    ) -> Result<DeleteSessionResponse, Error> {
        let pid = player(ci)?;
        self.sessions.delete(pid, key(&request.game_session_key)).map_err(error)?;
        info!(logger, "{pid:#x} deleted session {:?}", key(&request.game_session_key));
        Ok(DeleteSessionResponse)
    }

    fn migrate_session(
        &self,
        logger: &Logger,
        _ctx: &Context,
        ci: &mut ClientInfo<CI>,
        request: MigrateSessionRequest,
        _client_registry: &ClientRegistry<CI>,
        _socket: &std::net::UdpSocket,
    ) -> Result<MigrateSessionResponse, Error> {
        // The session keeps its key; the player asking hosts it from now on if its host has gone
        // (see `Sessions::take_over`). The other players ask too, after the first: they're told
        // yes, and the session stays with the first.
        let pid = player(ci)?;
        let k = key(&request.game_session_key);
        let before = self.sessions.get(k).map(|s| s.host);
        if self.sessions.take_over_after(k, pid, gone, takeover_retry()) {
            if before != Some(pid) {
                info!(logger, "{pid:#x} hosts session {k:?} now, after {:#x}", before.unwrap_or_default());
            }
        } else if self.sessions.is_member(pid, k) {
            info!(logger, "{pid:#x} asked to host session {k:?}; its host {:#x} stays", before.unwrap_or_default());
        } else {
            return Err(Error::AccessDenied);
        }
        Ok(MigrateSessionResponse {
            game_session_key_migrated: request.game_session_key,
        })
    }

    fn leave_session(
        &self,
        logger: &Logger,
        _ctx: &Context,
        ci: &mut ClientInfo<CI>,
        request: LeaveSessionRequest,
        _client_registry: &ClientRegistry<CI>,
        _socket: &std::net::UdpSocket,
    ) -> Result<LeaveSessionResponse, Error> {
        let pid = player(ci)?;
        self.leave(logger, pid, key(&request.game_session_key), "left")?;
        Ok(LeaveSessionResponse)
    }

    fn get_session(
        &self,
        logger: &Logger,
        _ctx: &Context,
        ci: &mut ClientInfo<CI>,
        request: GetSessionRequest,
        _client_registry: &ClientRegistry<CI>,
        _socket: &std::net::UdpSocket,
    ) -> Result<GetSessionResponse, Error> {
        let pid = player(ci)?;
        let k = key(&request.game_session_key);
        let Some(session) = self.sessions.get(k) else {
            info!(logger, "{pid:#x} asked for session {k:?}: there's none");
            return Err(Error::AccessDenied);
        };
        let (host, members) = (session.host, session.participants.len());
        let result = self.result(Viewer::of(ci), (k, session));
        // What a joining game is told of the host, just before it reaches for it.
        info!(
            logger,
            "{pid:#x} asked for session {k:?}: host {host:#x}, {members} in it, the host at {}",
            urls_text(&result.host_urls.0)
        );
        Ok(GetSessionResponse { search_result: result })
    }

    fn search_sessions(
        &self,
        logger: &Logger,
        _ctx: &Context,
        ci: &mut ClientInfo<CI>,
        request: SearchSessionsRequest,
        _client_registry: &ClientRegistry<CI>,
        _socket: &std::net::UdpSocket,
    ) -> Result<SearchSessionsResponse, Error> {
        let pid = player(ci)?;
        let query = &request.game_session_query;
        // Only lobbies the player's game can load: their packs and their mode's (see `packs`).
        let playable = |s: &crate::sessions::Session| s.host != pid && offerable(s) && self.packs.offer(pid, s.host, s.attribute(crate::packs::MODE));
        // A player who can't punch through (a symmetric NAT, no forward) only to hosts that can
        // be reached from anywhere: a lobby whose host can't be would end in a failed join, and
        // with none found the game hosts its own (see `announce`).
        // With the relay, every lobby is: it carries what the players' games can't.
        let strict = self.sessions.punches_poorly(pid) && !crate::relay::available();
        let (found, held) = offered(&self.sessions, query.type_id, &properties(&query.parameters), strict, playable, crate::announce::open);
        if held > 0 {
            info!(
                logger,
                "{pid:#x} can't punch through (symmetric NAT, no forward): not offered {held} lobby(ies) whose host can't be reached from outside"
            );
        }
        // The game joins a session it found by reaching its host (a NAT probe), who then adds
        // it. Being offered a session gives nothing yet; reaching for its host is the choice
        // (see `Sessions::choose`).
        for (k, _) in &found {
            self.sessions.offer(*k, pid);
        }
        info!(
            logger,
            "{pid:#x} searched (type {}, {:?}): found {}{}",
            query.type_id,
            properties(&query.parameters),
            if found.is_empty() {
                "none".to_owned()
            } else {
                format!("{:?}", found.iter().map(|(k, s)| (*k, s.host)).collect::<Vec<_>>())
            },
            if held > 0 { format!(", {held} held back") } else { String::new() }
        );
        Ok(SearchSessionsResponse {
            search_results: QList(found.into_iter().map(|r| self.result(Viewer::of(ci), r)).collect()),
        })
    }

    fn send_invitation(
        &self,
        logger: &Logger,
        ctx: &Context,
        ci: &mut ClientInfo<CI>,
        request: SendInvitationRequest,
        client_registry: &ClientRegistry<CI>,
        socket: &std::net::UdpSocket,
    ) -> Result<SendInvitationResponse, Error> {
        let pid = player(ci)?;
        let invitation = request.invitation;
        let k = key(&invitation.session_key);
        // Only into a session the sender is in, and only friends.
        let session = self.sessions.get(k).filter(|s| s.joined(pid)).ok_or(Error::AccessDenied)?;
        let now = std::time::Instant::now();
        for &recipient in invitation.recipient_pids.0.iter().take(MAX_RECIPIENTS) {
            if recipient == pid || session.joined(recipient) || !self.friends.are_friends(pid, recipient) {
                info!(logger, "{pid:#x} can't invite {recipient:#x} into {k:?}: not a friend, or already in");
                continue;
            }
            self.invitations.send(k, pid, recipient, &invitation.message, crate::fixed::server_time(), now);
            // The game reaches the members (a NAT probe) before it accepts.
            self.sessions.invite(k, pid, recipient);
            let told = notify::send(
                logger,
                ctx,
                socket,
                client_registry,
                recipient,
                &notify::game_invitation(pid, k.0, k.1, &invitation.message),
            );
            info!(logger, "{pid:#x} invited {recipient:#x} into {k:?} (told: {told})");
        }
        Ok(SendInvitationResponse)
    }

    fn get_invitation_received_count(
        &self,
        _logger: &Logger,
        _ctx: &Context,
        ci: &mut ClientInfo<CI>,
        request: GetInvitationReceivedCountRequest,
        _client_registry: &ClientRegistry<CI>,
        _socket: &std::net::UdpSocket,
    ) -> Result<GetInvitationReceivedCountResponse, Error> {
        let pid = player(ci)?;
        let live = |k| self.sessions.get(k).is_some();
        let count = self.invitations.received(pid, request.game_session_type_id, live, std::time::Instant::now()).len();
        Ok(GetInvitationReceivedCountResponse {
            count: u32::try_from(count).unwrap_or(u32::MAX),
        })
    }

    fn get_invitations_received(
        &self,
        _logger: &Logger,
        _ctx: &Context,
        ci: &mut ClientInfo<CI>,
        request: GetInvitationsReceivedRequest,
        _client_registry: &ClientRegistry<CI>,
        _socket: &std::net::UdpSocket,
    ) -> Result<GetInvitationsReceivedResponse, Error> {
        let pid = player(ci)?;
        let live = |k| self.sessions.get(k).is_some();
        let range = request.result_range;
        let found = self.invitations.received(pid, request.game_session_type_id, live, std::time::Instant::now());
        Ok(GetInvitationsReceivedResponse {
            invitations: QList(
                found
                    .into_iter()
                    .skip(range.offset as usize)
                    .take(range.size as usize)
                    .map(|i| GameSessionInvitationReceived {
                        session_key: GameSessionKey {
                            type_id: i.key.0,
                            session_id: i.key.1,
                        },
                        sender_pid: i.sender,
                        message: i.message,
                        creation_time: DateTime(i.created),
                    })
                    .collect(),
            ),
        })
    }

    fn get_invitation_sent_count(
        &self,
        _logger: &Logger,
        _ctx: &Context,
        ci: &mut ClientInfo<CI>,
        request: GetInvitationSentCountRequest,
        _client_registry: &ClientRegistry<CI>,
        _socket: &std::net::UdpSocket,
    ) -> Result<GetInvitationSentCountResponse, Error> {
        let pid = player(ci)?;
        let live = |k| self.sessions.get(k).is_some();
        let count = self.invitations.sent(pid, request.game_session_type_id, live, std::time::Instant::now()).len();
        Ok(GetInvitationSentCountResponse {
            count: u32::try_from(count).unwrap_or(u32::MAX),
        })
    }

    fn get_invitations_sent(
        &self,
        _logger: &Logger,
        _ctx: &Context,
        ci: &mut ClientInfo<CI>,
        request: GetInvitationsSentRequest,
        _client_registry: &ClientRegistry<CI>,
        _socket: &std::net::UdpSocket,
    ) -> Result<GetInvitationsSentResponse, Error> {
        let pid = player(ci)?;
        let live = |k| self.sessions.get(k).is_some();
        let range = request.result_range;
        let found = self.invitations.sent(pid, request.game_session_type_id, live, std::time::Instant::now());
        Ok(GetInvitationsSentResponse {
            invitations: QList(
                found
                    .into_iter()
                    .skip(range.offset as usize)
                    .take(range.size as usize)
                    .map(|i| GameSessionInvitationSent {
                        session_key: GameSessionKey {
                            type_id: i.key.0,
                            session_id: i.key.1,
                        },
                        recipient_pid: i.recipient,
                        message: i.message,
                        creation_time: DateTime(i.created),
                    })
                    .collect(),
            ),
        })
    }

    /// The game joins the session itself next; accepting only answers the invitation.
    fn accept_invitation(
        &self,
        logger: &Logger,
        _ctx: &Context,
        ci: &mut ClientInfo<CI>,
        request: AcceptInvitationRequest,
        _client_registry: &ClientRegistry<CI>,
        _socket: &std::net::UdpSocket,
    ) -> Result<AcceptInvitationResponse, Error> {
        let pid = player(ci)?;
        let i = request.game_session_invitation;
        self.invitations.remove(key(&i.session_key), i.sender_pid, pid, std::time::Instant::now());
        self.sessions.answer(key(&i.session_key), pid, true);
        let there = self
            .sessions
            .get(key(&i.session_key))
            .map_or_else(|| "a session that's ended".to_owned(), |s| format!("host {:#x}, {} in it", s.host, s.participants.len()));
        info!(logger, "{pid:#x} accepted {:#x}'s invitation into {:?} ({there})", i.sender_pid, key(&i.session_key));
        Ok(AcceptInvitationResponse)
    }

    fn decline_invitation(
        &self,
        logger: &Logger,
        _ctx: &Context,
        ci: &mut ClientInfo<CI>,
        request: DeclineInvitationRequest,
        _client_registry: &ClientRegistry<CI>,
        _socket: &std::net::UdpSocket,
    ) -> Result<DeclineInvitationResponse, Error> {
        let pid = player(ci)?;
        let i = request.game_session_invitation;
        self.invitations.remove(key(&i.session_key), i.sender_pid, pid, std::time::Instant::now());
        self.sessions.answer(key(&i.session_key), pid, false);
        info!(logger, "{pid:#x} declined {:#x}'s invitation into {:?}", i.sender_pid, key(&i.session_key));
        Ok(DeclineInvitationResponse)
    }

    fn cancel_invitation(
        &self,
        _logger: &Logger,
        _ctx: &Context,
        ci: &mut ClientInfo<CI>,
        request: CancelInvitationRequest,
        _client_registry: &ClientRegistry<CI>,
        _socket: &std::net::UdpSocket,
    ) -> Result<CancelInvitationResponse, Error> {
        let pid = player(ci)?;
        let i = request.game_session_invitation;
        self.invitations.remove(key(&i.session_key), pid, i.recipient_pid, std::time::Instant::now());
        self.sessions.uninvite(key(&i.session_key), pid, i.recipient_pid);
        Ok(CancelInvitationResponse)
    }

    fn add_participants(
        &self,
        logger: &Logger,
        _ctx: &Context,
        ci: &mut ClientInfo<CI>,
        request: AddParticipantsRequest,
        _client_registry: &ClientRegistry<CI>,
        _socket: &std::net::UdpSocket,
    ) -> Result<AddParticipantsResponse, Error> {
        let pid = player(ci)?;
        let k = key(&request.game_session_key);
        let (public, private) = (&request.public_participant_ids.0, &request.private_participant_ids.0);
        if !self.sessions.is_host(pid, k) {
            info!(
                logger,
                "{pid:#x} tried adding {public:x?} (public) {private:x?} (private) to {k:?}, which it doesn't host: refused"
            );
            return Err(Error::AccessDenied);
        }
        if let Err(e) = self.sessions.add(k, public, private) {
            info!(logger, "{pid:#x} couldn't add {public:x?} (public) {private:x?} (private) to {k:?}: {e:?}");
            return Err(error(e));
        }
        let now = self.sessions.get(k).map_or(0, |s| s.participants.len());
        let elsewhere: Vec<String> = public.iter().chain(private).map(|p| format!("{p:x}={}", self.sessions.standing(*p))).collect();
        info!(logger, "{pid:#x} added {public:x?} (public) {private:x?} (private) to {k:?} ({now} in it)"; "they_stand" => elsewhere.join(", "));
        let added = request.public_participant_ids.0.iter().chain(&request.private_participant_ids.0).copied();
        for joining in self.sessions.get(k).map(|s| joining(&s, added)).unwrap_or_default() {
            connections::joined(logger, joining, k, pid);
        }
        Ok(AddParticipantsResponse)
    }

    fn remove_participants(
        &self,
        logger: &Logger,
        _ctx: &Context,
        ci: &mut ClientInfo<CI>,
        request: RemoveParticipantsRequest,
        _client_registry: &ClientRegistry<CI>,
        _socket: &std::net::UdpSocket,
    ) -> Result<RemoveParticipantsResponse, Error> {
        let pid = player(ci)?;
        let k = key(&request.game_session_key);
        // The host, or a player taking themself out. After a host drops, every player takes it
        // out, the new host first: for the others it's already out, which changes nothing.
        let ids = &request.participant_ids.0;
        let only_self = ids.iter().all(|&p| p == pid);
        let none_in = self.sessions.is_member(pid, k) && self.sessions.get(k).is_some_and(|s| ids.iter().all(|p| !s.has(*p)));
        if none_in {
            return Ok(RemoveParticipantsResponse);
        }
        if !only_self && !self.sessions.is_host(pid, k) {
            return Err(Error::AccessDenied);
        }
        let how = if only_self { connections::End::Left } else { connections::End::Removed };
        if let Some(session) = self.sessions.get(k) {
            for &out in ids.iter().filter(|&&p| session.has(p)) {
                connections::ended(logger, out, k, how);
            }
        }
        info!(logger, "{pid:#x} took {ids:x?} out of {k:?}{}", if only_self { " (itself)" } else { " (as host)" });
        // Players the host takes out may not join again on their own.
        if only_self {
            self.sessions.remove(k, ids).map_err(error)?;
        } else {
            self.sessions.remove_by_host(k, ids).map_err(error)?;
        }
        Ok(RemoveParticipantsResponse)
    }

    fn get_participant_count(
        &self,
        _logger: &Logger,
        _ctx: &Context,
        ci: &mut ClientInfo<CI>,
        request: GetParticipantCountRequest,
        _client_registry: &ClientRegistry<CI>,
        _socket: &std::net::UdpSocket,
    ) -> Result<GetParticipantCountResponse, Error> {
        let pid = player(ci)?;
        let session = self.member_of(pid, key(&request.game_session_key))?;
        #[allow(clippy::cast_possible_truncation)] // bounded by sessions::MAX_PARTICIPANTS
        Ok(GetParticipantCountResponse {
            count: session.participants.len() as u32,
        })
    }

    fn get_participants(
        &self,
        logger: &Logger,
        _ctx: &Context,
        ci: &mut ClientInfo<CI>,
        request: GetParticipantsRequest,
        _client_registry: &ClientRegistry<CI>,
        _socket: &std::net::UdpSocket,
    ) -> Result<GetParticipantsResponse, Error> {
        let pid = player(ci)?;
        let session = self.member_of(pid, key(&request.game_session_key))?;
        let range = &request.result_range;
        let participants = session
            .participants
            .iter()
            .skip(range.offset as usize)
            .take(range.size as usize)
            .map(|&p| self.participant(Viewer::of(ci), &session, p))
            .collect::<Vec<_>>();
        log_participants(logger, pid, "participants", &participants);
        Ok(GetParticipantsResponse {
            participants: QList(participants),
        })
    }

    fn register_urls(
        &self,
        _logger: &Logger,
        _ctx: &Context,
        ci: &mut ClientInfo<CI>,
        request: RegisterUrLsRequest,
        _client_registry: &ClientRegistry<CI>,
        _socket: &std::net::UdpSocket,
    ) -> Result<RegisterUrLsResponse, Error> {
        let pid = player(ci)?;
        let at = crate::here::seen(*ci.address());
        let observed = format!("prudp:/address={};port={}", at.ip(), at.port()).parse().map_err(|_| Error::InternalError)?;
        self.sessions.set_urls(pid, observed, request.station_urls.0);
        Ok(RegisterUrLsResponse)
    }

    fn join_session(
        &self,
        logger: &Logger,
        _ctx: &Context,
        ci: &mut ClientInfo<CI>,
        request: JoinSessionRequest,
        _client_registry: &ClientRegistry<CI>,
        _socket: &std::net::UdpSocket,
    ) -> Result<JoinSessionResponse, Error> {
        let pid = player(ci)?;
        let k = key(&request.game_session_key);
        self.sessions.join(pid, k).map_err(error)?;
        info!(logger, "{pid:#x} joined session {k:?}");
        if let Some(session) = self.sessions.get(k) {
            connections::joined(logger, pid, k, session.host);
        }
        Ok(JoinSessionResponse)
    }

    fn abandon_session(
        &self,
        logger: &Logger,
        _ctx: &Context,
        ci: &mut ClientInfo<CI>,
        request: AbandonSessionRequest,
        _client_registry: &ClientRegistry<CI>,
        _socket: &std::net::UdpSocket,
    ) -> Result<AbandonSessionResponse, Error> {
        let pid = player(ci)?;
        self.leave(logger, pid, key(&request.game_session_key), "abandoned")?;
        Ok(AbandonSessionResponse)
    }

    fn search_sessions_with_participants(
        &self,
        _logger: &Logger,
        _ctx: &Context,
        ci: &mut ClientInfo<CI>,
        request: SearchSessionsWithParticipantsRequest,
        _client_registry: &ClientRegistry<CI>,
        _socket: &std::net::UdpSocket,
    ) -> Result<SearchSessionsWithParticipantsResponse, Error> {
        // Only the caller's own sessions: answering for any PID would hand out other players'
        // session keys, and with a key anyone can join and see the members. Friends' sessions
        // can follow once there are friends.
        let pid = player(ci)?;
        let asked: Vec<u32> = request.participant_ids.0.iter().copied().filter(|&p| p == pid).collect();
        let found = if asked.is_empty() {
            vec![]
        } else {
            self.sessions.with_participants(request.game_session_type_id, &asked)
        };
        Ok(SearchSessionsWithParticipantsResponse {
            search_results: QList(
                found
                    .into_iter()
                    .take(MAX_RESULTS)
                    .map(|(k, s)| GameSessionSearchWithParticipantsResult {
                        participant_ids: QList(s.participants.clone()),
                        game_session_search_result: self.result(Viewer::of(ci), (k, s)),
                    })
                    .collect(),
            ),
        })
    }

    fn get_sessions(
        &self,
        _logger: &Logger,
        _ctx: &Context,
        ci: &mut ClientInfo<CI>,
        request: GetSessionsRequest,
        _client_registry: &ClientRegistry<CI>,
        _socket: &std::net::UdpSocket,
    ) -> Result<GetSessionsResponse, Error> {
        player(ci)?;
        let found = request
            .game_session_keys
            .0
            .iter()
            .take(MAX_RESULTS)
            .filter_map(|k| self.sessions.get(key(k)).map(|s| self.result(Viewer::of(ci), (key(k), s))))
            .collect();
        Ok(GetSessionsResponse { search_results: QList(found) })
    }

    fn get_participants_urls(
        &self,
        logger: &Logger,
        _ctx: &Context,
        ci: &mut ClientInfo<CI>,
        request: GetParticipantsUrLsRequest,
        _client_registry: &ClientRegistry<CI>,
        _socket: &std::net::UdpSocket,
    ) -> Result<GetParticipantsUrLsResponse, Error> {
        let pid = player(ci)?;
        let session = self.member_of(pid, key(&request.game_session_key))?;
        let participants = request
            .participant_ids
            .0
            .iter()
            .filter(|p| session.participants.contains(p))
            .take(MAX_RESULTS)
            .map(|&p| self.participant(Viewer::of(ci), &session, p))
            .collect::<Vec<_>>();
        log_participants(logger, pid, "participants' urls", &participants);
        Ok(GetParticipantsUrLsResponse {
            participants: QList(participants),
        })
    }
}

/// `GameSession.RegisterURLs`, read here rather than by the generated code: the game sends
/// entries that aren't station URLs as `quazal` reads them, and a parse failure made it abandon
/// the session it had just made. Each entry is logged; those that parse are kept.
const REGISTER_URLS: u32 = 21;
/// URLs read from one call at most.
const MAX_REGISTERED: u32 = 16;

struct GameSessionProtocol<CI> {
    generated: Box<dyn Protocol<CI>>,
    sessions: Arc<Sessions>,
}

impl<CI> Protocol<CI> for GameSessionProtocol<CI> {
    fn id(&self) -> u16 {
        self.generated.id()
    }

    fn name(&self) -> String {
        self.generated.name()
    }

    fn num_methods(&self) -> u32 {
        self.generated.num_methods()
    }

    fn handle(
        &self,
        logger: &Logger,
        ctx: &Context,
        ci: &mut ClientInfo<CI>,
        request: &quazal::rmc::Request,
        client_registry: &ClientRegistry<CI>,
        socket: &std::net::UdpSocket,
    ) -> Result<Vec<u8>, Error> {
        if request.method_id != REGISTER_URLS {
            return self.generated.handle(logger, ctx, ci, request, client_registry, socket);
        }
        let pid = player(ci)?;
        let mut stream = quazal::rmc::basic::ReadStream::from_bytes(&request.parameters);
        let count: u32 = stream.read().map_err(|_| Error::ParsingError)?;
        let mut urls = Vec::new();
        for _ in 0..count.min(MAX_REGISTERED) {
            let text: String = stream.read().map_err(|_| Error::ParsingError)?;
            match text.parse::<quazal::rmc::types::StationURL>() {
                Ok(url) => urls.push(url),
                Err(e) => info!(logger, "{pid:#x} registered a URL that isn't one ({e}): {text:?}"),
            }
        }
        info!(logger, "{pid:#x} registered URLs {urls:?}");
        let at = crate::here::seen(*ci.address());
        let observed = format!("prudp:/address={};port={}", at.ip(), at.port()).parse().map_err(|_| Error::InternalError)?;
        self.sessions.set_urls(pid, observed, urls);
        // Whether other players can reach it where it announces itself.
        crate::announce::check(logger, pid, false);
        Ok(Vec::new())
    }

    fn method_name(&self, method_id: u32) -> Option<String> {
        self.generated.method_name(method_id)
    }
}

pub fn new_protocol<CI: 'static>(sessions: Arc<Sessions>, accounts: Arc<Accounts>, friends: Arc<Friends>, packs: Arc<Packs>) -> Box<dyn Protocol<CI>> {
    Box::new(GameSessionProtocol {
        generated: Box::new(GameSessionProtocolServer::new(GameSessions {
            sessions: Arc::clone(&sessions),
            accounts,
            friends,
            packs,
            invitations: Invitations::default(),
        })),
        sessions,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A search by a player who can't punch through: lobbies whose host can't be reached are held
    /// back. What's asked about hosts looks at the sessions itself, as `announce::open` does:
    /// asked while the search held them, this would never end.
    #[test]
    fn a_strict_search_holds_back_unreachable_hosts_without_holding_the_sessions() {
        let sessions = Sessions::default();
        let a = sessions.create(10, 1, &[(3, 12)]).unwrap();
        let b = sessions.create(11, 1, &[(3, 12)]).unwrap();
        let open = |host: u32| {
            let _ = sessions.seen(host);
            Some(host == 11)
        };
        let (found, held) = offered(&sessions, 1, &[], true, |_| true, open);
        assert_eq!(found.iter().map(|(k, _)| *k).collect::<Vec<_>>(), vec![b]);
        assert_eq!(held, 1);
        let (found, held) = offered(&sessions, 1, &[], false, |_| true, open);
        assert_eq!((found.len(), held), (2, 0), "everyone else: as before");
        assert!(found.iter().any(|(k, _)| *k == a));
    }

    /// A host adding players: a join is recorded for one that chose the session, not for any PID
    /// the host names.
    #[test]
    fn only_players_joining_have_their_join_recorded() {
        let sessions = Sessions::default();
        let k = sessions.create(10, 1, &[(3, 12)]).unwrap();
        sessions.offer(k, 11);
        sessions.choose(11, 10);
        sessions.add(k, &[11, 12], &[]).unwrap();
        let session = sessions.get(k).unwrap();
        assert_eq!(joining(&session, [10, 11, 12].into_iter()), vec![11]);
    }

    #[test]
    fn a_player_who_cant_punch_through_isnt_sent_to_a_host_that_cant_be_reached() {
        assert!(!offered_to_strict(Some(false)));
        assert!(offered_to_strict(Some(true)));
        assert!(offered_to_strict(None), "not checked: offered");
    }

    /// Starleech's setup (issue 2): the server on the host's own PC, which is on a home network
    /// (192.168.8.100) and on Radmin VPN (26.142.163.136); the host's game announces its home
    /// address only. A friend on Radmin (26.106.234.58) is to be given the PC's Radmin address
    /// first, not the home network's, which only players on that network reach.
    #[test]
    fn a_friend_on_radmin_reaches_a_host_on_the_servers_pc_at_its_radmin_address_first() {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        let (home, radmin_host, friend) = (ip("192.168.8.100"), ip("26.142.163.136"), ip("26.106.234.58"));
        // This PC's address towards another: the Radmin adapter for Radmin's range, else home.
        let towards = |to: IpAddr| Some(if crate::here::in_radmin_range(to) { radmin_host } else { home });
        let game = |a: &str| format!("udp:/address={a};port=2346;PID=1048576;RVCID=984263342").parse::<StationURL>().unwrap();
        for (seen, announced) in [("127.0.0.1", "192.168.8.100"), ("192.168.8.100", "192.168.8.100")] {
            let sessions = Sessions::default();
            sessions.set_urls(10, format!("prudp:/address={seen};port=2347").parse().unwrap(), vec![game(announced)]);
            let mut urls = sessions.urls_seen_from(10, friend);
            let at = crate::here::host_game_for_with(true, Some(home), friend, towards);
            assert_eq!(at, Some(radmin_host), "the host's game seen at {seen}: where the friend reaches the PC");
            host_first(&mut urls, 10, at, sessions.local_port(10), friend);
            let list: Vec<String> = urls.iter().map(|u| format!("{}:{}", u.address, u.port)).collect();
            assert_eq!(list.first().map(String::as_str), Some("26.142.163.136:2346"), "seen at {seen}: {list:?}");
            assert!(!list.iter().any(|u| u.starts_with("127.")), "no loopback for another PC: {list:?}");
        }
    }

    fn url(address: &str, port: u16) -> StationURL {
        StationURL {
            scheme: "udp".into(),
            address: address.into(),
            port,
            params: Default::default(),
        }
    }

    fn node(address: &str, port: u16) -> crate::relay::RelayUrl {
        crate::relay::RelayUrl {
            url: url(address, port),
            node: crate::relay::plan::NodeId::Remote("syd".into()),
        }
    }

    /// A pair on a relay is given that relay's address and no other: not the player's public
    /// address, not an address on its own network, and not the relay of another node.
    #[test]
    fn a_pair_on_a_relay_is_given_only_that_relay() {
        let relay = node("139.180.170.19", 21033);
        let urls = vec![
            url("10.99.0.2", 2346),
            url("45.76.147.234", 2346),
            url("141.164.50.35", 21032),
            url("139.180.170.19", 21033),
        ];
        let kept = trim_to_route(urls, &relay, 7, false);
        assert_eq!(kept.iter().map(|u| (u.address.as_str(), u.port)).collect::<Vec<_>>(), vec![("139.180.170.19", 21033)]);
    }

    /// Two players behind one public address reach each other on their own network: those
    /// addresses stay, the public one does not.
    #[test]
    fn housemates_keep_their_own_network_next_to_the_relay() {
        let relay = node("139.180.170.19", 21033);
        let urls = vec![url("192.168.1.20", 2346), url("203.0.113.9", 2346), url("139.180.170.19", 21033)];
        let kept = trim_to_route(urls, &relay, 7, true);
        assert_eq!(kept.iter().map(|u| u.address.as_str()).collect::<Vec<_>>(), vec!["192.168.1.20", "139.180.170.19"]);
    }

    /// With the pair's relay address not among them, nothing is cut: a game is never left with
    /// no address.
    #[test]
    fn nothing_is_cut_when_the_relay_address_is_not_there() {
        let relay = node("139.180.170.19", 21033);
        let urls = vec![url("203.0.113.9", 2346)];
        assert_eq!(trim_to_route(urls, &relay, 7, false).len(), 1);
    }

    /// A mate homed on another node than the pair's relay (it registered only that node's URL and
    /// its own network's): both are avoided; the pair's relay address, which its list doesn't
    /// hold, is not in the answer. Housemates keep their own-network address.
    #[test]
    fn the_avoid_list_holds_every_address_but_the_relay_route() {
        let relay = node("139.180.170.19", 21033);
        let all = vec![url("141.164.50.35", 21032), url("10.99.0.2", 2346)];
        assert_eq!(avoided(&all, &relay, 7, false), vec!["141.164.50.35:21032", "10.99.0.2:2346"]);
        let with_route = vec![url("141.164.50.35", 21032), url("139.180.170.19", 21033)];
        assert_eq!(avoided(&with_route, &relay, 7, false), vec!["141.164.50.35:21032"]);
        let house = vec![url("192.168.1.20", 2346), url("203.0.113.9", 2346)];
        assert_eq!(avoided(&house, &relay, 7, true), vec!["203.0.113.9:2346"]);
        // The route among the mate's own addresses: its game already talks to it.
        assert!(all.iter().all(|u| !is_route_url(u, &relay, 7)));
        assert!(with_route.iter().any(|u| is_route_url(u, &relay, 7)));
    }
}
