//! Why a host's game refuses a joiner, and how the two games' handshake goes (`net_trace` in
//! `crosscom_client_common`, which finds the places in the exe and has the words).
//!
//! The game sends a joiner a "you are removed" message, with a code, from a few places of its
//! session code; the joiner's menus then show a reason (for code 3, reason 10). Which place sent
//! it, and what the host's session held then (its open slots, its closed flag, its reservations,
//! the member it expects), is only in the host's game. So the game's code is watched, as it runs:
//!
//! - every message sent to a peer is counted by its id (how many, how many bytes), and one line of
//!   the counts is logged every 30 s while they change, and once when the game closes;
//! - a message with the removal id is logged with its code, the peer slot, the code that sent it
//!   (by the address it returns to) and a copy of the host's session;
//! - a join request the slot check refuses is logged, with the same copy;
//! - a game that is removed by its host logs the code it was sent;
//! - the handshake between the games (a peer connecting, the welcome sent and taken) is logged with
//!   the time of each step.
//!
//! Each hook does no more than write a few words to a ring (the ring of `reason_trace`, made
//! again for the exe's places); a thread of its own writes the lines. Ordinary traffic costs a
//! count per message, and the copy of the session is made only when something is refused. The
//! registers and the stack are put back as they were, and the call goes on to the function; the
//! exe is never unloaded, so the hooks are made once. A place that isn't found exactly once is
//! left out (and said), and nothing at all is done on a build that isn't known.
//!
//! The thread that finds the places also hooks the function that opens the peer socket, for
//! `peer_port`, even when the trace itself is off.

use std::fs::File;
use std::io::Write;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU32;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::sync::OnceLock;
use std::time::Duration;
use std::time::Instant;

use crosscom_client_common::net_trace as words;
use crosscom_client_common::net_trace::Build;
use crosscom_client_common::net_trace::Register;
use crosscom_client_common::net_trace::Session;
use crosscom_client_common::net_trace::SESSION_WORDS;
use log::info;
use log::warn;
use retour::RawDetour;

/// The events kept.
const RING: usize = 64;
/// How often the counts of messages are told, when they've changed.
const EVERY: Duration = Duration::from_secs(30);
/// How often the ring is looked at.
const TICK: Duration = Duration::from_millis(100);
/// The message id the game removes a peer with.
const REMOVAL: u8 = 0x25;

// What the hooks tell `record`.
const SEND: u32 = 1;
const WRAPPER: u32 = 2;
const CONNECTED: u32 = 3;
const ACCEPT_BEFORE: u32 = 4;
const ACCEPT_AFTER: u32 = 5;
const REMOVED: u32 = 6;
const CONNECTION_BEFORE: u32 = 7;
const CONNECTION_AFTER: u32 = 8;
const WELCOME: u32 = 9;

// What the ring holds.
const E_REMOVAL: u32 = 1;
const E_REFUSED: u32 = 2;
const E_REMOVED: u32 = 3;
const E_CONNECTED: u32 = 4;
const E_WELCOME_SENT: u32 = 5;
const E_WELCOME_TAKEN: u32 = 6;

/// One event: its number (written last), what it is, the time (ms into the run), three words of
/// its own, and a copy of the host's session when it has one.
struct Slot {
    seq: AtomicU32,
    kind: AtomicU32,
    ms: AtomicU32,
    a: AtomicU32,
    b: AtomicU32,
    c: AtomicU32,
    has_session: AtomicBool,
    session: [AtomicU32; SESSION_WORDS],
}

#[allow(clippy::declare_interior_mutable_const)]
const ZERO: AtomicU32 = AtomicU32::new(0);
#[allow(clippy::declare_interior_mutable_const)]
const EMPTY: Slot = Slot {
    seq: ZERO,
    kind: ZERO,
    ms: ZERO,
    a: ZERO,
    b: ZERO,
    c: ZERO,
    has_session: AtomicBool::new(false),
    session: [ZERO; SESSION_WORDS],
};
static SLOTS: [Slot; RING] = [EMPTY; RING];
/// Events so far.
static EVENTS: AtomicUsize = AtomicUsize::new(0);

