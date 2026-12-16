//! The address the game gives other players for itself: the one of the network adapter that
//! reaches the server, not a VPN's.
//!
//! To find its own address the game asks `gethostbyname` for its own computer's name and takes
//! the first address in the answer. Windows lists the addresses by its adapters' priority, and
//! VPNs for LAN play (Radmin VPN, Hamachi, ZeroTier) put theirs first, so the game announced an
//! address only that VPN's members reach (Radmin's 26.x). Hooking `gethostbyname` (in ws2_32
//! itself: the game imports it by ordinal), the client moves the address of the adapter Windows
//! would use to reach the server to the front, and the game announces that one, as it would on
//! a PC with no VPN. Nothing is dropped from the list. `peer_address` in `crosscom.toml` names
//! the address to put first instead.
//!
//! The host's own game reaches a server hosted on this PC at `127.0.0.1`, through no adapter:
//! for it, the adapter that reaches the internet goes first.
//!
//! An answer for any other name doesn't hold this PC's addresses, so it's left as it is.
//!
//! The game also opens its socket for other players on that one address alone, so players
//! reaching the PC another way never get through: with the network's address first, a friend
//! on the VPN is sent nowhere and never heard, and the other way round. The `bind` hook opens
//! that socket on every adapter instead (Windows then sends each packet from the adapter that
//! reaches its destination), so one game plays with its LAN, its VPN and the internet at once.
//! With `peer_address` set, the socket stays on that address alone, as the setting asks.
//!
//! A second game on one PC finds the game's port (2346) held by the first, and the game, which
//! ignores a socket it couldn't open, then plays with no peer-to-peer socket at all, while a
//! player joining the second reaches the first. So when the bind says the port is in use, the
//! `bind` hook opens the socket on the next free port of a small range instead (`FALLBACK_PORTS`),
//! and the port the game gives other players for itself is changed to it (`peer_port`): the game
//! reads that port from its network object (the one it bound), not from the socket.

use std::net::Ipv4Addr;

/// Where in `listed` the address to give first is, when it isn't first already: `chosen` (the
/// setting), else `towards` (the adapter that reaches the server).
#[must_use]
pub fn to_front(listed: &[Ipv4Addr], chosen: Option<Ipv4Addr>, towards: Option<Ipv4Addr>) -> Option<usize> {
    let want = chosen.filter(|c| listed.contains(c)).or(towards)?;
    listed.iter().position(|a| *a == want).filter(|&i| i > 0)
}

/// Whether `address` (a `SOCKADDR_IN`'s 16 bytes) names one of a PC's adapters and `port`: IPv4,
/// that port, and an address that isn't every adapter's (0.0.0.0) nor the PC itself (127.x).
#[must_use]
pub fn one_adapters(address: &[u8], port: u16) -> bool {
    const AF_INET: u16 = 2;
    address.len() >= 8 && u16::from_le_bytes([address[0], address[1]]) == AF_INET && u16::from_be_bytes([address[2], address[3]]) == port && address[4] != 0 && address[4] != 127
}

/// The ports the game's peer socket is opened on, in turn, when its own (2346) is held by another
/// game on this PC. Not 2347, which the game's connection to the server asks for.
pub const FALLBACK_PORTS: std::ops::RangeInclusive<u16> = 2348..=2355;

/// `WSAEADDRINUSE`: the port is held by another socket.
const IN_USE: u32 = 10048;

/// Whether a failure to open the peer socket on every adapter (`0.0.0.0`) is because its port is
/// held, so the next try is directly another port.
///
/// When the wildcard port is held, binding the one adapter the game asked for beside the holder
/// succeeds on Windows (without `SO_EXCLUSIVEADDRUSE`) and takes the packets meant for the
/// wildcard socket: the second game would hijack the first's peer traffic. So an address in use
/// goes straight to [`FALLBACK_PORTS`], and the game's asked address is only a last resort.
#[must_use]
pub fn held_port_goes_to_another_port(error: u32) -> bool {
    error == IN_USE
}

/// `address` (a `SOCKADDR_IN`) for `port`.
#[must_use]
pub fn with_port(address: &[u8; 16], port: u16) -> [u8; 16] {
    let mut changed = *address;
    changed[2..4].copy_from_slice(&port.to_be_bytes());
    changed
}

