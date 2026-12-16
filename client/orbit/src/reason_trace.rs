//! Which code of the AI library sets the reason for a change of screen (`lobby_join`).
//!
//! The reason is only a number, and what ended a join is in who set it. So two places are
//! watched, as the game runs them: the function that sets a reason (its entry: the reason, the
//! screen, and where it was called from) and the handler that writes one reason itself. Each
//! call is written to a small ring, which `lobby_join` reads when the reason changes, so its line
//! says which call of the library set it. Nothing else in the game is changed: the registers are
//! put back as they were, and the call goes on to the function.
//!
//! Only on the known game build: both places must be found exactly once. The game loads its
//! library again at the same address again and again; each load gets fresh hooks, but a
//! trampoline that has been published to a stub is never freed, and an image is only patched
//! when it is still the code that was found (see [`Trace::install`]).

use std::sync::atomic::AtomicU32;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::sync::Mutex;

use crosscom_client_common::lobby_join::trace_intact;
use crosscom_client_common::quick_match::MODULE;
use log::warn;
use retour::RawDetour;

use crate::reason_trace_guard::jump_target;
use crate::reason_trace_guard::Standing;

/// The calls kept.
const RING: usize = 64;

const SETTER: u32 = 1;
const HANDLER: u32 = 2;
/// The exe's own functions (see [`install_exe`]).
const CLOSE: u32 = 4;
const CLOSE_SLOTS: u32 = 5;
const LIST_RECV: u32 = 6;
const DIAL: u32 = 7;

/// One call: its number (written last), which place, and the registers and stack the game gave.
struct Slot {
    seq: AtomicU32,
    tag: AtomicU32,
    eax: AtomicU32,
    ecx: AtomicU32,
    esi: AtomicU32,
    ret: AtomicU32,
    arg: AtomicU32,
}

#[allow(clippy::declare_interior_mutable_const)]
const EMPTY: Slot = Slot {
    seq: AtomicU32::new(0),
    tag: AtomicU32::new(0),
    eax: AtomicU32::new(0),
    ecx: AtomicU32::new(0),
    esi: AtomicU32::new(0),
    ret: AtomicU32::new(0),
    arg: AtomicU32::new(0),
};
static SLOTS: [Slot; RING] = [EMPTY; RING];
/// Calls so far.
static CALLS: AtomicUsize = AtomicUsize::new(0);

/// Where each hook goes on to: the function as it was.
static SETTER_ON: AtomicUsize = AtomicUsize::new(0);
static HANDLER_ON: AtomicUsize = AtomicUsize::new(0);
static CLOSE_ON: AtomicUsize = AtomicUsize::new(0);
static CLOSE_SLOTS_ON: AtomicUsize = AtomicUsize::new(0);
static LIST_RECV_ON: AtomicUsize = AtomicUsize::new(0);
static DIAL_ON: AtomicUsize = AtomicUsize::new(0);

/// Hooks whose trampoline has been published to a stub, kept for the rest of the run.
///
/// Dropping a `RawDetour` writes the original bytes back at its target and frees its
/// trampoline. Once the library is unloaded that target may be unmapped, or mapped again as
/// another image, and a thread that entered the stub just before the unload may still have to
/// go through the trampoline. So a hook that has been given to a stub is never dropped: the
/// hooks of an old load stay here when the library goes, and a half-made set stays here if it
/// can't be finished.
static RETIRED: Mutex<Vec<RawDetour>> = Mutex::new(Vec::new());

/// Serialises installing and retiring hooks, so one install can't see another's half-done
/// changes to the shared trampoline slots. The stubs take no lock themselves: what makes them
/// safe is that a published trampoline is never freed and an image is never patched twice.
static CHANGING: Mutex<()> = Mutex::new(());

/// Lock [`CHANGING`], even if an earlier holder panicked.
fn changing() -> std::sync::MutexGuard<'static, ()> {
    CHANGING.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Keeps hooks that must not be dropped alive (see [`RETIRED`]).
fn retire(hooks: Vec<RawDetour>) {
    RETIRED.lock().unwrap_or_else(std::sync::PoisonError::into_inner).extend(hooks);
}

/// How many bytes at each hook site [`trace_intact`] is given: at least as many as its patterns.
const SITE_BYTES: usize = 64;

/// Whether the image at `base` is still the library whose code was found at `setter` and
/// `handler`, and has that code there: not unloaded, not another image, and not still carrying
/// a hook's jump. Reads fail rather than crash when the library is gone.
fn traceable(base: usize, setter: usize, handler: usize) -> bool {
    if crate::memory::module(MODULE) != Some(base) {
        return false;
    }
    let (Some(setter_code), Some(handler_code)) = (crate::memory::read(base + setter, SITE_BYTES), crate::memory::read(base + handler, SITE_BYTES)) else {
        return false;
    };
    trace_intact(&setter_code, &handler_code)
}

