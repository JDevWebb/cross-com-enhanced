//! The addresses the game dials for another player when a match loads.
//!
//! The elected station of a match announces its addresses to the others (a message of URL texts:
//! its network's and its public or home-relay one) and each other game dials them; a dial that
//! nothing answers within 5 s ends the match. For a player the pair reaches through a relay,
//! neither address is necessarily the relay's route to it. So when the server names the route to
//! the player whose connection ID is in the message, the message is rewritten as the game
//! receives it (see `route_text`): the game then dials the address it already talks to the
//! player at, as it does when the pair's two games are on one relay node.
//!
//! Only on a known game build, checked by its bytes: otherwise the game is left as it is.

use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use log::info;
use log::warn;
use retour::RawDetour;

/// Where the hook goes on to: the function as it was.
static ON: AtomicUsize = AtomicUsize::new(0);

/// The receive of the address list, in the two game builds (`DX11`, `DX9`), and the bytes each
/// starts with (`??` for the bytes the linker filled in); the hook is only made where its bytes
/// are found, once. The function takes the session manager in ECX and one argument on the stack:
/// a holder whose first word points at the message.
const RECEIVE: [(usize, &str); 2] = [
    (
        0x00a5_7190,
        "6a ff 68 ?? ?? ?? ?? 64 a1 00 00 00 00 50 81 ec 88 00 00 00 53 55 56 57 a1 ?? ?? ?? ?? 33 c4 50 8d 84 24 9c 00 00 00 64 a3 00 00 00 00 8b d9 8b 83 a4 19 00 00",
    ),
    (
        0x0076_55d0,
        "6a ff 68 ?? ?? ?? ?? 64 a1 00 00 00 00 50 81 ec 84 00 00 00 53 55 56 57 a1 ?? ?? ?? ?? 33 c4 50 8d 84 24 98 00 00 00 64 a3 00 00 00 00 8b e9 89 6c 24 18 8b 85 a4 19 00 00",
    ),
];

/// How long the game is held, when its peers' addresses come in, for the server's relay routes
/// (the server is asked again at once when the table it has is stale).
const WAIT: std::time::Duration = std::time::Duration::from_secs(4);

/// How much of the message is read: the message is at most 4 + 0x104 bytes, and a byte after.
const READ: usize = 0x110;

/// The hook's stub: saves every register, lets `substitute` see the call, puts them back and goes
/// on to the function as it was.
#[unsafe(naked)]
unsafe extern "C" fn stub() {
    core::arch::naked_asm!(
        "pushad",
        "pushfd",
        "mov edx, esp",
        "push edx",
        "call {substitute}",
        "add esp, 4",
        "popfd",
        "popad",
        "jmp dword ptr [{on}]",
        substitute = sym substitute,
        on = sym ON,
    );
}

/// The call: `frame` is what the stub saved (flags, EDI, ESI, EBP, ESP, EBX, EDX, ECX, EAX), then
/// the return address and the holder of the message.
extern "C" fn substitute(frame: *const u32) {
    // SAFETY: the stub's frame, 11 words.
    let holder = unsafe { frame.add(10).read() } as usize;
    let Some(message) = crate::memory::peek_u32(holder).map(|p| p as usize).filter(|&p| p != 0) else {
        return;
    };
    let mut bytes = vec![0u8; READ];
    if !crate::memory::read_into(message, &mut bytes) {
        return;
    }
    let Some(done) = crate::route_text::rewrite(&bytes, |id| crosscom_client_net::keep::route_when_fresh(id, WAIT)) else {
        return;
    };
    if crate::memory::write(message + 3, &done.patch) {
        info!(
            "Peer {}: the game dials the relay route when the match loads, not the addresses it announced ({})",
            done.rvcid, done.was
        );
    } else {
        warn!("Peer {}: the address list couldn't be changed", done.rvcid);
    }
}

/// Whether the bytes at `at` are the ones of `pattern`.
fn found(at: usize, pattern: &str) -> bool {
    let want: Vec<Option<u8>> = pattern.split(' ').map(|b| u8::from_str_radix(b, 16).ok()).collect();
    crate::memory::read(at, want.len()).is_some_and(|have| want.iter().zip(&have).all(|(w, h)| w.is_none_or(|w| w == *h)))
}

/// Hooks the receive (once, for the whole run: the exe isn't unloaded). False if the game isn't
/// a known build, or it couldn't be.
pub(crate) fn install() -> bool {
    static DONE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *DONE.get_or_init(|| {
        let Some(delta) = crate::memory::exe_base_delta() else {
            return false;
        };
        let Some(at) = RECEIVE.iter().map(|(at, pattern)| (at.wrapping_add(delta), pattern)).find(|(at, p)| found(*at, p)).map(|(at, _)| at) else {
            warn!("The game's address-list code isn't a known build: its peers are dialled at the addresses they announce");
            return false;
        };
        // SAFETY: a function's start, found by its bytes.
        let hook = match unsafe { RawDetour::new(at as *const (), stub as *const ()) } {
            Ok(hook) => hook,
            Err(e) => {
                warn!("The game's address-list code can't be hooked: {e}");
                return false;
            }
        };
        ON.store(std::ptr::from_ref(hook.trampoline()) as usize, Ordering::Relaxed);
        if let Err(e) = unsafe { hook.enable() } {
            warn!("The game's address-list code can't be hooked: {e}");
            return false;
        }
        std::mem::forget(hook);
        info!("The game's dial at match load is steered to the relay route for relayed peers");
        true
    })
}

