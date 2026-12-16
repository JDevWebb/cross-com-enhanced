//! NAT traversal (protocol 3): helping two players' games reach each other.
//!
//! A game that wants to reach other players asks the server to have each of them probe it:
//! RequestProbeInitiation (1) with their station URLs, or RequestProbeInitiationExt (3) with
//! the station to probe as well. The server calls InitiateProbe (2) on each of those players'
//! games, and their packets open the way through both players' routers.
//!
//! A probe makes another player's game send to an address, so the server only asks it of
//! players who joined a session with the caller, host a match a search may offer (a player
//! finds one and probes its host before joining), or host a room of the caller's squad (a
//! squadmate looking at its party, `clans.rs`), a few at a time, and only towards the caller:
//! the public address the server sees it at, or a private one when both players are behind
//! that same public address (on one network).

use std::net::IpAddr;
use std::sync::Arc;

use grfs_protocols::nat_traversal::nat_traversal_protocol::InitiateProbeRequest;
use grfs_protocols::nat_traversal::nat_traversal_protocol::NatTraversalProtocolMethod;
use grfs_protocols::nat_traversal::nat_traversal_protocol::NatTraversalProtocolServer;
use grfs_protocols::nat_traversal::nat_traversal_protocol::NatTraversalProtocolServerTrait;
use grfs_protocols::nat_traversal::nat_traversal_protocol::RequestProbeInitiationExtRequest;
use grfs_protocols::nat_traversal::nat_traversal_protocol::RequestProbeInitiationExtResponse;
use grfs_protocols::nat_traversal::nat_traversal_protocol::RequestProbeInitiationRequest;
use grfs_protocols::nat_traversal::nat_traversal_protocol::RequestProbeInitiationResponse;
use grfs_protocols::nat_traversal::nat_traversal_protocol::NAT_TRAVERSAL_PROTOCOL_ID;
use quazal::prudp::ClientRegistry;
use quazal::rmc::basic::ToStream;
use quazal::rmc::types::StationURL;
use quazal::rmc::Error;
use quazal::rmc::Protocol;
use quazal::ClientInfo;
use quazal::Context;
use slog::info;
use slog::warn;
use slog::Logger;

use crate::sessions::Sessions;
use crate::ticket::player;

/// The most players one request may have probe the caller.
const MAX_TARGETS: usize = 8;
/// The most of the caller's own stations a plain request has probed.
const MAX_STATIONS: usize = 2;

struct NatTraversal {
    sessions: Arc<Sessions>,
    squads: Arc<crate::clans::Store>,
    rooms: Arc<crate::clans::Rooms>,
}

impl NatTraversal {
    /// Whether `host` hosts a room of `caller`'s squad (a squadmate looking at its party).
    fn hosts_squad_room_for(&self, host: u32, caller: u32) -> bool {
        self.rooms.hosted_by(host).is_some_and(|clan| self.squads.clan_of(caller).is_ok_and(|mine| mine == clan))
    }
}

/// The caller's stations a plain request has probed: those it registered at the address the
/// server sees it at (the game learns its public address and port for its peer-to-peer
/// socket), else the address and port the server sees.
fn own_stations(registered: &[StationURL], observed: &StationURL) -> Vec<StationURL> {
    let mut stations: Vec<StationURL> = Vec::new();
    for url in registered.iter().filter(|u| u.address == observed.address) {
        if stations.len() < MAX_STATIONS && !stations.iter().any(|s| s.address == url.address && s.port == url.port) {
            stations.push(url.clone());
        }
    }
    if stations.is_empty() {
        stations.push(observed.clone());
    }
    stations
}

/// The caller's peer-to-peer station, for its relay URL's scheme and parameters: one it registered,
/// else one made from its connection (`PID`, `RVCID`), for a joiner whose game hasn't registered
/// any yet.
fn peer_template(registered: &[StationURL], pid: u32, connection: Option<u32>, seen: IpAddr) -> Option<StationURL> {
    if let Some(url) = registered.iter().find(|u| u.scheme == "udp") {
        return Some(url.clone());
    }
    format!("udp:/address={seen};port=2346;PID={pid};RVCID={}", connection?).parse().ok()
}

