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
//! A second hook, at the dial, covers what the first cannot: between the list coming in and the
//! match loading (tens of seconds) the server can name a route it did not have, or move the pair to
//! another relay node. When the game dials, on a station that is not the session server, and the
//! route now is not the one the list holds, the list is handed to the game's receive again with the
//! new route, so it dials that one.
//!
//! Only on a known game build, checked by its bytes: otherwise the game is left as it is.

use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::sync::Mutex;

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

/// The dial, in the two game builds: its bytes, and the address in the receive that calls it (a
/// dial from there is the receive's own, and is left alone).
const DIAL: [(usize, &str, usize); 2] = [
    (
        0x00a5_7780,
        "55 8b ec 83 e4 f8 6a ff 68 ?? ?? ?? ?? 64 a1 00 00 00 00 50 81 ec cc 00 00 00 53 55 56 57 a1 ?? ?? ?? ?? 33 c4 50 8d 84 24 e0 00 00 00 64 a3 00 00 00 00 8b e9 33 db 38 9d fe 19 00 00 0f 84",
        0x00a5_72f9,
    ),
    (
        0x0076_51d0,
        "6a ff 68 ?? ?? ?? ?? 64 a1 00 00 00 00 50 81 ec c4 00 00 00 56 a1 ?? ?? ?? ?? 33 c4 50 8d 84 24 cc 00 00 00 64 a3 00 00 00 00 8b f1 80 be fe 19 00 00 00",
        0x0076_572c,
    ),
];

/// Where the hook of the dial goes on to: the function as it was.
static ON_DIAL: AtomicUsize = AtomicUsize::new(0);

/// Where the receive calls the dial from, in the build that is running.
static FROM_RECEIVE: AtomicUsize = AtomicUsize::new(0);

/// The address list the game last received, as the game holds it (rewritten, if it was), and the
/// station index byte it came with.
static SEEN: Mutex<Option<(Vec<u8>, u8)>> = Mutex::new(None);

/// How long the game is held, when its peers' addresses come in, for the server's relay routes
/// (the server is asked again at once when the table it has is stale).
const WAIT: std::time::Duration = std::time::Duration::from_secs(4);

/// How long the game is held at the dial itself: the table is polled all along, so it is only stale
/// then when the server isn't answering, and waiting longer than this would only hold the game.
const DIAL_WAIT: std::time::Duration = std::time::Duration::from_millis(1000);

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
    // A list that can't be read is no list: the dial must not re-feed an earlier one.
    if let Ok(mut seen) = SEEN.lock() {
        *seen = None;
    }
    let mut bytes = vec![0u8; READ];
    if !crate::memory::read_into(message, &mut bytes) {
        return;
    }
    if let Some(done) = crate::route_text::rewrite(&bytes, |id| crosscom_client_net::keep::route_when_fresh(id, WAIT)) {
        if crate::memory::write(message + 3, &done.patch) {
            info!(
                "Peer {}: the game dials the relay route when the match loads, not the addresses it announced ({})",
                done.rvcid, done.was
            );
            bytes[3..3 + done.patch.len()].copy_from_slice(&done.patch);
        } else {
            warn!("Peer {}: the address list couldn't be changed", done.rvcid);
        }
    }
    if crate::route_text::identify(&bytes).is_some() {
        let index = crate::memory::read(holder + 4, 1).map_or(0, |b| b[0]);
        if let Ok(mut seen) = SEEN.lock() {
            *seen = Some((bytes, index));
        }
    }
}

/// The hook of the dial's stub: like `stub`, for `refeed`.
#[unsafe(naked)]
unsafe extern "C" fn dial_stub() {
    core::arch::naked_asm!(
        "pushad",
        "pushfd",
        "mov edx, esp",
        "push edx",
        "call {refeed}",
        "add esp, 4",
        "popfd",
        "popad",
        "jmp dword ptr [{on}]",
        refeed = sym refeed,
        on = sym ON_DIAL,
    );
}