/// Where, in the 0x30 bytes of the game's network object from its address block (the object's
/// +0x50, whose port is at +6), the port is kept as the game reads it: the block's own, and the
/// two copies the object's constructor makes (+0x60 and +0x62 of the object). The offsets within
/// the block of those holding `asked`, or none when the block isn't as expected (its own port
/// isn't `asked`): then nothing is changed.
#[must_use]
pub fn ports_to_follow(block: &[u8], asked: u16) -> Vec<usize> {
    const OWN: usize = 6;
    const COPIES: [usize; 2] = [0x10, 0x12];
    let at = |o: usize| block.get(o..o + 2).map(|b| u16::from_le_bytes([b[0], b[1]]));
    if at(OWN) != Some(asked) {
        return Vec::new();
    }
    std::iter::once(OWN).chain(COPIES.into_iter().filter(|&o| at(o) == Some(asked))).collect()
}

#[cfg(windows)]
pub(crate) use hook::install;

#[cfg(windows)]
mod hook {
    use std::ffi::c_char;
    use std::net::Ipv4Addr;
    use std::net::ToSocketAddrs;
    use std::sync::Mutex;
    use std::sync::OnceLock;

    use log::error;
    use log::info;
    use log::warn;
    use retour::static_detour;
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::Foundation::SetLastError;
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleA;
    use windows_sys::Win32::System::LibraryLoader::GetProcAddress;

    /// ws2_32's `HOSTENT` (32-bit): an IPv4 answer has `h_addrtype` 2 and `h_length` 4, and
    /// `h_addr_list` points to the addresses, a null pointer after the last.
    #[repr(C)]
    struct HostEnt {
        _h_name: *mut c_char,
        _h_aliases: *mut *mut c_char,
        h_addrtype: i16,
        h_length: i16,
        h_addr_list: *mut *mut u8,
    }

    const AF_INET: i16 = 2;
    /// The most addresses looked at in one answer.
    const MAX_ADDRESSES: usize = 32;
    /// An address on the internet, for which adapter Windows would use when the server's
    /// address isn't known yet (no packet is sent to it).
    const INTERNET: Ipv4Addr = Ipv4Addr::new(1, 1, 1, 1);

    type GetHostByNameFn = unsafe extern "system" fn(*const c_char) -> *mut HostEnt;

    type BindFn = unsafe extern "system" fn(usize, *const u8, i32) -> i32;

    static_detour! {
        static GetHostByName: unsafe extern "system" fn(*const c_char) -> *mut HostEnt;
        static Bind: unsafe extern "system" fn(usize, *const u8, i32) -> i32;
    }

    /// `sizeof(SOCKADDR_IN)`.
    const SOCKADDR_IN: usize = 16;
    /// Whether the socket's one address has been said.
    static BOUND_SAID: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

    static CHOSEN: OnceLock<Option<Ipv4Addr>> = OnceLock::new();
    static SERVER: OnceLock<Ipv4Addr> = OnceLock::new();
    /// The answer last logged (its addresses, as the game gets them), so each is said once.
    static SAID: Mutex<Vec<Ipv4Addr>> = Mutex::new(Vec::new());

    /// Hooks ws2_32's `gethostbyname`, and looks the server's address up (on a thread of its own).
    pub(crate) fn install(server: Option<&str>, chosen: Option<Ipv4Addr>) {
        let _ = CHOSEN.set(chosen);
        let target = unsafe {
            let module = GetModuleHandleA(c"ws2_32.dll".as_ptr().cast());
            if module.is_null() {
                error!("ws2_32.dll isn't loaded; the game's own address can't be chosen");
                return;
            }
            let Some(proc) = GetProcAddress(module, c"gethostbyname".as_ptr().cast()) else {
                error!("ws2_32.dll has no gethostbyname; the game's own address can't be chosen");
                return;
            };
            std::mem::transmute::<unsafe extern "system" fn() -> isize, GetHostByNameFn>(proc)
        };
        if let Err(e) = unsafe { GetHostByName.initialize(target, lookup).and_then(|hook| hook.enable()) } {
            error!("Couldn't hook gethostbyname; the game's own address can't be chosen: {e}");
            return;
        }
        if let Some(chosen) = chosen {
            info!("The game gives other players {chosen} as its address when it has it (peer_address)");
        }
        // The socket for other players: on every adapter (unless the player chose one), and on
        // another port if the game's is held by another game on this PC.
        let bind = unsafe { GetProcAddress(module_of_ws2_32(), c"bind".as_ptr().cast()) };
        match bind {
            Some(proc) => {
                let target = unsafe { std::mem::transmute::<unsafe extern "system" fn() -> isize, BindFn>(proc) };
                if let Err(e) = unsafe { Bind.initialize(target, bind_every_adapter).and_then(|hook| hook.enable()) } {
                    error!("Couldn't hook bind; the game's socket for other players stays on one adapter, and on the game's own port: {e}");
                }
            }
            None => error!("ws2_32.dll has no bind; the game's socket for other players stays on one adapter, and on the game's own port"),
        }
        if let Some(server) = server.map(|s| crosscom_client_common::http::address(s).0) {
            let _ = std::thread::Builder::new().name("crosscom-server-address".into()).spawn(move || {
                let found = (server.as_str(), 0).to_socket_addrs().ok().and_then(|mut a| {
                    a.find_map(|a| match a {
                        std::net::SocketAddr::V4(a) => Some(*a.ip()),
                        std::net::SocketAddr::V6(_) => None,
                    })
                });
                if let Some(ip) = found {
                    let _ = SERVER.set(ip);
                }
            });
        }
    }