/// Messages sent so far, by id: how many, and bytes of data.
#[allow(clippy::declare_interior_mutable_const)]
const COUNT: AtomicU32 = AtomicU32::new(0);
#[allow(clippy::declare_interior_mutable_const)]
const BYTES: AtomicU64 = AtomicU64::new(0);
static SENT: [AtomicU32; 256] = [COUNT; 256];
static SENT_BYTES: [AtomicU64; 256] = [BYTES; 256];

/// Where each hook goes on to: the function as it was.
static SEND_ON: AtomicUsize = AtomicUsize::new(0);
static WRAPPER_ON: AtomicUsize = AtomicUsize::new(0);
static CONNECTED_ON: AtomicUsize = AtomicUsize::new(0);
static ACCEPT_ON: AtomicUsize = AtomicUsize::new(0);
static REMOVED_ON: AtomicUsize = AtomicUsize::new(0);
static CONNECTION_ON: AtomicUsize = AtomicUsize::new(0);
static WELCOME_ON: AtomicUsize = AtomicUsize::new(0);

/// What the hooks need to know of this build (set before they're made).
static START: OnceLock<Instant> = OnceLock::new();
static CONNECTED_SESSION: AtomicUsize = AtomicUsize::new(7);
static ACCEPT_SESSION: AtomicUsize = AtomicUsize::new(2);
static PARTY_AT: AtomicUsize = AtomicUsize::new(0);
static SERVICE_AT: AtomicUsize = AtomicUsize::new(0);
static WRAPPER_FROM: AtomicUsize = AtomicUsize::new(0);
static WRAPPER_TO: AtomicUsize = AtomicUsize::new(0);
static WELCOME_FROM: AtomicUsize = AtomicUsize::new(0);
static WELCOME_TO: AtomicUsize = AtomicUsize::new(0);
static ACCEPTING_FROM: AtomicUsize = AtomicUsize::new(0);
static ACCEPTING_TO: AtomicUsize = AtomicUsize::new(0);

/// The host's session, as the last of its functions the hooks saw was given it.
static SESSION: AtomicUsize = AtomicUsize::new(0);
/// Where the last session send of the removal id returned to (DirectX 9: its helper is always
/// called from that send).
static WRAPPER_RETURN: AtomicUsize = AtomicUsize::new(0);
/// A message to a connection is being sent from the code of the welcome: (1 the joiner's answer,
/// 2 the host's), and the connection, until the call returns.
static WELCOME_KIND: AtomicU32 = AtomicU32::new(0);
static WELCOME_CONNECTION: AtomicU32 = AtomicU32::new(0);

/// Where the offsets of the host's session are read from, and how much (`describe`'s fields).
const SESSION_FROM: usize = 0x18bc;
const SESSION_LEN: usize = 0x214;

fn ms() -> u32 {
    START.get().map_or(0, |s| u32::try_from(s.elapsed().as_millis()).unwrap_or(u32::MAX))
}

