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
        // The socket for other players, on every adapter (unless the player chose one).
        if chosen.is_none() {
            let bind = unsafe { GetProcAddress(module_of_ws2_32(), c"bind".as_ptr().cast()) };
            match bind {
                Some(proc) => {
                    let target = unsafe { std::mem::transmute::<unsafe extern "system" fn() -> isize, BindFn>(proc) };
                    if let Err(e) = unsafe { Bind.initialize(target, bind_every_adapter).and_then(|hook| hook.enable()) } {
                        error!("Couldn't hook bind; the game's socket for other players stays on one adapter: {e}");
                    }
                }
                None => error!("ws2_32.dll has no bind; the game's socket for other players stays on one adapter"),
            }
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
    /// for on one of this PC's addresses is opened on all of them. Any other bind goes as asked.
    fn bind_every_adapter(socket: usize, name: *const u8, len: i32) -> i32 {
        let asked = usize::try_from(len)
            .ok()
            .filter(|l| *l >= SOCKADDR_IN && !name.is_null())
            .and_then(|_| crate::memory::read(name as usize, SOCKADDR_IN));
        let Some(mut address) = asked.filter(|a| super::one_adapters(a, crosscom_client_net::keep::GAME_PEER_PORT)) else {
            return unsafe { Bind.call(socket, name, len) };
        };
        let ip = Ipv4Addr::new(address[4], address[5], address[6], address[7]);
        address[4..8].fill(0);
        let result = unsafe { Bind.call(socket, address.as_ptr(), SOCKADDR_IN as i32) };
        if result != 0 {
            // As the game asked, if every adapter isn't to be had.
            let error = unsafe { GetLastError() };
            warn!("The game's socket for other players couldn't be opened on every adapter (error {error}): on {ip} alone, as the game asked");
            return unsafe { Bind.call(socket, name, len) };
        }
        if !BOUND_SAID.swap(true, std::sync::atomic::Ordering::Relaxed) {
            let error = unsafe { GetLastError() };
            info!("The game's socket for other players: opened on every adapter (the game asked for {ip} alone), so players on this PC's network, a VPN and the internet all reach it");
            unsafe { SetLastError(error) };
        }
        result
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