    fn module_of_ws2_32() -> windows_sys::Win32::Foundation::HMODULE {
        unsafe { GetModuleHandleA(c"ws2_32.dll".as_ptr().cast()) }
    }

    /// The game's `bind`: its socket for other players (UDP, the game's peer-to-peer port) asked
    /// for on one of this PC's addresses is opened on all of them (unless `peer_address` is set),
    /// and on another port if the game's is in use. Any other bind goes as asked.
    fn bind_every_adapter(socket: usize, name: *const u8, len: i32) -> i32 {
        let asked = usize::try_from(len)
            .ok()
            .filter(|l| *l >= SOCKADDR_IN && !name.is_null())
            .and_then(|_| crate::memory::read(name as usize, SOCKADDR_IN));
        let Some(mut address) = asked
            .filter(|a| super::one_adapters(a, crosscom_client_net::keep::GAME_PEER_PORT))
            .and_then(|a| <[u8; SOCKADDR_IN]>::try_from(a).ok())
        else {
            return unsafe { Bind.call(socket, name, len) };
        };
        let ip = Ipv4Addr::new(address[4], address[5], address[6], address[7]);
        let widen = CHOSEN.get().copied().flatten().is_none();
        let mut result;
        if widen {
            // The address the game asked for is one adapter's: ask for every adapter instead.
            address[4..8].fill(0);
            result = unsafe { Bind.call(socket, address.as_ptr(), SOCKADDR_IN as i32) };
            if result == 0 {
                if !BOUND_SAID.swap(true, std::sync::atomic::Ordering::Relaxed) {
                    let error = unsafe { GetLastError() };
                    info!("The game's socket for other players: opened on every adapter (the game asked for {ip} alone), so players on this PC's network, a VPN and the internet all reach it");
                    unsafe { SetLastError(error) };
                }
                return result;
            }
            let error = unsafe { GetLastError() };
            if super::held_port_goes_to_another_port(error) {
                // The port is held, likely by another game on this PC. Don't bind the one adapter
                // the game asked for: on Windows that succeeds beside the wildcard socket and
                // takes the unicast packets meant for it. Another port of the range first, the
                // game's own address only if every one is taken.
                if let Some(done) = another_port(socket, &address, ip) {
                    return done;
                }
                unsafe { SetLastError(error) };
                return unsafe { Bind.call(socket, name, len) };
            }
            // As the game asked, if every adapter isn't to be had for another reason.
            warn!("The game's socket for other players couldn't be opened on every adapter (error {error}): on {ip} alone, as the game asked");
            result = unsafe { Bind.call(socket, name, len) };
        } else {
            result = unsafe { Bind.call(socket, name, len) };
        }
        if result == 0 {
            return result;
        }
        let error = unsafe { GetLastError() };
        if error != super::IN_USE {
            return result;
        }
        // The game's port is held: by another game on this PC, most likely. The game ignores a
        // socket that wasn't opened, so a second game would play with no peer socket at all, and
        // a player joining it would reach the first.
        match another_port(socket, &address, ip) {
            Some(done) => done,
            None => {
                unsafe { SetLastError(error) };
                result
            }
        }
    }