/// The stations of a caller whose game named none (it couldn't learn its own address): those it
/// registered at the address the server sees it at; with no peer-to-peer one among them, its
/// game's socket on its own network as its client reported it (for a player at the same public
/// address, whose router may not loop back), then the address the server sees.
fn stations_unnamed(registered: &[StationURL], observed: &StationURL, local: Option<std::net::SocketAddrV4>, template: Option<&StationURL>) -> Vec<StationURL> {
    let mut stations = own_stations(registered, observed);
    if !stations.iter().any(|s| s.scheme == "udp") {
        if let (Some(local), Some(template)) = (local, template) {
            let mut lan = template.clone();
            lan.address = local.ip().to_string();
            lan.port = local.port();
            stations.insert(0, lan);
        }
    }
    stations
}

/// Whether a target seen at `target` may be asked to probe `station` for a caller seen at
/// `caller`: the caller's public address, or a private one when both are behind it; and for a
/// game on the server's own PC, any of this PC's addresses (a VPN's too: Radmin's 26.x looks
/// like the internet's, and the server sees that game at 127.0.0.1).
fn may_probe(station: &StationURL, caller: IpAddr, target: IpAddr) -> bool {
    may_probe_with(station, caller, target, crate::here::on_this_machine)
}

/// [`may_probe`], with whether an address is this PC's given by `on_machine`.
fn may_probe_with(station: &StationURL, caller: IpAddr, target: IpAddr, on_machine: impl Fn(IpAddr) -> bool) -> bool {
    match station.address.parse::<IpAddr>() {
        Ok(ip) if ip == caller => true,
        Ok(ip) if !ip.to_canonical().is_loopback() && on_machine(ip) && on_machine(caller) => true,
        Ok(IpAddr::V4(ip)) => {
            let [a, b, ..] = ip.octets();
            let private = ip.is_private() || (a == 100 && (64..128).contains(&b));
            private && caller == target
        }
        _ => false,
    }
}

/// The caller's own stations the target is asked to probe. When the pair is on a relay (and
/// `trim`), the relay's address is the route: the target is not also sent to the caller's public
/// address, a path that may answer the game's handshake and carry nothing; the addresses on the
/// caller's own network stay for two players behind one public address.
fn probe_stations(stations: &[StationURL], relayed: bool, same_public: bool, trim: bool, seen: IpAddr, target_seen: IpAddr) -> Vec<&StationURL> {
    stations
        .iter()
        .filter(|s| may_probe(s, seen, target_seen))
        .filter(|s| !(trim && relayed) || (same_public && crate::game_session::private(s)))
        .collect()
}