/// The five bytes of a detour's jump at `at`, if they can be read.
fn patch_bytes(at: usize) -> Option<[u8; 5]> {
    crate::memory::read(at, 5)?.try_into().ok()
}

/// A call, from a hook's stub. `frame` is what the stub saved (see `stub!`): flags, EDI, ESI, EBP,
/// ESP, EBX, EDX, ECX, EAX, then the return address and the first argument on the stack.
extern "C" fn record(tag: u32, frame: *const u32) {
    let at = |i: usize| unsafe { frame.add(i).read() };
    let n = CALLS.fetch_add(1, Ordering::Relaxed);
    let slot = &SLOTS[n % RING];
    slot.seq.store(0, Ordering::Release);
    // The stores below mustn't be seen before the one above.
    std::sync::atomic::fence(Ordering::Release);
    slot.tag.store(tag, Ordering::Relaxed);
    slot.esi.store(at(2), Ordering::Relaxed);
    slot.ecx.store(at(7), Ordering::Relaxed);
    slot.eax.store(at(8), Ordering::Relaxed);
    slot.ret.store(at(9), Ordering::Relaxed);
    slot.arg.store(at(10), Ordering::Relaxed);
    slot.seq.store(u32::try_from(n + 1).unwrap_or(u32::MAX), Ordering::Release);
}

/// A hook's stub: saves every register, tells `record`, puts them back and goes on to the
/// function as it was (`$on`, where the trampoline is kept).
macro_rules! stub {
    ($name:ident, $tag:expr, $on:ident) => {
        #[unsafe(naked)]
        unsafe extern "C" fn $name() {
            core::arch::naked_asm!(
                "pushad",
                "pushfd",
                "mov edx, esp",
                "push edx",
                "push {tag}",
                "call {record}",
                "add esp, 8",
                "popfd",
                "popad",
                "jmp dword ptr [{on}]",
                tag = const $tag,
                record = sym record,
                on = sym $on,
            );
        }
    };
}
stub!(setter_stub, SETTER, SETTER_ON);
stub!(handler_stub, HANDLER, HANDLER_ON);
stub!(close_stub, CLOSE, CLOSE_ON);
stub!(close_slots_stub, CLOSE_SLOTS, CLOSE_SLOTS_ON);
stub!(list_recv_stub, LIST_RECV, LIST_RECV_ON);
stub!(dial_stub, DIAL, DIAL_ON);

/// The exe's functions that close a connection, receive the address list and dial it (as the
/// game's build is known: virtual addresses before any relocation).
const EXE_CLOSE: usize = 0x005e_35c0;
const EXE_CLOSE_SLOTS: usize = 0x005e_3650;
/// The session manager's receive of the other station's address list, and its dial.
const EXE_LIST_RECV: usize = 0x00a5_7190;
const EXE_DIAL: usize = 0x00a5_7780;

/// Watches those three functions of the exe, the way the library's reason code is watched: each
/// call goes in the ring (with its registers, its caller and the bytes of the peer object it was
/// given) and is told of with the next. Only to see which of them runs when a match ends; nothing
/// is changed. Once, for the whole run: the exe isn't unloaded. False if a hook couldn't be made.
pub(crate) fn install_exe(delta: usize) -> bool {
    static DONE: std::sync::Once = std::sync::Once::new();
    let mut ok = true;
    DONE.call_once(|| {
        let _changing = changing();
        let mut hooks = Vec::new();
        for (at, stub, on) in [
            (EXE_CLOSE, close_stub as usize, &CLOSE_ON),
            (EXE_CLOSE_SLOTS, close_slots_stub as usize, &CLOSE_SLOTS_ON),
            (EXE_LIST_RECV, list_recv_stub as usize, &LIST_RECV_ON),
            (EXE_DIAL, dial_stub as usize, &DIAL_ON),
        ] {
            // SAFETY: the known game build has a function's start at each of these.
            let hook = unsafe { RawDetour::new(at.wrapping_add(delta) as *const (), stub as *const ()) };
            let hook = match hook {
                Ok(hook) => hook,
                Err(e) => {
                    warn!("The game's peer-address and connection-close code isn't traced: {e}");
                    ok = false;
                    continue;
                }
            };
            // Where it goes on to is set before it's switched on.
            on.store(std::ptr::from_ref(hook.trampoline()) as usize, Ordering::Release);
            if let Err(e) = unsafe { hook.enable() } {
                warn!("The game's peer-address and connection-close code isn't traced: {e}");
                ok = false;
            }
            // For good: the exe stays loaded, and a failed hook's slot still points at its
            // trampoline, so it is kept too.
            hooks.push(hook);
        }
        retire(hooks);
    });
    ok
}