/// The host's session as it is now, if its address is known and it can be read.
fn session() -> Option<Session> {
    let at = SESSION.load(Ordering::Relaxed);
    if at == 0 {
        return None;
    }
    let mut raw = [0u8; SESSION_LEN];
    if !crate::memory::read_into(at + SESSION_FROM, &mut raw) {
        return None;
    }
    let u32_at = |offset: usize| {
        let i = offset - SESSION_FROM;
        u32::from_le_bytes([raw[i], raw[i + 1], raw[i + 2], raw[i + 3]])
    };
    let mut table = [[0u8; 8]; 16];
    for (i, e) in table.iter_mut().enumerate() {
        let from = 0x1a2c + i * 8 - SESSION_FROM;
        e.copy_from_slice(&raw[from..from + 8]);
    }
    // The party object (its group byte), and the party service's flag, through the places the
    // game keeps their addresses.
    let party = Some(PARTY_AT.load(Ordering::Relaxed))
        .filter(|&a| a != 0)
        .and_then(crate::memory::peek_u32)
        .filter(|&p| p != 0)
        .and_then(|p| {
            let mut b = [0u8; 1];
            crate::memory::read_into(p as usize + 0x144, &mut b).then_some(b[0])
        });
    let service = Some(SERVICE_AT.load(Ordering::Relaxed)).filter(|&a| a != 0).map(|a| {
        crate::memory::peek_u32(a)
            .filter(|&o| o != 0)
            .and_then(|o| crate::memory::peek_u32(o as usize + 0xec))
            .filter(|&s| s != 0)
            .and_then(|s| {
                let mut b = [0u8; 1];
                crate::memory::read_into(s as usize + 0x150, &mut b).then_some(b[0] != 0)
            })
            .unwrap_or(false)
    });
    Some(Session {
        open_slots: u32_at(0x1aa8),
        most: u32_at(0x1978),
        members: u32_at(0x18bc),
        closed: raw[0x19fc - SESSION_FROM] != 0,
        host: u32_at(0x19a4) != 0,
        advertised: u32_at(0x19f8) != 0,
        token: raw[0x1acd - SESSION_FROM],
        head: raw[0x1acc - SESSION_FROM],
        own_index: u32_at(0x19f4),
        end_code: u32_at(0x1ab0),
        table,
        party_group: party,
        party_service: service,
    })
}

/// Writes an event to the ring.
fn push(kind: u32, a: u32, b: u32, c: u32, with_session: bool) {
    let n = EVENTS.fetch_add(1, Ordering::Relaxed);
    let slot = &SLOTS[n % RING];
    slot.seq.store(0, Ordering::Release);
    std::sync::atomic::fence(Ordering::Release);
    slot.kind.store(kind, Ordering::Relaxed);
    slot.ms.store(ms(), Ordering::Relaxed);
    slot.a.store(a, Ordering::Relaxed);
    slot.b.store(b, Ordering::Relaxed);
    slot.c.store(c, Ordering::Relaxed);
    let copied = if with_session { session() } else { None };
    if let Some(copied) = &copied {
        for (to, from) in slot.session.iter().zip(copied.to_words()) {
            to.store(from, Ordering::Relaxed);
        }
    }
    slot.has_session.store(copied.is_some(), Ordering::Relaxed);
    slot.seq.store(u32::try_from(n + 1).unwrap_or(u32::MAX), Ordering::Release);
}

