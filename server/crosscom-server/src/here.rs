//! Where the server is, as each client reaches it, and where its players are, as everyone else
//! does: for a server at home, on the same network as some of its players.
//!
//! A server on the internet is set up with its public address (`public_address`), and players
//! elsewhere reach it there. Its host's own game, and players on the host's network, reach it on
//! this machine or at its address on that network instead: sent to the public address, they'd
//! go out through the router and back in, which many routers don't do, and the server would see
//! them come from the router, not from where their tickets were issued (each ticket holds the
//! address it was issued to). So each client is given the server's address as it reaches it
//! ([`server_for`]): the online config's sign-in address and the secure server's.
//!
//! Players elsewhere see a player on the server's network at the network's public address, the
//! server's own (behind the same router), not at the private address the server sees it at
//! ([`seen`]): their games are given that, with the player's port, and players on the network
//! get its addresses there first, as players behind one router do (`Sessions::urls_seen_from`).
//!
//! Only for a server whose public address is a public one: a server set up by its address on a
//! LAN or VPN is reached there by all, as before. A player on a VPN reaches the server at its
//! address there too. For everyone else, a player on a VPN whose addresses are private (a
//! ZeroTier network's, say) counts as on the server's network; one on Tailscale's
//! (100.64.0.0/10) doesn't, and is seen where it is.
//!
//! Radmin VPN gives its members addresses in 26.0.0.0/8, which look like the internet's. A
//! client there counts as on a VPN with the server only when this machine has an address there
//! too ([`radmin_peer_with`]): then it's given the server's Radmin address, as on any other VPN.
//!
//! The hosting player's own game reaches the server on this machine, and announces one adapter's
//! address only. So each player is given it at the server's address as that player reaches the
//! server ([`host_game_for`]): a friend on the VPN at the VPN's, one on the LAN at the LAN's.

use std::net::IpAddr;
use std::net::Ipv4Addr;
use std::net::SocketAddr;
use std::net::UdpSocket;
use std::sync::Mutex;
use std::sync::OnceLock;

/// The server's public address, once it's serving with one.
static PUBLIC: OnceLock<IpAddr> = OnceLock::new();
/// Whether every client on this machine, a LAN or a VPN gets the server's address there, even for
/// a server whose public address isn't a public one (`answer_as_reached`).
static AS_REACHED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The players whose games reach the server from this machine itself (the hosting player's).
static ON_MACHINE: Mutex<Vec<u32>> = Mutex::new(Vec::new());

/// This machine's address on the VPN a player elsewhere last reached the server by.
static VPN_CAME_BY: Mutex<Option<IpAddr>> = Mutex::new(None);

/// Has every client on this machine, a LAN or a VPN given the server's address there
/// (`answer_as_reached`: a server hosted from the launcher for its network and VPN alone).
pub fn set_as_reached(on: bool) {
    AS_REACHED.store(on, std::sync::atomic::Ordering::Relaxed);
}

/// Notes the server's public address, as it starts serving.
pub fn set_public(public: IpAddr) {
    let _ = PUBLIC.set(public.to_canonical());
}

/// The server's public address, when it's serving with one that's public.
#[must_use]
pub fn public() -> Option<IpAddr> {
    PUBLIC.get().copied().filter(|ip| is_public(*ip))
}

/// Whether `ip` could be reached from anywhere on the internet: not this machine, nor a private,
/// shared (carrier-grade NAT, Tailscale) or link-local address.
#[must_use]
pub fn is_public(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            let shared = a == 100 && (64..128).contains(&b);
            !(v4.is_private() || v4.is_loopback() || v4.is_link_local() || v4.is_unspecified() || v4.is_broadcast() || shared || a == 0 || a >= 224)
        }
        IpAddr::V6(v6) => {
            let first = v6.segments()[0];
            !(v6.is_loopback() || v6.is_unspecified() || (first & 0xfe00) == 0xfc00 || (first & 0xffc0) == 0xfe80)
        }
    }
}

/// Whether `ip` is this machine, or on a network of its own (a private or link-local address):
/// a client there reaches the server without going through the router.
fn on_own_network(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => v4.is_loopback() || v4.is_private() || v4.is_link_local(),
        IpAddr::V6(v6) => {
            let first = v6.segments()[0];
            v6.is_loopback() || (first & 0xfe00) == 0xfc00 || (first & 0xffc0) == 0xfe80
        }
    }
}