/// The game is about to dial the list it holds. If this station isn't the session server, the list
/// came in whole and has a relay route now other than the one it holds, the game receives it again
/// with the route.
extern "C" fn refeed(frame: *const u32) {
    // SAFETY: the stub's frame: flags, EDI, ESI, EBP, ESP, EBX, EDX, ECX (the session manager), EAX, the return address.
    let (ses, from) = unsafe { (frame.add(7).read() as usize, frame.add(9).read() as usize) };
    if from == FROM_RECEIVE.load(Ordering::Relaxed) {
        return;
    }
    let flag = |at: usize| crate::memory::read(ses + at, 1).map(|b| b[0]);
    if flag(0x19fe) != Some(1) || flag(0x19fd) != Some(0) {
        return;
    }
    // The session server's receive forwards the list on, so it isn't repeated there.
    match crate::memory::peek_u32(ses + 0x19a4) {
        None => return,
        Some(0) => {}
        Some(server) => {
            if crate::memory::read(server as usize + 0x3504, 1).is_none_or(|b| b[0] == 0) {
                return;
            }
        }
    }
    let Some((bytes, index)) = SEEN.lock().ok().and_then(|mut seen| seen.take()) else {
        return;
    };
    let Some((id, count)) = crate::route_text::identify(&bytes) else {
        return;
    };
    let live = (crate::memory::peek_u32(ses + 0x1a00), crate::memory::peek_u32(ses + 0x1a1c));
    if live != (Some(id), Some(u32::from(count))) {
        info!("Peer {id}: the game's address list isn't the last one it was sent ({live:?}), left as it is");
        return;
    }
    let Some(done) = crate::route_text::rewrite(&bytes, |id| crosscom_client_net::keep::route_when_fresh(id, DIAL_WAIT)) else {
        return;
    };
    let mut copy = bytes;
    copy[3..3 + done.patch.len()].copy_from_slice(&done.patch);
    let holder: [u32; 2] = [copy.as_ptr() as u32, u32::from(index)];
    let receive = ON.load(Ordering::Relaxed);
    if receive == 0 {
        return;
    }
    // SAFETY: the game's receive (its own code, entered past our hook), as the game calls it: the
    // session manager in ECX, the holder on the stack, which the function pops. `copy` and `holder`
    // outlive the call, and the game copies the texts.
    unsafe {
        core::arch::asm!(
            "push {holder}",
            "call {receive}",
            holder = in(reg) holder.as_ptr(),
            receive = in(reg) receive,
            inout("ecx") ses => _,
            clobber_abi("C"),
        );
    }
    info!(
        "Peer {}: the game dials the relay route {} that the server now names, not the one it was sent ({})",
        done.rvcid, done.route, done.was
    );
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
        let Some(at) = RECEIVE
            .iter()
            .map(|(at, pattern)| (at.wrapping_add(delta), pattern))
            .find(|(at, p)| found(*at, p))
            .map(|(at, _)| at)
        else {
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
        install_dial(delta);
        true
    })
}

/// Hooks the dial, in the build whose bytes are found.
fn install_dial(delta: usize) {
    let Some((at, from)) = DIAL
        .iter()
        .map(|(at, pattern, from)| (at.wrapping_add(delta), pattern, from.wrapping_add(delta)))
        .find(|(at, p, _)| found(*at, p))
        .map(|(at, _, from)| (at, from))
    else {
        warn!("The game's dial code isn't a known build: a list's route is only chosen when it comes in");
        return;
    };
    // SAFETY: a function's start, found by its bytes.
    let hook = match unsafe { RawDetour::new(at as *const (), dial_stub as *const ()) } {
        Ok(hook) => hook,
        Err(e) => {
            warn!("The game's dial code can't be hooked: {e}");
            return;
        }
    };
    ON_DIAL.store(std::ptr::from_ref(hook.trampoline()) as usize, Ordering::Relaxed);
    FROM_RECEIVE.store(from, Ordering::Relaxed);
    if let Err(e) = unsafe { hook.enable() } {
        warn!("The game's dial code can't be hooked: {e}");
        return;
    }
    std::mem::forget(hook);
    info!("The game's dial is watched for a route that changed since its list came in");
}