/// Up to `len` bytes at `at` as text, anything not printable shown as a dot (to see addresses
/// the game holds as text); what stops reading them if unreadable.
fn text_at(at: usize, len: usize) -> String {
    match crate::memory::read(at, len) {
        Some(b) => b.iter().map(|&c| if (0x20..0x7f).contains(&c) { c as char } else { '.' }).collect(),
        None => "unreadable".to_string(),
    }
}

/// 0x30 bytes at `at` in hex, or what stops reading them (to see the addresses a peer object holds).
fn bytes_at(at: usize) -> String {
    match crate::memory::read(at, 0x30) {
        Some(b) => b.iter().map(|b| format!("{b:02x}")).collect::<String>(),
        None => "unreadable".to_string(),
    }
}

/// What came of trying to hook one load of the library.
pub(crate) enum Attempt {
    /// The hooks are in.
    Hooks(Trace),
    /// The image was not the one scanned when it was time to patch, so nothing was patched:
    /// look at the library again (it may have been unloaded and loaded again just then).
    Changed,
    /// A hook couldn't be made or enabled: this load is left untraced.
    Failed,
}

/// The hooks of one load of the library.
pub(crate) struct Trace {
    base: usize,
    /// The setter's and handler's offsets: where the hooks' jumps are.
    setter: usize,
    handler: usize,
    /// Calls already told of.
    told: usize,
    /// Calls before these hooks were made.
    first: usize,
    hooks: Vec<RawDetour>,
    /// The bytes each detour wrote at its hook's start: a later look compares these to tell
    /// this load (still hooked) from the library loaded again at the same place.
    setter_patch: [u8; 5],
    handler_patch: [u8; 5],
}

impl Trace {
    /// Hooks the setter and the handler at `setter` and `handler`, offsets from `base`.
    ///
    /// The library is loaded again at the same place all the time, so this is careful to patch
    /// an image exactly once: the image is checked to be the same module with the code found
    /// there (not gone, not another image, not a hook already), both detours are made before
    /// either is switched on, and once a trampoline has been published to a stub it is never
    /// freed ([`RETIRED`]). A hook that fails to enable (or a set that can't be finished) is
    /// retired rather than dropped, so a thread in its stub never jumps through a stale slot
    /// into freed memory.
    pub(crate) fn install(base: usize, setter: usize, handler: usize) -> Attempt {
        let _changing = changing();
        // `trace_points` found the two places a moment ago, but the game may have unloaded the
        // library since (and loaded it again at the same place). Patching on top of a hook
        // already there would build a trampoline out of our own jump, which would call the stub
        // for ever. `read` fails instead of crashing when the image is gone.
        if !traceable(base, setter, handler) {
            return Attempt::Changed;
        }
        // Both detours first: a failure here has published nothing and left nothing patched,
        // so the disabled hooks made so far are safe to drop (their `Drop` only disables them,
        // which does nothing when they were never enabled).
        let mut hooks = Vec::with_capacity(2);
        for (at, stub) in [(setter, setter_stub as usize), (handler, handler_stub as usize)] {
            // SAFETY: the code at `base + at` is where the patterns found a function's start.
            let hook = unsafe { RawDetour::new((base + at) as *const (), stub as *const ()) };
            match hook {
                Ok(hook) => hooks.push(hook),
                Err(e) => {
                    warn!("The game's reasons for leaving a lobby aren't traced to their code: {e}");
                    return Attempt::Failed;
                }
            }
        }
        // The detours copied the prologues into their trampolines: check that the image is
        // still the one they came from before anything is published or patched.
        if !traceable(base, setter, handler) {
            return Attempt::Changed;
        }
        // Publish both trampolines before either hook can be reached. From here on they must
        // stay alive whatever happens (the stubs read these slots), so the hooks are retired
        // rather than dropped if an `enable` fails.
        SETTER_ON.store(std::ptr::from_ref(hooks[0].trampoline()) as usize, Ordering::Release);
        HANDLER_ON.store(std::ptr::from_ref(hooks[1].trampoline()) as usize, Ordering::Release);
        for i in 0..hooks.len() {
            if let Err(e) = unsafe { hooks[i].enable() } {
                warn!("The game's reasons for leaving a lobby aren't traced to their code: {e}");
                retire(hooks);
                return Attempt::Failed;
            }
        }
        // The jumps actually written, for [`Trace::standing`] to compare against later.
        let (Some(setter_patch), Some(handler_patch)) = (patch_bytes(base + setter), patch_bytes(base + handler)) else {
            warn!("The game's reasons for leaving a lobby aren't traced to their code: its code could not be read back");
            retire(hooks);
            return Attempt::Changed;
        };
        if jump_target(base + setter, &setter_patch) != Some(setter_stub as usize) || jump_target(base + handler, &handler_patch) != Some(handler_stub as usize) {
            warn!("The game's reasons for leaving a lobby aren't traced to their code: its code changed while it was hooked");
            retire(hooks);
            return Attempt::Changed;
        }
        Attempt::Hooks(Self {
            base,
            setter,
            handler,
            told: CALLS.load(Ordering::Relaxed),
            first: CALLS.load(Ordering::Relaxed),
            hooks,
            setter_patch,
            handler_patch,
        })
    }