impl NatTraversal {
    /// Has each target probe each of `stations`, when the server may ask it of them.
    #[allow(clippy::too_many_arguments)]
    fn probe<CI>(
        &self,
        logger: &Logger,
        ctx: &Context,
        ci: &mut ClientInfo<CI>,
        caller: u32,
        seen: IpAddr,
        caller_client: IpAddr,
        targets: &[StationURL],
        stations: &[StationURL],
        client_registry: &ClientRegistry<CI>,
        socket: &std::net::UdpSocket,
        template: Option<&StationURL>,
    ) -> Result<(), Error> {
        if targets.len() > MAX_TARGETS {
            return Err(Error::AccessDenied);
        }
        // Asking to reach a host whose session a search offered: the caller chose it. Noted for
        // every target first, as the game asks for the session's members and its host at once.
        info!(
            logger,
            "{caller:#x} asked for probes: targets {}; its own stations {}",
            targets.iter().map(ToString::to_string).collect::<Vec<_>>().join(", "),
            stations.iter().map(ToString::to_string).collect::<Vec<_>>().join(", ")
        );
        // A pair on a relay: the server tells the target to probe the caller's relay URL below.
        // The caller may have asked with the target's direct address (it got that before the
        // pair went on the relay: a party's addresses stay when its host makes the new match
        // session), so it is still dialing an address that can't be reached. Tell it to probe
        // the target's relay URL too, so both games send to the pair's relay.
        let mut caller_probes: Vec<(u32, StationURL)> = Vec::new();
        for url in targets {
            let target = url
                .params
                .get("RVCID")
                .and_then(|c| c.parse::<quazal::ConnectionID>().ok())
                .and_then(|c| client_registry.client_by_connection_id(c));
            if let Some(other) = target.and_then(|t| t.try_borrow().ok().and_then(|t| t.user_id)).filter(|&p| p != caller) {
                if let Some(chosen) = self.sessions.choose(caller, other) {
                    crate::connections::attempted(logger, caller, chosen, other);
                }
            }
        }
        for url in targets {
            let Some(connection_id) = url.params.get("RVCID").and_then(|c| c.parse::<quazal::ConnectionID>().ok()) else {
                warn!(logger, "Not probing {url}: it has no RVCID");
                continue;
            };
            let Some(target) = client_registry.client_by_connection_id(connection_id) else {
                warn!(logger, "Not probing {url}: no one is connected with that RVCID");
                continue;
            };
            // The caller's own connection is borrowed already.
            let Ok(mut target) = target.try_borrow_mut() else {
                continue;
            };
            let Some(other) = target.user_id.filter(|&p| p != caller) else {
                continue;
            };
            if !self.sessions.share(caller, other) && !self.sessions.hosts_public(other) && !self.hosts_squad_room_for(other, caller) {
                warn!(
                    logger,
                    "Not probing {other:#x} for {caller:#x}: not in a session together, nor hosting a public one or a room of its squad";
                    "caller_in" => self.sessions.standing(caller), "target_in" => self.sessions.standing(other)
                );
                continue;
            }
            let address = *target.address();
            let target_seen = crate::here::seen(address).ip();
            // And the caller's relay URL, so the target's packets open the way there too: the
            // caller's game is given the target's (`game_session`), and each lets the other in.
            let relayed = crate::relay::probe(caller, seen, other, target_seen, address.ip(), template);
            if relayed.is_some() && !caller_probes.iter().any(|(pid, _)| *pid == other) {
                let other_template = peer_template(&self.sessions.registered(other), other, target.connection_id.map(u32::from), target_seen);
                if let Some(other_relayed) = other_template
                    .and_then(|t| crate::relay::url(other, caller, seen, caller_client, &t))
                    .map(|relayed| relayed.url)
                {
                    caller_probes.push((other, other_relayed));
                }
            }
            // The hosting player's own game: at the server's address as the target reaches it
            // (its LAN's or VPN's), which the game doesn't name itself.
            let hosted = crate::here::host_game_for(caller, address.ip()).and_then(|at| {
                let mut url = template?.clone();
                url.address = at.to_string();
                url.port = self.sessions.local_port(caller).unwrap_or(url.port);
                (!stations.iter().any(|s| s.address == url.address && s.port == url.port)).then_some(url)
            });
            let direct = probe_stations(stations, relayed.is_some(), seen == target_seen, crate::game_session::trimming(), seen, target_seen);
            for station in hosted.iter().chain(direct).chain(relayed.iter()) {
                let parameters = InitiateProbeRequest {
                    url_station_to_probe: station.clone(),
                }
                .to_bytes();
                info!(logger, "{other:#x} probes {station} for {caller:#x}");
                // As the server's own call, numbered and signed as its answers are: a packet made
                // as a client's request is dropped by the game.
                let method = NatTraversalProtocolMethod::InitiateProbe as u32;
                if let Err(e) = quazal::rmc::call_client(logger, ctx, socket, &mut target, NAT_TRAVERSAL_PROTOCOL_ID, method, parameters, true) {
                    warn!(logger, "Sending a probe request to {address} failed: {e}");
                }
            }
        }
        let method = NatTraversalProtocolMethod::InitiateProbe as u32;
        for (other, station) in caller_probes {
            let parameters = InitiateProbeRequest {
                url_station_to_probe: station.clone(),
            }
            .to_bytes();
            info!(logger, "{caller:#x} probes {station} for {other:#x} (the other side of their relay)");
            if let Err(e) = quazal::rmc::call_client(logger, ctx, socket, ci, NAT_TRAVERSAL_PROTOCOL_ID, method, parameters, true) {
                warn!(logger, "Sending a probe request to {caller:#x} failed: {e}");
            }
        }
        Ok(())
    }
}