/// This machine's address on the network towards `to` (no packet is sent).
fn local_ip_towards(to: IpAddr) -> Option<IpAddr> {
    let bind: SocketAddr = match to {
        IpAddr::V4(_) => (Ipv4Addr::UNSPECIFIED, 0).into(),
        IpAddr::V6(_) => (std::net::Ipv6Addr::UNSPECIFIED, 0).into(),
    };
    let socket = UdpSocket::bind(bind).ok()?;
    socket.connect((to, 9)).ok()?;
    Some(socket.local_addr().ok()?.ip()).filter(|ip| !ip.is_unspecified())
}

/// Whether `ip` is in Radmin VPN's range (26.0.0.0/8).
#[must_use]
pub fn in_radmin_range(ip: IpAddr) -> bool {
    matches!(ip.to_canonical(), IpAddr::V4(v4) if v4.octets()[0] == 26)
}

/// Whether `client`, at an address in Radmin VPN's range, is on Radmin VPN with this machine:
/// this machine's address towards it (`towards`) is in that range too. (The range is a real
/// one on the internet: without Radmin here, a client there is like any other.)
#[must_use]
pub fn radmin_peer_with(client: IpAddr, towards: impl FnOnce(IpAddr) -> Option<IpAddr>) -> bool {
    in_radmin_range(client) && towards(client.to_canonical()).is_some_and(in_radmin_range)
}

/// The server's address as `client` reaches it, for a server whose public address is `public`:
/// from this machine, a network of its own or a VPN (any address that isn't a public one, or
/// one on Radmin VPN with this machine), its address there; from the internet, the public one.
/// With `as_reached`, so for a server whose public address isn't a public one too.
#[must_use]
pub fn server_for(public: IpAddr, client: IpAddr, as_reached: bool) -> IpAddr {
    server_for_with(public, client, as_reached, local_ip_towards)
}

/// [`server_for`], with this machine's address towards another given by `towards`.
#[must_use]
pub fn server_for_with(public: IpAddr, client: IpAddr, as_reached: bool, towards: impl Fn(IpAddr) -> Option<IpAddr>) -> IpAddr {
    let client = client.to_canonical();
    let from_internet = is_public(client) && !radmin_peer_with(client, &towards);
    if !(is_public(public) || as_reached) || from_internet {
        return public;
    }
    if client.is_loopback() {
        return client;
    }
    towards(client).unwrap_or(public)
}

/// Whether `client` is this machine itself: its loopback address, or one of its adapters'.
#[must_use]
pub fn on_this_machine(client: IpAddr) -> bool {
    let client = client.to_canonical();
    client.is_loopback() || (!client.is_unspecified() && local_ip_towards(client) == Some(client))
}

/// This machine's address on a VPN for LAN play, when it's on one: Radmin VPN's (26.0.0.0/8),
/// Hamachi's (25.0.0.0/8) or Tailscale's (100.64.0.0/10), found by which adapter reaches each
/// VPN's own range (no packet is sent).
fn vpn_address() -> Option<IpAddr> {
    let on_vpn = |to: [u8; 4]| match local_ip_towards(IpAddr::V4(Ipv4Addr::from(to))) {
        Some(IpAddr::V4(ip)) => {
            let [a, b, ..] = ip.octets();
            let there = if to[0] == 100 { a == 100 && (64..128).contains(&b) } else { a == to[0] };
            there.then_some(IpAddr::V4(ip))
        }
        _ => None,
    };
    // Radmin VPN's gateway, Hamachi's range, Tailscale's resolver.
    [[26, 0, 0, 1], [25, 0, 0, 1], [100, 100, 100, 100]].into_iter().find_map(on_vpn)
}

/// Where players elsewhere reach a game running on this machine (the hosting player's own), for
/// that game to tell them itself: the server's public address; for a server set up on its
/// network alone, this machine's address on the VPN a player last came by (else on one it's
/// found on), since players on the network itself reach the address the game names anyway.
#[must_use]
pub fn host_reached_at() -> Option<IpAddr> {
    let public = PUBLIC.get().copied()?;
    if is_public(public) {
        return Some(public);
    }
    let came_by = *VPN_CAME_BY.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    Some(came_by.or_else(vpn_address).unwrap_or(public))
}

/// What the address echo tells a game asking from `client`: where players elsewhere see it
/// ([`seen`]); for a game on this machine that they wouldn't reach there (a server set up on
/// its network alone sees it at this machine's own address), [`host_reached_at`].
#[must_use]
pub fn echoed(client: SocketAddr) -> SocketAddr {
    let seen = seen(client);
    if on_this_machine(client.ip()) && on_this_machine(seen.ip()) {
        if let Some(at) = host_reached_at() {
            return SocketAddr::new(at, seen.port());
        }
    }
    seen
}