    /// Opens the socket on the first free port of `FALLBACK_PORTS` (`address` for the game's
    /// own port), and has the game give other players that one; `None` if it can't (the game's
    /// own failure then stands, as it was).
    fn another_port(socket: usize, address: &[u8; 16], ip: Ipv4Addr) -> Option<i32> {
        #[cfg(target_arch = "x86")]
        {
            let game_port = crosscom_client_net::keep::GAME_PEER_PORT;
            // Whether the port the game gives out can be changed, before any is taken.
            if let Err(e) = crate::peer_port::check(game_port) {
                warn!("The game's port {game_port} is in use (another game on this PC?), and can't be moved to another ({e}): the game's socket for other players isn't opened");
                return None;
            }
            for port in super::FALLBACK_PORTS {
                let tried = super::with_port(address, port);
                if unsafe { Bind.call(socket, tried.as_ptr(), SOCKADDR_IN as i32) } != 0 {
                    continue;
                }
                return match crate::peer_port::follow(game_port, port) {
                    Ok(fields) => {
                        crosscom_client_net::keep::set_peer_port(port);
                        unsafe { SetLastError(0) };
                        info!("The game's port {game_port} is in use (another game on this PC?): its socket for other players is on port {port} instead, which it now gives other players ({fields} fields of its network object changed; {ip})");
                        Some(0)
                    }
                    Err(e) => {
                        // Bound, but the game would still give out its own port: not left so; the
                        // game closes a socket whose bind failed.
                        warn!("The game's socket for other players was opened on port {port}, but the port it gives other players couldn't be changed ({e}): not used");
                        None
                    }
                };
            }
            warn!(
                "The game's port {game_port} is in use (another game on this PC?) and so are ports {} to {}: the game's socket for other players isn't opened",
                super::FALLBACK_PORTS.start(),
                super::FALLBACK_PORTS.end()
            );
            None
        }
        #[cfg(not(target_arch = "x86"))]
        {
            let _ = (socket, address, ip);
            None
        }
    }

    /// The game's lookup: the answer, with the address to give first moved to the front.
    fn lookup(name: *const c_char) -> *mut HostEnt {
        let answer = unsafe { GetHostByName.call(name) };
        if answer.is_null() {
            return answer;
        }
        // The game reads WSAGetLastError after the call: what this does mustn't change it.
        let error = unsafe { GetLastError() };
        // SAFETY: ws2_32's answer for this thread, valid until its next call on this thread.
        unsafe { reorder(answer) };
        unsafe { SetLastError(error) };
        answer
    }