    /// The calls since the last time, newest last (at most `most`), and how many there were.
    pub(crate) fn since(&mut self, most: usize) -> String {
        let now = CALLS.load(Ordering::Relaxed);
        let count = now - self.told;
        let from = self.told.max(now.saturating_sub(RING)).max(now.saturating_sub(most));
        self.told = now;
        let mut out = Vec::new();
        for n in from..now {
            let slot = &SLOTS[n % RING];
            let seq = slot.seq.load(Ordering::Acquire);
            let (tag, eax, ecx, esi, ret, arg) = (
                slot.tag.load(Ordering::Relaxed),
                slot.eax.load(Ordering::Relaxed),
                slot.ecx.load(Ordering::Relaxed),
                slot.esi.load(Ordering::Relaxed),
                slot.ret.load(Ordering::Relaxed),
                slot.arg.load(Ordering::Relaxed),
            );
            std::sync::atomic::fence(Ordering::Acquire);
            if seq as usize != n + 1 || slot.seq.load(Ordering::Acquire) != seq {
                continue; // being written, or written over
            }
            let from_where = (ret as usize).wrapping_sub(self.base);
            out.push(match tag {
                SETTER => format!("setter reason {eax:#x} screen {ecx:#x} state {arg:#x} from +{from_where:#x}"),
                CLOSE => format!("exe close: ecx {ecx:#x} arg {arg:#x} from exe {ret:#x}"),
                LIST_RECV | DIAL => format!(
                    "exe {}: ecx {ecx:#x} arg {arg:#x} from exe {ret:#x}; arg: {}; text at arg {}; text at [arg] {}; text at ecx+0x0 {}",
                    if tag == LIST_RECV { "session list received" } else { "session dial" },
                    bytes_at(arg as usize),
                    text_at(arg as usize, 0x100),
                    crate::memory::peek_u32(arg as usize).map_or_else(|| "unreadable".to_string(), |p| text_at(p as usize, 0x100)),
                    text_at(ecx as usize, 0x80)
                ),
                CLOSE_SLOTS => format!("exe close of the slots: ecx {ecx:#x} arg {arg:#x} from exe {ret:#x}"),
                _ => format!("handler esi {esi:#x} from +{from_where:#x}"),
            });
        }
        if out.is_empty() {
            return String::new();
        }
        format!(" [{count} call(s) of the library's reason code since the last: {}]", out.join("; "))
    }

    /// What a look at the two hooks' bytes says now: [`Standing::Hooked`] while both still
    /// carry the jump the detours wrote, [`Standing::Reloaded`] when the library has its own
    /// code back (unloaded and loaded again at the same place, which a poll for its being gone
    /// can miss), and [`Standing::Unknown`] when the bytes can't be read just now.
    ///
    /// An unreadable site is deliberately not "reloaded": installing over a hook that is
    /// still there would build a trampoline out of that hook's jump and loop.
    pub(crate) fn standing(&self) -> Standing {
        let setter = crate::memory::read(self.base + self.setter, self.setter_patch.len());
        let handler = crate::memory::read(self.base + self.handler, self.handler_patch.len());
        crate::reason_trace_guard::standing(setter.as_deref(), &self.setter_patch, handler.as_deref(), &self.handler_patch)
    }

    /// Whether there are calls not yet told of.
    pub(crate) fn pending(&self) -> bool {
        CALLS.load(Ordering::Relaxed) > self.told
    }

    /// How many calls the hooks have seen in this load of the library.
    pub(crate) fn calls(&self) -> usize {
        CALLS.load(Ordering::Relaxed) - self.first
    }

    /// The library is gone: its code with it. Neither hook can be disabled now (that would
    /// write its original bytes over whatever is at its target by now) nor dropped (that would
    /// do the same and free a trampoline that a stub in flight may still go through), so they
    /// are retired for the rest of the run. The next load gets hooks of its own.
    pub(crate) fn forget(self) {
        let _changing = changing();
        retire(self.hooks);
    }
}