/// The server's address a game asking from `client` gives other players for its relay port:
/// as it reaches the server ([`server_as_reached`]), or for a game on this machine, where
/// players elsewhere reach this machine ([`host_reached_at`]).
#[must_use]
pub fn server_to_announce(client: IpAddr, fallback: IpAddr) -> IpAddr {
    if on_this_machine(client) {
        if let Some(at) = host_reached_at() {
            return at;
        }
    }
    server_as_reached(client, fallback)
}

/// Notes whether `pid`'s game reaches the server from this machine itself (`client`: where the
/// server sees its connection): this machine's own address, or one of its adapters'. And for a
/// player elsewhere who came by a VPN, this machine's address there.
pub fn note_player(pid: u32, client: IpAddr) {
    let client = client.to_canonical();
    let here = on_this_machine(client);
    if !here {
        if let Some(public) = PUBLIC.get().copied() {
            let at = server_for(public, client, true);
            if at != public && !at.is_loopback() && !is_public(public) {
                *VPN_CAME_BY.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(at);
            }
        }
    }
    let mut on_machine = ON_MACHINE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    on_machine.retain(|p| *p != pid);
    if here && on_machine.len() < 64 {
        on_machine.push(pid);
    }
}

/// Whether `pid`'s game reaches the server from this machine itself (see [`note_player`]).
#[must_use]
pub fn player_on_machine(pid: u32) -> bool {
    ON_MACHINE.lock().unwrap_or_else(std::sync::PoisonError::into_inner).contains(&pid)
}

/// `ip` as the relay tells players apart by: for a game on this machine, this machine's own
/// address whichever of its addresses the packet came from. Such a game sends to the server at
/// one of them and to another player's relay URL at another (the one that player reaches the
/// server at), and is the same game at both. Checked only while a game on this machine is
/// signed in.
#[must_use]
pub fn same_machine_as_one(ip: IpAddr) -> IpAddr {
    let any = !ON_MACHINE.lock().unwrap_or_else(std::sync::PoisonError::into_inner).is_empty();
    if any && on_this_machine(ip) {
        return IpAddr::V4(Ipv4Addr::LOCALHOST);
    }
    ip
}

/// Where `viewer` (the address its game reaches the server from) reaches `pid`'s game, when that
/// game runs on this machine: the server's own address as the viewer reaches it. None for a
/// game elsewhere, for a viewer on this machine too, and before the server is serving.
#[must_use]
pub fn host_game_for(pid: u32, viewer: IpAddr) -> Option<IpAddr> {
    host_game_for_with(player_on_machine(pid), PUBLIC.get().copied(), viewer, local_ip_towards)
}

/// [`host_game_for`], for a game on this machine or not (`on_machine`), the server's public
/// address once it's serving, and this machine's address towards another given by `towards`.
#[must_use]
pub fn host_game_for_with(on_machine: bool, public: Option<IpAddr>, viewer: IpAddr, towards: impl Fn(IpAddr) -> Option<IpAddr>) -> Option<IpAddr> {
    let viewer = viewer.to_canonical();
    if viewer.is_loopback() || viewer.is_unspecified() || !on_machine {
        return None;
    }
    // Whatever the server is set up as: a game on this machine is reached where this machine is.
    let at = server_for_with(public?, viewer, true, towards);
    (!at.is_loopback() && !at.is_unspecified()).then_some(at)
}

/// [`server_for`] with the server's public address, once it's serving (`fallback` before then,
/// and in tests).
#[must_use]
pub fn server_as_reached(client: IpAddr, fallback: IpAddr) -> IpAddr {
    server_for(PUBLIC.get().copied().unwrap_or(fallback), client, AS_REACHED.load(std::sync::atomic::Ordering::Relaxed))
}

/// Where players elsewhere see a client the server sees at `addr`, for a server whose public
/// address is `public`: the public address, with its port, when the client is on the server's
/// network; else where it's seen.
#[must_use]
pub fn seen_with(public: Option<IpAddr>, addr: SocketAddr) -> SocketAddr {
    match public {
        Some(public) if is_public(public) && on_own_network(addr.ip()) => SocketAddr::new(public, addr.port()),
        _ => addr,
    }
}