/// A call of a hooked function. `frame` is what the stub saved (see `stub!`): flags, EDI, ESI,
/// EBP, ESP, EBX, EDX, ECX, EAX, then the return address and the stack's arguments.
extern "C" fn record(tag: u32, frame: *const u32) {
    let at = |i: usize| unsafe { frame.add(i).read() };
    let register = |index: &AtomicUsize| at(index.load(Ordering::Relaxed));
    match tag {
        SEND => {
            // The helper: (flags, id, data, length, peer slot) on the stack.
            let (id, data, length, slot, from) = ((at(11) & 0xff) as u8, at(12), at(13) & 0xffff, (at(14) & 0xff) as u8, at(9));
            SENT[usize::from(id)].fetch_add(1, Ordering::Relaxed);
            SENT_BYTES[usize::from(id)].fetch_add(u64::from(length), Ordering::Relaxed);
            if id == REMOVAL {
                // DirectX 9's helper is called by the session's own send: it's that one's caller.
                let wrapper = WRAPPER_RETURN.swap(0, Ordering::Relaxed);
                let from = if wrapper != 0 && (WRAPPER_FROM.load(Ordering::Relaxed)..WRAPPER_TO.load(Ordering::Relaxed)).contains(&(from as usize)) {
                    wrapper as u32
                } else {
                    from
                };
                let code = crate::memory::peek_u32(data as usize).unwrap_or(u32::MAX);
                push(E_REMOVAL, code, u32::from(slot), from, true);
            }
        }
        WRAPPER => {
            if at(10) & 0xff == u32::from(REMOVAL) {
                WRAPPER_RETURN.store(at(9) as usize, Ordering::Relaxed);
            }
        }
        CONNECTED => {
            SESSION.store(register(&CONNECTED_SESSION) as usize, Ordering::Relaxed);
            push(E_CONNECTED, at(10) & 0xff, 0, 0, false);
        }
        ACCEPT_BEFORE => SESSION.store(register(&ACCEPT_SESSION) as usize, Ordering::Relaxed),
        ACCEPT_AFTER => {
            if at(8) & 0xff == 0 {
                push(E_REFUSED, at(10) & 0xff, 0, 0, true);
            }
        }
        REMOVED => {
            SESSION.store(at(7) as usize, Ordering::Relaxed);
            // The message object holds a pointer to its data; the code is at +3 in it.
            let code = crate::memory::peek_u32(at(10) as usize).and_then(|p| crate::memory::peek_u32(p as usize + 3));
            push(E_REMOVED, code.unwrap_or(0), u32::from(code.is_some()), 0, false);
        }
        CONNECTION_BEFORE => {
            // Only the two senders of the welcome (by where the call returns to): the host's accept
            // of a connection, and a joiner's answer to the welcome. The function sends everything
            // else a connection is sent too.
            let from = at(9) as usize;
            let within = |a: &AtomicUsize, b: &AtomicUsize| (a.load(Ordering::Relaxed)..b.load(Ordering::Relaxed)).contains(&from);
            let kind = if within(&WELCOME_FROM, &WELCOME_TO) {
                1
            } else if within(&ACCEPTING_FROM, &ACCEPTING_TO) {
                2
            } else {
                0
            };
            WELCOME_CONNECTION.store(at(7), Ordering::Relaxed);
            WELCOME_KIND.store(kind, Ordering::Relaxed);
        }
        CONNECTION_AFTER => {
            let kind = WELCOME_KIND.swap(0, Ordering::Relaxed);
            if kind != 0 {
                push(E_WELCOME_SENT, u32::from(kind == 1), at(8) & 0xff, WELCOME_CONNECTION.load(Ordering::Relaxed), false);
            }
        }
        WELCOME => push(E_WELCOME_TAKEN, at(7), 0, 0, false),
        _ => {}
    }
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
stub!(send_stub, SEND, SEND_ON);
stub!(wrapper_stub, WRAPPER, WRAPPER_ON);
stub!(connected_stub, CONNECTED, CONNECTED_ON);
stub!(removed_stub, REMOVED, REMOVED_ON);
stub!(welcome_stub, WELCOME, WELCOME_ON);

/// The slot check (one argument on the stack, popped by the function): tells `record` before the
/// call and after it, with the answer in EAX. The argument is pushed again for the call, so the
/// function sees the stack as it was given, and the caller's is popped as it expects.
#[unsafe(naked)]
unsafe extern "C" fn accept_stub() {
    core::arch::naked_asm!(
        "pushad",
        "pushfd",
        "mov edx, esp",
        "push edx",
        "push {before}",
        "call {record}",
        "add esp, 8",
        "popfd",
        "popad",
        "push dword ptr [esp+4]",
        "call dword ptr [{on}]",
        "pushad",
        "pushfd",
        "mov edx, esp",
        "push edx",
        "push {after}",
        "call {record}",
        "add esp, 8",
        "popfd",
        "popad",
        "ret 4",
        before = const ACCEPT_BEFORE,
        after = const ACCEPT_AFTER,
        record = sym record,
        on = sym ACCEPT_ON,
    );
}

/// The send to a connection (four arguments on the stack, popped by the function), as
/// `accept_stub`.
#[unsafe(naked)]
unsafe extern "C" fn connection_stub() {
    core::arch::naked_asm!(
        "pushad",
        "pushfd",
        "mov edx, esp",
        "push edx",
        "push {before}",
        "call {record}",
        "add esp, 8",
        "popfd",
        "popad",
        "push dword ptr [esp+16]",
        "push dword ptr [esp+16]",
        "push dword ptr [esp+16]",
        "push dword ptr [esp+16]",
        "call dword ptr [{on}]",
        "pushad",
        "pushfd",
        "mov edx, esp",
        "push edx",
        "push {after}",
        "call {record}",
        "add esp, 8",
        "popfd",
        "popad",
        "ret 16",
        before = const CONNECTION_BEFORE,
        after = const CONNECTION_AFTER,
        record = sym record,
        on = sym CONNECTION_ON,
    );
}

/// The register's place in a stub's frame.
const fn frame_index(register: Register) -> usize {
    match register {
        Register::Esi => 2,
        Register::Ecx => 7,
        Register::Eax => 8,
    }
}

/// Hooks `at` (an address in the exe), going to `stub`, and keeping the original in `on`.
fn hook(what: &str, at: usize, stub: usize, on: &AtomicUsize, hooks: &mut Vec<RawDetour>) -> bool {
    // SAFETY: `at` is where a pattern found the start of a function (found exactly once).
    let made = unsafe { RawDetour::new(at as *const (), stub as *const ()) };
    let detour = match made {
        Ok(d) => d,
        Err(e) => {
            warn!("The game's {what} isn't traced: {e}");
            return false;
        }
    };
    on.store(std::ptr::from_ref(detour.trampoline()) as usize, Ordering::Relaxed);
    if let Err(e) = unsafe { detour.enable() } {
        // The detour is dropped here and its trampoline with it: don't leave a stub pointing
        // at the freed address.
        on.store(0, Ordering::Relaxed);
        warn!("The game's {what} isn't traced: {e}");
        return false;
    }
    hooks.push(detour);
    true
}

/// The file the closing line is written to (a handle of its own, kept open from the start so that
/// writing it needs no allocation and takes no lock).
static CLOSING_FILE: OnceLock<File> = OnceLock::new();

/// The counts so far: (id, how many, bytes) of the ids sent.
fn counts() -> Vec<(u8, u64, u64)> {
    (0..=255u8)
        .filter_map(|id| {
            let n = SENT[usize::from(id)].load(Ordering::Relaxed);
            (n > 0).then(|| (id, u64::from(n), SENT_BYTES[usize::from(id)].load(Ordering::Relaxed)))
        })
        .collect()
}

/// A buffer for the closing line.
struct Line {
    bytes: [u8; 1536],
    len: usize,
}

impl std::fmt::Write for Line {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        let end = self.len.checked_add(s.len()).filter(|&e| e <= self.bytes.len()).ok_or(std::fmt::Error)?;
        self.bytes[self.len..end].copy_from_slice(s.as_bytes());
        self.len = end;
        Ok(())
    }
}