impl<CI> NatTraversalProtocolServerTrait<CI> for NatTraversal {
    fn request_probe_initiation(
        &self,
        logger: &Logger,
        ctx: &Context,
        ci: &mut ClientInfo<CI>,
        request: RequestProbeInitiationRequest,
        client_registry: &ClientRegistry<CI>,
        socket: &std::net::UdpSocket,
    ) -> Result<RequestProbeInitiationResponse, Error> {
        let pid = player(ci)?;
        crate::connections::probed(pid);
        let at = crate::here::seen(*ci.address());
        let observed: StationURL = format!("prudp:/address={};port={}", at.ip(), at.port()).parse().map_err(|_| Error::InternalError)?;
        let registered = self.sessions.registered(pid);
        let stations = own_stations(&registered, &observed);
        let template = peer_template(&registered, pid, ci.connection_id.map(u32::from), at.ip());
        let caller_client = ci.address().ip();
        self.probe(
            logger,
            ctx,
            ci,
            pid,
            at.ip(),
            caller_client,
            &request.url_target_list.0,
            &stations,
            client_registry,
            socket,
            template.as_ref(),
        )?;
        Ok(RequestProbeInitiationResponse)
    }

    fn request_probe_initiation_ext(
        &self,
        logger: &Logger,
        ctx: &Context,
        ci: &mut ClientInfo<CI>,
        request: RequestProbeInitiationExtRequest,
        client_registry: &ClientRegistry<CI>,
        socket: &std::net::UdpSocket,
    ) -> Result<RequestProbeInitiationExtResponse, Error> {
        let pid = player(ci)?;
        crate::connections::probed(pid);
        let at = crate::here::seen(*ci.address());
        let seen: IpAddr = at.ip();
        let station = request.url_station_to_probe;
        // A game that couldn't learn its own public address (behind a symmetric NAT, such as
        // Cloudflare's WARP) asks with an empty one: its stations as a plain request has them.
        let registered = self.sessions.registered(pid);
        let template = peer_template(&registered, pid, ci.connection_id.map(u32::from), seen);
        let stations = if station.address.is_empty() {
            let observed: StationURL = format!("prudp:/address={};port={}", at.ip(), at.port()).parse().map_err(|_| Error::InternalError)?;
            let local = self.sessions.reachability(pid).filter(|r| r.seen == seen).map(|r| r.local);
            stations_unnamed(&registered, &observed, local, template.as_ref())
        } else if crate::relay::owns(pid, &station) {
            // Its relay URL, which the relay's own station (below) covers.
            Vec::new()
        } else if may_probe(&station, seen, seen) {
            vec![station]
        } else {
            warn!(logger, "{pid:#x} asked for probes to {station}, not an address of its own; refused");
            return Err(Error::AccessDenied);
        };
        let caller_client = ci.address().ip();
        self.probe(
            logger,
            ctx,
            ci,
            pid,
            seen,
            caller_client,
            &request.url_target_list.0,
            &stations,
            client_registry,
            socket,
            template.as_ref(),
        )?;
        Ok(RequestProbeInitiationExtResponse)
    }
}

