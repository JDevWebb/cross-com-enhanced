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
//! An answer for any other name doesn't hold this PC's addresses, so it's left as it is.

use std::net::Ipv4Addr;

/// Where in `listed` the address to give first is, when it isn't first already: `chosen` (the
/// setting), else `towards` (the adapter that reaches the server).
#[must_use]
pub fn to_front(listed: &[Ipv4Addr], chosen: Option<Ipv4Addr>, towards: Option<Ipv4Addr>) -> Option<usize> {
    let want = chosen.filter(|c| listed.contains(c)).or(towards)?;
    listed.iter().position(|a| *a == want).filter(|&i| i > 0)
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

    static_detour! {
        static GetHostByName: unsafe extern "system" fn(*const c_char) -> *mut HostEnt;
    }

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
        let towards = crosscom_client_net::portmap::local_ip_towards(SERVER.get().copied().unwrap_or(INTERNET));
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