/// The game is closing: the counts of its messages are written to the log, as its last line. Takes
/// no lock and allocates nothing (other threads are gone, and one may have held either).
pub(crate) fn at_exit() {
    use std::fmt::Write as _;
    let (Some(file), Some(start)) = (CLOSING_FILE.get(), START.get()) else {
        return;
    };
    let mut ids = [(0u8, 0u64, 0u64); 256];
    let mut n = 0;
    for id in 0..=255u8 {
        let count = SENT[usize::from(id)].load(Ordering::Relaxed);
        if count > 0 {
            ids[n] = (id, u64::from(count), SENT_BYTES[usize::from(id)].load(Ordering::Relaxed));
            n += 1;
        }
    }
    if n == 0 {
        return;
    }
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    let mut line = Line { bytes: [0; 1536], len: 0 };
    let _ = write!(line, "{}.{:03} INFO  orbit ", now.as_secs(), now.subsec_millis());
    let _ = words::write_messages(&mut line, &ids[..n], true, start.elapsed().as_secs());
    // A line cut short by the buffer still ends as one.
    if line.len == line.bytes.len() {
        line.len -= 1;
    }
    line.bytes[line.len] = b'\n';
    let mut file = file;
    let _ = file.write_all(&line.bytes[..=line.len]);
}