pub fn new_protocol<CI: 'static>(sessions: Arc<Sessions>, squads: Arc<crate::clans::Store>, rooms: Arc<crate::clans::Rooms>) -> Box<dyn Protocol<CI>> {
    Box::new(NatTraversalProtocolServer::new(NatTraversal { sessions, squads, rooms }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(s: &str) -> StationURL {
        s.parse().unwrap()
    }

    #[test]
    fn a_plain_request_has_the_callers_public_stations_probed() {
        let observed = url("prudp:/address=203.0.113.7;port=19259");
        // As kept: what the game registered that may be passed on.
        let registered = vec![
            url("udp:/address=203.0.113.7;port=22014;PID=1048577;RVCID=1"),
            url("udp:/address=192.168.1.110;port=2346;PID=1048577;RVCID=1"),
            url("udp:/address=203.0.113.7;port=22014;PID=1048577;RVCID=1"),
        ];
        let stations = own_stations(&registered, &observed);
        assert_eq!(stations.len(), 1);
        assert_eq!((stations[0].address.as_str(), stations[0].port), ("203.0.113.7", 22014));
        let none = own_stations(&[], &observed);
        assert_eq!(none.iter().map(ToString::to_string).collect::<Vec<_>>(), vec![observed.to_string()]);
    }
    /// A joiner that named no station and registered none yet: its game's socket on its network,
    /// as its client reported it, first (for a host behind the same public address), never the
    /// port of its connection to the server as if it were the game's.
    #[test]
    fn a_caller_naming_no_station_is_probed_on_its_network_first() {
        let observed = url("prudp:/address=203.0.113.7;port=56747");
        let template = peer_template(&[], 0x10_0001, Some(984_263_340), "203.0.113.7".parse().unwrap()).unwrap();
        assert_eq!((template.scheme.as_str(), template.params.get("PID").map(String::as_str)), ("udp", Some("1048577")));
        let stations = stations_unnamed(&[], &observed, Some("192.168.4.145:2346".parse().unwrap()), Some(&template));
        assert_eq!(
            (stations[0].scheme.as_str(), stations[0].address.as_str(), stations[0].port),
            ("udp", "192.168.4.145", 2346)
        );
        assert_eq!(stations[0].params.get("RVCID").map(String::as_str), Some("984263340"));
        assert!(may_probe(&stations[0], "203.0.113.7".parse().unwrap(), "203.0.113.7".parse().unwrap()), "a housemate");
        assert!(!may_probe(&stations[0], "203.0.113.7".parse().unwrap(), "198.51.100.9".parse().unwrap()), "nobody else");
        // With a peer-to-peer station registered, those as before.
        let registered = vec![url("udp:/address=203.0.113.7;port=32816;PID=1048577;RVCID=1")];
        let stations = stations_unnamed(&registered, &observed, Some("192.168.4.145:2346".parse().unwrap()), Some(&template));
        assert_eq!(stations.iter().map(|s| s.port).collect::<Vec<_>>(), vec![32816]);
    }

    #[test]
    fn probes_go_only_to_the_callers_public_address_or_its_shared_network() {
        let caller: IpAddr = "203.0.113.7".parse().unwrap();
        let elsewhere: IpAddr = "198.51.100.9".parse().unwrap();
        let public = url("udp:/address=203.0.113.7;port=22014");
        let lan = url("udp:/address=192.168.1.110;port=2346");
        assert!(may_probe(&public, caller, elsewhere));
        assert!(may_probe(&lan, caller, caller), "two players behind one address");
        assert!(!may_probe(&lan, caller, elsewhere), "not into another network");
        assert!(!may_probe(&url("udp:/address=198.51.100.200;port=1"), caller, elsewhere), "nor someone else's address");
        assert!(!may_probe(&url("udp:/address=127.0.0.1;port=1"), caller, caller));
    }

    /// Issue 2: a game on the server's own PC (seen at 127.0.0.1) asked for probes to its Radmin
    /// address, 26.142.163.136, which the server refused as "not an address of its own", and the
    /// join ended two seconds later.
    #[test]
    fn a_game_on_the_servers_pc_may_ask_for_probes_to_any_of_the_pcs_addresses() {
        let pc = |ip: IpAddr| ["127.0.0.1", "192.168.8.100", "26.142.163.136", "172.16.0.2"].iter().any(|a| a.parse::<IpAddr>() == Ok(ip));
        let ask = |station: &str, caller: &str| {
            may_probe_with(
                &url(&format!("udp:/address={station};port=2346;RVCID=984263338")),
                caller.parse().unwrap(),
                caller.parse().unwrap(),
                pc,
            )
        };
        assert!(ask("26.142.163.136", "127.0.0.1"), "its Radmin address");
        assert!(ask("192.168.8.100", "127.0.0.1"), "its home address");
        assert!(!ask("26.142.163.137", "127.0.0.1"), "not an address of this PC");
        assert!(
            !ask("127.0.0.1", "192.168.8.100"),
            "this PC's own address names the prober's PC, for a caller seen at another"
        );
        assert!(!ask("26.142.163.136", "203.0.113.7"), "a player elsewhere can't name this PC's addresses");
    }

    fn station(address: &str, port: u16) -> StationURL {
        StationURL {
            scheme: "udp".into(),
            address: address.into(),
            port,
            params: Default::default(),
        }
    }

    /// A party's host makes a new match session: the party member asks for probes to the host's
    /// direct address it already had, while the server has just put the pair on a relay. The
    /// target is told the member's relay URL, and the member must be told the host's: both sides
    /// then send to the relay, not one to a direct address no packet comes back from.
    #[test]
    fn a_relayed_party_starting_a_new_match_is_told_the_relay_route_on_both_sides() {
        use std::sync::Arc;

        const HOST: u32 = 0x10001d;
        const MEMBER: u32 = 0x100074;
        let logger = Logger::root(slog::Discard, slog::o!());
        let sessions = Arc::new(Sessions::default());
        let plan = crate::relay::plan::Plan::new(Some(crate::relay::loopback_for_tests(&sessions, 2)), Arc::clone(&sessions), false, logger.clone());
        let host_seen: IpAddr = "200.229.0.194".parse().unwrap();
        let member_seen: IpAddr = "203.0.113.74".parse().unwrap();
        let host_template: StationURL = "udp:/address=200.229.0.194;port=8442;PID=1048605;RVCID=42".parse().unwrap();
        let member_template: StationURL = "udp:/address=203.0.113.74;port=2346;PID=1048692;RVCID=43".parse().unwrap();
        sessions.set_urls(HOST, "prudp:/address=200.229.0.194;port=2347".parse().unwrap(), vec![host_template.clone()]);
        sessions.set_urls(MEMBER, "prudp:/address=203.0.113.74;port=2347".parse().unwrap(), vec![member_template.clone()]);
        // They were relayed together in the party, then the host made the new match session and
        // the member joined it from the party.
        let party = sessions.create(HOST, 1, &[(7, 1), (3, 0)]).unwrap();
        sessions.invite(party, HOST, MEMBER);
        sessions.answer(party, MEMBER, true);
        sessions.add(party, &[MEMBER], &[]).unwrap();
        plan.needs(&logger, HOST, MEMBER, "couldn't keep a join");
        let game = sessions.create(HOST, 1, &[(3, 12)]).unwrap();
        sessions.join(MEMBER, game).unwrap();
        assert!(sessions.share(HOST, MEMBER));
        assert!(plan.pair_relayed(HOST, MEMBER));

        // The two relay lookups a probe request makes for a relayed pair: the member's URL for
        // the host to probe, and the host's URL for the member to probe. Both on the pair's node.
        let to_host = plan.probe(MEMBER, member_seen, HOST, host_seen, host_seen, Some(&member_template)).unwrap();
        let to_host_route = plan.url(MEMBER, HOST, host_seen, host_seen, &member_template).unwrap();
        let to_member = plan.url(HOST, MEMBER, member_seen, member_seen, &host_template).unwrap();
        assert_eq!(to_host_route.node, crate::relay::plan::NodeId::Local);
        assert_eq!(to_member.node, crate::relay::plan::NodeId::Local);
        assert_eq!((to_host.address.as_str(), to_host.port), (to_host_route.url.address.as_str(), to_host_route.url.port));
        assert_eq!(to_host.address, to_member.url.address, "both sides reach the same relay");
        assert_ne!(to_host.port, to_member.url.port, "each player's own port on it");
        assert_eq!(to_host.params.get("RVCID").map(String::as_str), Some("43"));
        assert_eq!(to_member.url.params.get("RVCID").map(String::as_str), Some("42"));
    }

    /// A pair on a relay is sent to the relay only: the caller's public address, which may answer
    /// a handshake and carry nothing, is not probed; two players behind one public address keep
    /// their own-network addresses; with the setting off, or no relay for the pair, as before.
    #[test]
    fn a_pair_on_a_relay_is_not_sent_to_the_callers_public_address() {
        let public: IpAddr = "45.76.147.234".parse().unwrap();
        let other: IpAddr = "108.61.127.90".parse().unwrap();
        let stations = vec![station("45.76.147.234", 2346), station("10.99.0.2", 2346)];
        let names = |v: Vec<&StationURL>| v.iter().map(|s| s.address.clone()).collect::<Vec<_>>();
        assert!(probe_stations(&stations, true, false, true, public, other).is_empty());
        assert_eq!(names(probe_stations(&stations, false, false, true, public, other)), vec!["45.76.147.234"]);
        assert_eq!(names(probe_stations(&stations, true, false, false, public, other)), vec!["45.76.147.234"]);
        // Two players behind one public address: the address on their own network stays.
        assert_eq!(names(probe_stations(&stations, true, true, true, public, public)), vec!["10.99.0.2"]);
    }
}