/// [`seen_with`] the server's public address, once it's serving.
#[must_use]
pub fn seen(addr: SocketAddr) -> SocketAddr {
    seen_with(PUBLIC.get().copied(), addr)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn public_addresses() {
        for public in ["203.0.114.7", "144.202.110.74", "2001:4860::1"] {
            assert!(is_public(ip(public)), "{public}");
        }
        for private in [
            "192.168.1.7",
            "10.0.0.1",
            "172.20.0.1",
            "100.92.170.101",
            "127.0.0.1",
            "169.254.1.1",
            "::1",
            "fd00::1",
            "fe80::1",
            "0.0.0.0",
        ] {
            assert!(!is_public(ip(private)), "{private}");
        }
        assert!(!is_public(ip("::ffff:192.168.1.7")), "an IPv4 address written as IPv6");
    }

    #[test]
    fn each_client_reaches_the_server_its_own_way() {
        let public = ip("203.0.114.7");
        assert_eq!(server_for(public, ip("198.51.100.20"), false), public, "from the internet");
        // From Tailscale: its address there (whatever it is here), not out through the internet.
        let vpn = server_for(public, ip("100.92.170.101"), false);
        assert!(vpn == public || !is_public(vpn), "{vpn}");
        assert_eq!(server_for(public, ip("127.0.0.1"), false), ip("127.0.0.1"), "from this machine");
        assert_eq!(server_for(public, ip("::ffff:127.0.0.1"), false), ip("127.0.0.1"));
        // From the network: this machine's address towards it (whatever it is here).
        let lan = server_for(public, ip("192.168.77.20"), false);
        assert!(lan == public || !is_public(lan), "{lan}");
        // As reached, a server set up on its LAN: its address on each network (a VPN's too).
        assert_eq!(server_for(ip("192.168.1.7"), ip("127.0.0.1"), true), ip("127.0.0.1"));
        let vpn = server_for(ip("192.168.1.7"), ip("100.92.170.101"), true);
        assert!(!is_public(vpn) && vpn != ip("100.92.170.101"), "{vpn}");
        assert_eq!(server_for(ip("192.168.1.7"), ip("198.51.100.20"), true), ip("192.168.1.7"), "from the internet: as set up");
        // On Radmin VPN with this machine (which has an address there): its address there.
        let radmin = |to: IpAddr| Some(if in_radmin_range(to) { ip("26.10.20.30") } else { ip("192.168.1.7") });
        assert_eq!(server_for_with(ip("192.168.1.7"), ip("26.99.1.2"), true, radmin), ip("26.10.20.30"));
        assert_eq!(server_for_with(public, ip("26.99.1.2"), false, radmin), ip("26.10.20.30"));
        // No Radmin here: 26.x is an address on the internet like any other.
        let none = |_: IpAddr| Some(ip("192.168.1.7"));
        assert_eq!(server_for_with(ip("192.168.1.7"), ip("26.99.1.2"), true, none), ip("192.168.1.7"));
        assert_eq!(server_for_with(public, ip("26.99.1.2"), false, none), public);
        assert!(radmin_peer_with(ip("26.99.1.2"), radmin));
        assert!(!radmin_peer_with(ip("26.99.1.2"), none));
        assert!(!radmin_peer_with(ip("198.51.100.20"), radmin), "not in the range");
        // A server set up on a LAN or VPN: there for everyone, as before.
        for configured in ["192.168.1.7", "100.92.170.101"] {
            assert_eq!(server_for(ip(configured), ip("127.0.0.1"), false), ip(configured));
            assert_eq!(server_for(ip(configured), ip("192.168.1.20"), false), ip(configured));
        }
    }

    #[test]
    fn players_on_its_network_are_seen_at_its_public_address() {
        let public = Some(ip("203.0.114.7"));
        let at = |s: &str| s.parse::<SocketAddr>().unwrap();
        assert_eq!(seen_with(public, at("192.168.1.20:2346")), at("203.0.114.7:2346"));
        assert_eq!(seen_with(public, at("127.0.0.1:3074")), at("203.0.114.7:3074"), "the host's own game");
        assert_eq!(seen_with(public, at("198.51.100.20:41000")), at("198.51.100.20:41000"), "elsewhere: as seen");
        assert_eq!(seen_with(public, at("100.92.170.101:2346")), at("100.92.170.101:2346"), "on Tailscale");
        assert_eq!(seen_with(Some(ip("192.168.1.7")), at("192.168.1.20:2346")), at("192.168.1.20:2346"), "a LAN server");
        assert_eq!(seen_with(None, at("192.168.1.20:2346")), at("192.168.1.20:2346"));
    }
}