    unsafe fn reorder(answer: *mut HostEnt) {
        let entry = unsafe { &*answer };
        if entry.h_addrtype != AF_INET || entry.h_length != 4 || entry.h_addr_list.is_null() {
            return;
        }
        let mut pointers = Vec::new();
        while pointers.len() < MAX_ADDRESSES {
            let p = unsafe { *entry.h_addr_list.add(pointers.len()) };
            if p.is_null() {
                break;
            }
            pointers.push(p);
        }
        if pointers.len() < 2 {
            return;
        }
        let listed: Vec<Ipv4Addr> = pointers.iter().map(|&p| unsafe { Ipv4Addr::new(*p, *p.add(1), *p.add(2), *p.add(3)) }).collect();
        let chosen = CHOSEN.get().copied().flatten();
        // A server on this PC itself (hosted from the launcher) is reached through no adapter:
        // the one towards the internet, which the PC's own network is on.
        let server = SERVER.get().copied().filter(|s| !s.is_loopback()).unwrap_or(INTERNET);
        let towards = crosscom_client_net::portmap::local_ip_towards(server);
        // This PC's own addresses only: any other name's answer doesn't hold the adapter.
        let own = towards.is_some_and(|t| listed.contains(&t)) || chosen.is_some_and(|c| listed.contains(&c));
        if !own {
            return;
        }
        let moved = super::to_front(&listed, chosen, towards);
        if let Some(i) = moved {
            // Only the pointers move: each still points to its own address, in ws2_32's buffer.
            let p = pointers.remove(i);
            pointers.insert(0, p);
            for (k, p) in pointers.iter().enumerate() {
                unsafe { *entry.h_addr_list.add(k) = *p };
            }
        }
        // Said once for each list Windows gives, moved or not: which address other players get
        // is the first thing to know about a join that fails.
        let mut said = SAID.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if *said != listed {
            let all = listed.iter().map(Ipv4Addr::to_string).collect::<Vec<_>>().join(", ");
            match moved {
                Some(i) => {
                    let why = if chosen == Some(listed[i]) {
                        "peer_address"
                    } else {
                        "the adapter that reaches the server"
                    };
                    info!("The game's own address: {} first ({why}); Windows listed {all}", listed[i]);
                }
                None => info!("The game's own address: {} (first as Windows listed them: {all})", listed[0]),
            }
            if chosen.is_some_and(|c| !listed.contains(&c)) {
                warn!("peer_address isn't one of this PC's addresses; the adapter that reaches the server goes first instead");
            }
            *said = listed;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_peer_socket_on_one_adapter_is_told_apart() {
        let sockaddr = |ip: [u8; 4], port: u16| {
            let mut a = [0u8; 16];
            a[0] = 2;
            a[2..4].copy_from_slice(&port.to_be_bytes());
            a[4..8].copy_from_slice(&ip);
            a
        };
        assert!(one_adapters(&sockaddr([192, 168, 1, 207], 2346), 2346));
        assert!(one_adapters(&sockaddr([26, 137, 172, 62], 2346), 2346));
        assert!(!one_adapters(&sockaddr([0, 0, 0, 0], 2346), 2346), "every adapter already");
        assert!(!one_adapters(&sockaddr([127, 0, 0, 1], 2346), 2346), "this PC itself");
        assert!(!one_adapters(&sockaddr([192, 168, 1, 207], 2347), 2346), "its connection to the server");
        let mut v6 = sockaddr([192, 168, 1, 207], 2346);
        v6[0] = 23;
        assert!(!one_adapters(&v6, 2346), "not IPv4");
    }

    #[test]
    fn a_wildcard_bind_whose_port_is_held_goes_straight_to_another_port() {
        // Windows would let the specific-address fallback succeed beside the wildcard socket and
        // steal its traffic; only an error other than the port being held falls back to it.
        assert!(held_port_goes_to_another_port(10048), "WSAEADDRINUSE");
        assert!(!held_port_goes_to_another_port(10049), "WSAEADDRNOTAVAIL");
        assert!(!held_port_goes_to_another_port(10022), "WSAEINVAL");
        assert!(!held_port_goes_to_another_port(0));
    }

    #[test]
    fn the_next_port_goes_into_the_address() {
        let mut a = [0u8; 16];
        a[0] = 2;
        a[2..4].copy_from_slice(&2346u16.to_be_bytes());
        a[4..8].copy_from_slice(&[192, 168, 1, 5]);
        let b = with_port(&a, 2348);
        assert_eq!(u16::from_be_bytes([b[2], b[3]]), 2348);
        assert_eq!(&b[4..8], &[192, 168, 1, 5], "the rest as it was");
        assert!(
            !FALLBACK_PORTS.contains(&2346) && !FALLBACK_PORTS.contains(&2347),
            "not the game's own, nor its connection to the server's"
        );
        assert!(FALLBACK_PORTS.count() >= 4, "room for a few games");
    }

    #[test]
    fn the_announced_port_is_changed_only_where_the_game_keeps_it() {
        // The 0x30 bytes from the address block: the port at +6, and the object's copies at +0x10, +0x12.
        let block = |own: u16, a: u16, b: u16| {
            let mut x = vec![0u8; 0x30];
            x[6..8].copy_from_slice(&own.to_le_bytes());
            x[0x10..0x12].copy_from_slice(&a.to_le_bytes());
            x[0x12..0x14].copy_from_slice(&b.to_le_bytes());
            x
        };
        assert_eq!(ports_to_follow(&block(2346, 2346, 2346), 2346), vec![6, 0x10, 0x12]);
        assert_eq!(ports_to_follow(&block(2346, 0, 2346), 2346), vec![6, 0x12], "only a copy that holds the port");
        assert_eq!(
            ports_to_follow(&block(2400, 2346, 2346), 2346),
            Vec::<usize>::new(),
            "its own port isn't the one asked: not the block it was thought"
        );
        assert_eq!(ports_to_follow(&[0; 4], 2346), Vec::<usize>::new(), "too short");
    }

    fn ip(s: &str) -> Ipv4Addr {
        s.parse().unwrap()
    }

    #[test]
    fn the_adapter_that_reaches_the_server_goes_first() {
        let radmin = [ip("26.137.172.62"), ip("192.168.1.207")];
        assert_eq!(to_front(&radmin, None, Some(ip("192.168.1.207"))), Some(1));
        assert_eq!(to_front(&radmin, None, Some(ip("26.137.172.62"))), None, "first already");
        assert_eq!(to_front(&radmin, None, None), None, "not known: as Windows listed them");
    }

    #[test]
    fn the_setting_wins_when_it_is_one_of_the_addresses() {
        let three = [ip("26.1.2.3"), ip("192.168.1.5"), ip("10.0.0.7")];
        assert_eq!(to_front(&three, Some(ip("10.0.0.7")), Some(ip("192.168.1.5"))), Some(2));
        assert_eq!(to_front(&three, Some(ip("172.16.0.1")), Some(ip("192.168.1.5"))), Some(1), "not this PC's");
    }

    #[test]
    fn another_names_answer_is_left_alone() {
        // The server's addresses, say: this PC's adapter isn't among them.
        let server = [ip("2.28.137.33"), ip("2.28.137.34")];
        assert_eq!(to_front(&server, None, Some(ip("192.168.1.207"))), None);
    }
}
