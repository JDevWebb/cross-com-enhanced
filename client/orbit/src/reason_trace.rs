//! Which code of the AI library sets the reason for a change of screen (`lobby_join`).
//!
//! The reason is only a number, and what ended a join is in who set it. So two places are
//! watched, as the game runs them: the function that sets a reason (its entry: the reason, the
//! screen, and where it was called from) and the handler that writes one reason itself. Each
//! call is written to a small ring, which `lobby_join` reads when the reason changes, so its line
//! says which call of the library set it. Nothing else in the game is changed: the registers are
//! put back as they were, and the call goes on to the function.
//!
//! Only on the known game build: both places must be found exactly once. The hooks are left
//! alone when the library is unloaded (its code is gone with it), and made again for the next load.

use std::sync::atomic::AtomicU32;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use log::warn;
use retour::RawDetour;

/// The calls kept.
const RING: usize = 64;

const SETTER: u32 = 1;
const HANDLER: u32 = 2;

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

/// The hooks of one load of the library.
pub(crate) struct Trace {
    base: usize,
    /// Calls already told of.
    told: usize,
    /// Calls before these hooks were made.
    first: usize,
    hooks: Vec<RawDetour>,
}

impl Trace {
    /// Hooks the setter and the handler at `setter` and `handler`, offsets from `base`.
    pub(crate) fn install(base: usize, setter: usize, handler: usize) -> Option<Self> {
        let mut hooks = Vec::new();
        for (at, stub, on) in [(setter, setter_stub as usize, &SETTER_ON), (handler, handler_stub as usize, &HANDLER_ON)] {
            // SAFETY: the code at `base + at` is where the patterns found a function's start.
            let hook = unsafe { RawDetour::new((base + at) as *const (), stub as *const ()) };
            let hook = match hook {
                Ok(hook) => hook,
                Err(e) => {
                    warn!("The game's reasons for leaving a lobby aren't traced to their code: {e}");
                    return None;
                }
            };
            on.store(std::ptr::from_ref(hook.trampoline()) as usize, Ordering::Relaxed);
            if let Err(e) = unsafe { hook.enable() } {
                warn!("The game's reasons for leaving a lobby aren't traced to their code: {e}");
                return None;
            }
            hooks.push(hook);
        }
        Some(Self {
            base,
            told: CALLS.load(Ordering::Relaxed),
            first: CALLS.load(Ordering::Relaxed),
            hooks,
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
                _ => format!("handler esi {esi:#x} from +{from_where:#x}"),
            });
        }
        if out.is_empty() {
            return String::new();
        }
        format!(" [{count} call(s) of the library's reason code since the last: {}]", out.join("; "))
    }

    /// Whether there are calls not yet told of.
    pub(crate) fn pending(&self) -> bool {
        CALLS.load(Ordering::Relaxed) > self.told
    }

    /// How many calls the hooks have seen in this load of the library.
    pub(crate) fn calls(&self) -> usize {
        CALLS.load(Ordering::Relaxed) - self.first
    }

    /// The library is gone: its code with it, so the hooks are left as they are.
    pub(crate) fn forget(self) {
        std::mem::forget(self.hooks);
    }
}