/// Finds the game's places and hooks them, on a thread of its own, which then writes the lines.
pub(crate) fn install() {
    let spawned = std::thread::Builder::new().name("crosscom-net-trace".into()).spawn(|| {
        let _ = START.set(Instant::now());
        let Some(sections) = crate::memory::exe_sections() else {
            warn!("The game's exe can't be read: its refusals of joiners aren't traced, nor its second peer port");
            return;
        };
        let code: Vec<(usize, Vec<u8>)> = sections
            .into_iter()
            .filter(|(_, _, code)| *code)
            .filter_map(|(at, size, _)| Some((at, crate::memory::read(at, size)?)))
            .collect();
        let views: Vec<(usize, &[u8])> = code.iter().map(|(at, bytes)| (*at, bytes.as_slice())).collect();
        let points = match words::locate(&views) {
            Ok(p) => p,
            Err(e) => {
                warn!("The game's refusals of joiners aren't traced ({e})");
                return;
            }
        };
        drop(views);
        drop(code);
        // The game's second peer port (`host_address`), whether or not the trace runs.
        if let Some(at) = points.open_socket {
            if let Err(e) = crate::peer_port::hook(at) {
                warn!("The game's peer socket isn't watched, so a second game on this PC can't have another port ({e})");
            }
        }
        if let Some(config) = crate::CONFIG.get() {
            if !config.traces_reasons() {
                info!(
                    "The game's refusals of joiners aren't traced ({})",
                    if config.reason_trace {
                        "the server turned it off"
                    } else {
                        "reason_trace = false in crosscom.toml"
                    }
                );
                return;
            }
        }
        let delta = crate::memory::exe_base_delta().unwrap_or(0);
        let (connected_register, accept_register) = points.session_registers();
        CONNECTED_SESSION.store(frame_index(connected_register), Ordering::Relaxed);
        ACCEPT_SESSION.store(frame_index(accept_register), Ordering::Relaxed);
        PARTY_AT.store(points.party_at.map_or(0, |a| a as usize), Ordering::Relaxed);
        SERVICE_AT.store(points.service_at.map_or(0, |a| a as usize), Ordering::Relaxed);
        if let Some(at) = points.send_wrapper {
            WRAPPER_FROM.store(at, Ordering::Relaxed);
            WRAPPER_TO.store(at + words::WRAPPER_SPAN, Ordering::Relaxed);
        }
        if let Some(at) = points.welcome {
            WELCOME_FROM.store(at, Ordering::Relaxed);
            WELCOME_TO.store(at + words::WELCOME_SPAN, Ordering::Relaxed);
        }
        if let Some(at) = points.host_accept {
            ACCEPTING_FROM.store(at, Ordering::Relaxed);
            ACCEPTING_TO.store(at + words::HOST_ACCEPT_SPAN, Ordering::Relaxed);
        }
        if let Some(dir) = crosscom_client_common::game_dir() {
            if let Ok(file) = std::fs::OpenOptions::new().append(true).open(dir.join(crosscom_client_common::logging::FILE_NAME)) {
                let _ = CLOSING_FILE.set(file);
            }
        }
        let mut hooks = Vec::new();
        let mut on = Vec::new();
        for (what, at, stub, target) in [
            ("peer send", points.send, send_stub as usize, &SEND_ON),
            ("session send", points.send_wrapper, wrapper_stub as usize, &WRAPPER_ON),
            ("connect check", points.connected, connected_stub as usize, &CONNECTED_ON),
            ("join request's slot check", points.accept, accept_stub as usize, &ACCEPT_ON),
            ("removal received", points.removed, removed_stub as usize, &REMOVED_ON),
            ("welcome send", points.connection_send, connection_stub as usize, &CONNECTION_ON),
            ("welcome taken", points.welcome, welcome_stub as usize, &WELCOME_ON),
        ] {
            if let Some(at) = at {
                if hook(what, at, stub, target, &mut hooks) {
                    on.push(what);
                }
            }
        }
        // The exe is never unloaded: the hooks stay for the process.
        std::mem::forget(hooks);
        info!(
            "Tracing the game's refusals of joiners ({} exe): {}{}",
            points.build.name(),
            if on.is_empty() {
                "nothing hooked".to_owned()
            } else {
                format!("hooked {}", on.join(", "))
            },
            if points.missing.is_empty() {
                String::new()
            } else {
                format!("; not found exactly once: {}", points.missing.join("; "))
            }
        );
        if on.is_empty() {
            return;
        }
        tell(points.build, points.connected.unwrap_or(0), delta);
    });
    if let Err(e) = spawned {
        warn!("The game's refusals of joiners aren't traced (no thread: {e})");
    }
}

