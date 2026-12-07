//! The relay's ports and who may send to them, and where each packet goes: no sockets, sessions
//! or logging, so whatever serves the ports (the server's own relay, or later a relay on a
//! machine of its own) keeps the same rules.

use std::collections::HashMap;
use std::net::IpAddr;
use std::net::SocketAddr;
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
}

impl State {
    /// A state for `ports` ports, none of them given yet.
    pub(super) fn new(ports: usize) -> Self {
        Self {
            owners: (0..ports).map(|_| None).collect(),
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
    pub(super) fn port_for(&mut self, pid: u32) -> Option<usize> {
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
        });
        if p.seen != seen {
            p.seen = seen;
            p.at = None;
        }
        p.heard = Instant::now();
        true
    }

    /// Where a packet that came to port `i` from `from` (seen by the server at `seen`) goes: the
    /// port to send it from and the address to send it to, once both players have sent to each
    /// other's port. Notes where the sender's packets come from.
    pub(super) fn route(&mut self, i: usize, from: SocketAddr, seen: IpAddr, len: usize) -> Route {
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
    pub(super) fn gone(&mut self, pid: u32) {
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
}
