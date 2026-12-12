//! The port the game gives other players for its peer-to-peer socket (`host_address`: a second game
//! on one PC opens its socket on another port).
//!
//! The game opens that socket in one function, given its network object and the object's address
//! block (the object's +0x50: the address and, at +6, the port). The port the game then tells the
//! server and other players is read from that same block, not asked of the socket. So when the
//! `bind` hook has to use another port, this changes the block's port (and the two copies of it the
//! object keeps) to the one the socket is on. The function's call is noted as it's made (the
//! block's address), nothing else is changed; the exe is never unloaded, so the hook is made once.

use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use retour::RawDetour;

/// The block of the game's network object that was last given to the function that opens its peer
/// socket (0 until it has been).
static BLOCK: AtomicUsize = AtomicUsize::new(0);
/// Where the hook goes on to: the function as it was.
static OPEN_ON: AtomicUsize = AtomicUsize::new(0);
/// The bytes of the block looked at: its address and port, and the object's copies of the port.
const BLOCK_LEN: usize = 0x30;

/// A call of the function: the block is its second argument on the stack (`frame`: flags, EDI,
/// ESI, EBP, ESP, EBX, EDX, ECX, EAX, the return address, then the arguments).
extern "C" fn record(frame: *const u32) {
    // SAFETY: the stub's frame holds the registers and at least two arguments.
    let block = unsafe { frame.add(11).read() };
    BLOCK.store(block as usize, Ordering::Relaxed);
}

#[unsafe(naked)]
unsafe extern "C" fn open_stub() {
    core::arch::naked_asm!(
        "pushad",
        "pushfd",
        "mov edx, esp",
        "push edx",
        "call {record}",
        "add esp, 4",
        "popfd",
        "popad",
        "jmp dword ptr [{on}]",
        record = sym record,
        on = sym OPEN_ON,
    );
}

/// Hooks the function that opens the peer socket, at `at`.
pub(crate) fn hook(at: usize) -> Result<(), String> {
    // SAFETY: `at` is where a pattern found that function's start, exactly once.
    let detour = unsafe { RawDetour::new(at as *const (), open_stub as *const ()) }.map_err(|e| e.to_string())?;
    OPEN_ON.store(std::ptr::from_ref(detour.trampoline()) as usize, Ordering::Relaxed);
    unsafe { detour.enable() }.map_err(|e| e.to_string())?;
    std::mem::forget(detour);
    Ok(())
}

/// The block's bytes, if it has been given and holds `port`, the port the game opens its socket on.
fn block(port: u16) -> Result<(usize, [u8; BLOCK_LEN]), String> {
    let at = BLOCK.load(Ordering::Relaxed);
    if at == 0 {
        return Err("the game's network object wasn't seen".into());
    }
    let mut bytes = [0u8; BLOCK_LEN];
    if !crate::memory::read_into(at, &mut bytes) {
        return Err("the game's network object can't be read".into());
    }
    if super::host_address::ports_to_follow(&bytes, port).is_empty() {
        return Err(format!("the game's network object doesn't hold port {port} where it was expected"));
    }
    Ok((at, bytes))
}

/// Whether the port the game gives out can be changed from `port`.
///
/// # Errors
/// Why not.
pub(crate) fn check(port: u16) -> Result<(), String> {
    block(port).map(|_| ())
}

/// Changes the port the game gives out from `from` to `to`; how many fields were changed.
///
/// # Errors
/// The block isn't as expected, or couldn't be written.
pub(crate) fn follow(from: u16, to: u16) -> Result<usize, String> {
    let (at, bytes) = block(from)?;
    let fields = super::host_address::ports_to_follow(&bytes, from);
    for &offset in &fields {
        if !crate::memory::write(at + offset, &to.to_le_bytes()) {
            return Err("the game's network object can't be written".into());
        }
    }
    Ok(fields.len())
}