/// Writes the ring's events as they come, and the counts of messages every [`EVERY`] while they change.
fn tell(build: Build, connected: usize, delta: usize) -> ! {
    let mut told = 0usize;
    let mut last_counts = Vec::new();
    let mut next_counts = Instant::now() + EVERY;
    let mut last_step: Option<u32> = None;
    loop {
        let now = EVENTS.load(Ordering::Relaxed);
        let from = told.max(now.saturating_sub(RING));
        if from > told {
            warn!("The game's trace dropped {} events (too many at once)", from - told);
        }
        for n in from..now {
            let slot = &SLOTS[n % RING];
            let seq = slot.seq.load(Ordering::Acquire);
            let (kind, at_ms, a, b, c) = (
                slot.kind.load(Ordering::Relaxed),
                slot.ms.load(Ordering::Relaxed),
                slot.a.load(Ordering::Relaxed),
                slot.b.load(Ordering::Relaxed),
                slot.c.load(Ordering::Relaxed),
            );
            let mut copied = [0u32; SESSION_WORDS];
            for (to, from) in copied.iter_mut().zip(&slot.session) {
                *to = from.load(Ordering::Relaxed);
            }
            let has = slot.has_session.load(Ordering::Relaxed);
            std::sync::atomic::fence(Ordering::Acquire);
            if seq as usize != n + 1 || slot.seq.load(Ordering::Acquire) != seq {
                continue; // being written, or written over
            }
            let session = has.then(|| Session::from_words(&copied));
            let at = u64::from(at_ms);
            let step = |last_step: &mut Option<u32>| {
                let since = last_step.map(|l| u64::from(at_ms.saturating_sub(l)));
                *last_step = Some(at_ms);
                since
            };
            match kind {
                E_REMOVAL => {
                    let sender = words::sender(build, connected, delta, c as usize);
                    info!(
                        "{}",
                        words::removal_line(a, u8::try_from(b).unwrap_or(u8::MAX), sender, (c as usize).wrapping_sub(delta), at, session.as_ref())
                    );
                }
                E_REFUSED => {
                    if let Some(session) = &session {
                        info!("{}", words::refused_line(u8::try_from(a).unwrap_or(u8::MAX), at, session));
                    } else {
                        info!("The game's slot check refused a joiner: group byte {a:#04x}, {at} ms into the run (the host's session couldn't be read)");
                    }
                }
                E_REMOVED => info!("{}", words::removed_line((b != 0).then_some(a), at)),
                E_CONNECTED => {
                    step(&mut last_step);
                    info!("{}", words::connected_line(u8::try_from(a).unwrap_or(u8::MAX), at));
                }
                E_WELCOME_SENT => {
                    let since = step(&mut last_step);
                    info!("{}", words::welcome_sent_line(a != 0, b != 0, c, since, at));
                }
                E_WELCOME_TAKEN => {
                    let since = step(&mut last_step);
                    info!("{}", words::welcome_taken_line(a, since, at));
                }
                _ => {}
            }
        }
        told = now;
        if Instant::now() >= next_counts {
            next_counts = Instant::now() + EVERY;
            let counts = counts();
            if counts != last_counts {
                let secs = START.get().map_or(0, |s| s.elapsed().as_secs());
                info!("{}", words::messages_line(&counts, false, secs));
                last_counts = counts;
            }
        }
        std::thread::sleep(TICK);
    }
}
