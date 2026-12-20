//! What the game's peer-to-peer socket does, in the log: which players it tries to reach, whether
//! they answer, and when one goes quiet. A join that fails shows here as a player who never
//! answered (the routers didn't let the packets through), or one who answered and went quiet
//! (the match lost them), next to the lobby and match the game was in.
//!
//! ws2_32's `sendto`, `recvfrom`, `WSASendTo` and `WSARecvFrom` are hooked (the game uses both
//! kinds), and only traffic on the game's peer-to-peer socket (bound to
//! `crosscom_client_net::keep::GAME_PEER_PORT`) is counted. Packets to the server's own UDP
//! ports (sign-in and the address echo) aren't players; other ports at the server's address are
//! the relay, carrying a player's packets. A receive that completes later (overlapped) is
//! counted when the game asks for its result, or when it starts the next receive with the same
//! `OVERLAPPED`, which it does only once the last one completed.
//!
//! The hooks count, and send a large packet to another player in pieces and put one that came in
//! pieces back together before the game reads it (`split.rs`); a thread of its own writes the
//! log, once a second at most.
#![cfg_attr(not(windows), allow(dead_code))]

use std::collections::HashMap;
use std::collections::VecDeque;
use std::net::SocketAddrV4;
use std::time::Duration;
use std::time::Instant;

use crate::wire::Counts;

/// Sending with no answer for this long: the player can't be reached.
const NO_ANSWER: Duration = Duration::from_secs(10);
/// The game's idle link pings every 10 s (the layer's default, which the game keeps), so a link
/// that is only idle has a gap of up to about that; the line below is for what is longer.
const GAME_PING: Duration = Duration::from_secs(10);
/// Heard from, then nothing for this long: gone quiet. The game's ping interval and a margin for
/// a late or lost one, so a healthy idle link never counts.
const QUIET: Duration = Duration::from_secs(12);
/// Nothing either way for this long: done with, and summed up.
const FORGET: Duration = Duration::from_secs(60);
/// The most players tracked at once (anyone can send to the game's socket).
const MAX_PEERS: usize = 64;
/// How many seconds of a connection's traffic are kept, for what came before its end.
const RECENT: u64 = 10;
/// Messages both ways, then none either way for this long: the connection has stopped, and
/// which game stopped sending first is said.
const STOPPED: Duration = Duration::from_secs(3);
/// How many bytes of a player's first packet each way go in the log.
const HEADER_BYTES: usize = 12;
/// How many bytes of a packet the hooks read (for the debug log's dump; the kind needs fewer).
const READ_BYTES: usize = 24;
/// How many packets each way are dumped to the debug log, per player.
const DUMPED: u16 = 80;

#[derive(Debug, Clone)]
struct Peer {
    first: Instant,
    sent: u64,
    heard: u64,
    last_sent: Option<Instant>,
    first_heard: Option<Instant>,
    last_heard: Option<Instant>,
    said_no_answer: bool,
    said_quiet: bool,
    wire: Wire,
}

/// What the game's connection with a player carried, by kind (see `wire.rs`).
#[derive(Debug, Clone, Default)]
struct Wire {
    sent: Counts,
    heard: Counts,
    /// When the last message went each way.
    last_message_sent: Option<Instant>,
    last_message_heard: Option<Instant>,
    first_message: Option<Instant>,
    /// That it stopped was said (until messages come again).
    said_stopped: bool,
    /// The first packet each way was put in the log.
    shown_sent: bool,
    shown_heard: bool,
    /// Packets each way dumped to the debug log so far.
    dumped_sent: u16,
    dumped_heard: u16,
    /// The last seconds' counts: (seconds since the first packet, sent, received).
    seconds: VecDeque<(u64, Counts, Counts)>,
}

impl Peer {
    fn new(now: Instant) -> Self {
        Self {
            first: now,
            sent: 0,
            heard: 0,
            last_sent: None,
            first_heard: None,
            last_heard: None,
            said_no_answer: false,
            said_quiet: false,
            wire: Wire::default(),
        }
    }

    /// Counts a packet one way (`sent`, else received), and says what it set up or ended.
    fn count(&mut self, peer: SocketAddrV4, now: Instant, packet: &[u8], size: usize, sent: bool, events: &mut Vec<Event>) {
        // Bytes that couldn't be read: counted above, but not by kind.
        if packet.is_empty() {
            return;
        }
        let kind = crate::wire::kind(packet, size);
        let w = &mut self.wire;
        let dumped = if sent { &mut w.dumped_sent } else { &mut w.dumped_heard };
        if *dumped < DUMPED {
            *dumped += 1;
            events.push(Event::Packet {
                peer,
                sent,
                at: now - self.first,
                size,
                bytes: crate::wire::hex(packet, READ_BYTES),
            });
        }
        let shown = if sent { &mut w.shown_sent } else { &mut w.shown_heard };
        if !*shown {
            *shown = true;
            events.push(Event::FirstPacket {
                peer,
                sent,
                bytes: crate::wire::hex(packet, HEADER_BYTES),
            });
        }
        let second = now.duration_since(self.first).as_secs();
        if w.seconds.back().is_none_or(|s| s.0 != second) {
            w.seconds.push_back((second, Counts::default(), Counts::default()));
            while w.seconds.len() > RECENT as usize + 1 {
                w.seconds.pop_front();
            }
        }
        if let Some((_, s, h)) = w.seconds.back_mut() {
            if sent { s } else { h }.add(kind);
        }
        if sent { &mut w.sent } else { &mut w.heard }.add(kind);
        if matches!(kind, crate::wire::Kind::Message { .. }) {
            w.first_message.get_or_insert(now);
            *if sent { &mut w.last_message_sent } else { &mut w.last_message_heard } = Some(now);
            w.said_stopped = false;
        }
    }

    /// Whether messages went both ways and then stopped both ways for [`STOPPED`] by `now`: the
    /// event saying which game stopped first, once.
    fn stopped(&mut self, peer: SocketAddrV4, now: Instant) -> Option<Event> {
        let w = &mut self.wire;
        let (Some(sent), Some(heard), Some(first)) = (w.last_message_sent, w.last_message_heard, w.first_message) else {
            return None;
        };
        let last = sent.max(heard);
        if w.said_stopped || now.duration_since(last) < STOPPED {
            return None;
        }
        w.said_stopped = true;
        let end = last.duration_since(self.first).as_secs();
        let recent = w.seconds.iter().filter(|s| s.0 + RECENT >= end && s.0 <= end).map(|&(at, s, h)| (end - at, s, h)).collect();
        Some(Event::Stopped {
            peer,
            this_game_first: sent < heard,
            gap: if sent < heard { heard - sent } else { sent - heard },
            lasted: last - first,
            sent: w.sent,
            heard: w.heard,
            recent,
        })
    }

    fn last(&self) -> Instant {
        self.last_sent.max(self.last_heard).unwrap_or(self.first)
    }
}

/// Something worth a line in the log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Event {
    /// The game started sending to a player (a probe, a join), or heard from one first.
    Trying { peer: SocketAddrV4, heard_first: bool },
    /// The player answered, this long after the game first sent to them.
    Answered { peer: SocketAddrV4, after: Duration },
    /// Sent to for this long, so many packets, and never heard from.
    NoAnswer { peer: SocketAddrV4, sent: u64, after: Duration },
    /// Heard from for this long, then nothing for `quiet`.
    Quiet { peer: SocketAddrV4, after: Duration, quiet: Duration },
    /// Heard from again after going quiet for this long.
    Back { peer: SocketAddrV4, gap: Duration },
    /// Nothing either way for a while: what there was.
    Done {
        peer: SocketAddrV4,
        sent: u64,
        heard: u64,
        lasted: Duration,
        /// By kind (see `wire.rs`): sent, received.
        wire: (Counts, Counts),
    },
    /// The first packet one way (`sent`, else received): its first bytes, in hex.
    FirstPacket { peer: SocketAddrV4, sent: bool, bytes: String },
    /// One of a player's first packets, for the debug log: when, how long, its first bytes.
    Packet {
        peer: SocketAddrV4,
        sent: bool,
        at: Duration,
        size: usize,
        bytes: String,
    },
    /// Messages went both ways, then stopped: which game stopped sending first, and how long
    /// before the other.
    Stopped {
        peer: SocketAddrV4,
        this_game_first: bool,
        gap: Duration,
        /// From the first message to the last.
        lasted: Duration,
        sent: Counts,
        heard: Counts,
        /// The last seconds before: (seconds before the end, sent, received).
        recent: Vec<(u64, Counts, Counts)>,
    },
}

/// The players the game's socket talks to.
#[derive(Debug, Default)]
pub(crate) struct Tracker {
    peers: HashMap<SocketAddrV4, Peer>,
    events: Vec<Event>,
    /// The server's address: a port there can be a player through a relay (the relay passes
    /// nothing on before both players have), or the server checking the game can be reached
    /// from outside (which the game answers). A port that sends a probe first is the check,
    /// in `checks` and left out, until a message from or to it shows it is a player through a
    /// relay on the server's own machine.
    server: Option<std::net::Ipv4Addr>,
    checks: std::collections::HashSet<SocketAddrV4>,
}

impl Tracker {
    fn peer(&mut self, peer: SocketAddrV4, now: Instant, heard: bool) -> Option<&mut Peer> {
        if !self.peers.contains_key(&peer) {
            if self.peers.len() >= MAX_PEERS {
                return None;
            }
            self.peers.insert(peer, Peer::new(now));
            self.events.push(Event::Trying { peer, heard_first: heard });
        }
        self.peers.get_mut(&peer)
    }

    /// Whether `peer` is one already seen (sent to or heard from), a server check address
    /// included: a packet to a check the game answers is not its first send to a new peer.
    pub(crate) fn knows(&self, peer: SocketAddrV4) -> bool {
        self.peers.contains_key(&peer) || self.checks.contains(&peer)
    }

    /// The game sent `packet` to `peer`.
    pub(crate) fn sent(&mut self, peer: SocketAddrV4, now: Instant, packet: &[u8], size: usize) {
        if self.checks.contains(&peer) {
            // The game answers the server's reachability probes with a probe. Anything else sent
            // to one is a player through a relay on the server's own machine, which sent first.
            if is_probe(packet, size) {
                return;
            }
            self.checks.remove(&peer);
        }
        let mut events = Vec::new();
        if let Some(p) = self.peer(peer, now, false) {
            p.sent += 1;
            p.last_sent = Some(now);
            p.count(peer, now, packet, size, true, &mut events);
        }
        self.events.extend(events);
    }

    /// Where the server is (see [`Tracker::server`]).
    pub(crate) fn set_server(&mut self, ip: Option<std::net::Ipv4Addr>) {
        self.server = ip;
    }

    /// The game received `packet` from `peer`.
    pub(crate) fn heard(&mut self, peer: SocketAddrV4, now: Instant, packet: &[u8], size: usize) {
        // (A game's own port at the server's address is the hosting player's game, on its PC.)
        if Some(*peer.ip()) == self.server && peer.port() != crosscom_client_net::keep::GAME_PEER_PORT && !self.peers.contains_key(&peer) {
            // The server's reachability checks, and the game's answers, are probes. A message
            // from such an address is a player through a relay on the server's own machine,
            // who sent first: the relay passed its player's messages on before this game did.
            if is_probe(packet, size) {
                if self.checks.len() < MAX_PEERS {
                    self.checks.insert(peer);
                }
                return;
            }
            self.checks.remove(&peer);
        }
        let Some(p) = self.peer(peer, now, true) else {
            return;
        };
        p.heard += 1;
        let event = match p.last_heard {
            None => p.last_sent.map(|_| Event::Answered { peer, after: now - p.first }),
            Some(last) if p.said_quiet => Some(Event::Back { peer, gap: now - last }),
            Some(_) => None,
        };
        p.first_heard.get_or_insert(now);
        p.last_heard = Some(now);
        p.said_quiet = false;
        if p.sent > 0 {
            p.said_no_answer = false;
        }
        let mut events: Vec<Event> = event.into_iter().collect();
        p.count(peer, now, packet, size, false, &mut events);
        self.events.extend(events);
    }

    /// What happened since the last call, as of `now`: the events, and players done with.
    pub(crate) fn tick(&mut self, now: Instant) -> Vec<Event> {
        let mut events = std::mem::take(&mut self.events);
        let mut done = Vec::new();
        for (&peer, p) in &mut self.peers {
            events.extend(p.stopped(peer, now));
            if now.duration_since(p.last()) >= FORGET {
                done.push(peer);
                continue;
            }
            match (p.first_heard, p.last_heard) {
                (None, _) if !p.said_no_answer && p.sent > 0 && now.duration_since(p.first) >= NO_ANSWER => {
                    p.said_no_answer = true;
                    events.push(Event::NoAnswer {
                        peer,
                        sent: p.sent,
                        after: now - p.first,
                    });
                }
                (Some(first), Some(last)) if !p.said_quiet && now.duration_since(last) >= QUIET => {
                    p.said_quiet = true;
                    events.push(Event::Quiet {
                        peer,
                        after: last - first,
                        quiet: now - last,
                    });
                }
                _ => {}
            }
        }
        for peer in done {
            if let Some(p) = self.peers.remove(&peer) {
                events.push(Event::Done {
                    peer,
                    sent: p.sent,
                    heard: p.heard,
                    lasted: p.last() - p.first,
                    wire: (p.wire.sent, p.wire.heard),
                });
            }
        }
        events
    }
}

/// Whether a packet is one of the games' own finding-each-other probes (14 bytes, `a5 00`
/// sent or `a5 01` an answer), which the server's reachability checks are too.
fn is_probe(packet: &[u8], size: usize) -> bool {
    matches!(crate::wire::kind(packet, size), crate::wire::Kind::Probe { .. })
}

/// `d` for people, to a tenth of a second under a minute.
fn secs(d: Duration) -> String {
    if d < Duration::from_secs(60) {
        format!("{:.1} s", d.as_secs_f32())
    } else {
        format!("{} min {} s", d.as_secs() / 60, d.as_secs() % 60)
    }
}

/// Whether `peer` is an address on a home or carrier network (private, shared or link-local),
/// which a player elsewhere can't reach: a game is given the other player's such address too.
fn on_a_network(peer: SocketAddrV4) -> bool {
    let ip = peer.ip();
    let [a, b, ..] = ip.octets();
    ip.is_private() || ip.is_link_local() || (a == 100 && (64..128).contains(&b))
}

/// An event as a log line; `who` names the address (a player, or one through the relay).
pub(crate) fn line(event: &Event, who: impl Fn(SocketAddrV4) -> String) -> String {
    match *event {
        Event::Trying { peer, heard_first: false } => format!("Peer {}: sending to it", who(peer)),
        Event::Trying { peer, heard_first: true } => format!("Peer {}: it sent first", who(peer)),
        Event::Answered { peer, after } => format!("Peer {}: answered after {}", who(peer), secs(after)),
        Event::NoAnswer { peer, sent, after } if on_a_network(peer) => format!(
            "Peer {}: no answer after {} ({sent} packets sent) at its address on its own network, which only players on that network reach",
            who(peer),
            secs(after)
        ),
        Event::NoAnswer { peer, sent, after } => format!(
            "Peer {}: no answer after {} ({sent} packets sent): the routers between don't let its packets through",
            who(peer),
            secs(after)
        ),
        Event::Quiet { peer, after, quiet } => format!(
            "Peer {}: went quiet after {} connected (no packet from it for {}, more than the game's {} idle ping plus a margin)",
            who(peer),
            secs(after),
            secs(quiet),
            secs(GAME_PING)
        ),
        Event::Back { peer, gap } => format!("Peer {}: heard from again after {} quiet", who(peer), secs(gap)),
        Event::Done { peer, sent, heard, lasted, wire } => {
            let mut s = format!("Peer {}: done ({sent} packets sent, {heard} received, over {})", who(peer), secs(lasted));
            if !wire.0.is_empty() || !wire.1.is_empty() {
                s.push_str(&format!("; sent {}; received {}", wire.0.describe(), wire.1.describe()));
            }
            s
        }
        Event::FirstPacket { peer, sent: true, ref bytes } => format!("Peer {}: first packet sent starts {bytes}", who(peer)),
        Event::FirstPacket { peer, sent: false, ref bytes } => format!("Peer {}: first packet received starts {bytes}", who(peer)),
        Event::Packet { peer, sent, at, size, ref bytes } => format!("Peer {}: {} {size} bytes at {}: {bytes}", who(peer), if sent { "sent" } else { "received" }, secs(at)),
        Event::Stopped {
            peer,
            this_game_first,
            gap,
            lasted,
            sent,
            heard,
            ref recent,
        } => {
            let first = if this_game_first { "this game" } else { "the other game" };
            // Within one round trip, which came first says little.
            let who_first = if gap < Duration::from_millis(100) {
                format!("both games stopped sending about the same time ({first} a moment first)")
            } else {
                format!("{first} stopped sending first, {} before the other", secs(gap))
            };
            let timeline = recent
                .iter()
                .map(|(before, s, h)| format!("-{before} s {} / {}", s.short(), h.short()))
                .collect::<Vec<_>>()
                .join("; ");
            format!(
                "Peer {}: messages stopped after {}: {who_first}. Sent {}; received {}. Last seconds (sent / received): {timeline}",
                who(peer),
                secs(lasted),
                sent.describe(),
                heard.describe()
            )
        }
    }
}

#[cfg(windows)]
mod hooks {
    use std::collections::HashMap;
    use std::ffi::c_void;
    use std::net::Ipv4Addr;
    use std::net::SocketAddr;
    use std::net::SocketAddrV4;
    use std::sync::atomic::AtomicU16;
    use std::sync::atomic::AtomicU64;
    use std::sync::atomic::Ordering;
    use std::sync::Mutex;
    use std::time::Duration;
    use std::time::Instant;

    use log::error;
    use log::info;
    use retour::static_detour;
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::Foundation::SetLastError;
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleA;
    use windows_sys::Win32::System::LibraryLoader::GetProcAddress;

    use super::Tracker;
    use crate::split::Arrived;
    use crate::split::Joiner;

    type Socket = usize;
    const AF_INET: u16 = 2;
    const SOCKET_ERROR: i32 = -1;
    const MSG_PEEK: i32 = 2;
    /// `sizeof(SOCKADDR_IN)`.
    const SOCKADDR_IN: usize = 16;

    static_detour! {
        static SendTo: unsafe extern "system" fn(Socket, *const u8, i32, i32, *const u8, i32) -> i32;
        static RecvFrom: unsafe extern "system" fn(Socket, *mut u8, i32, i32, *mut u8, *mut i32) -> i32;
        static WsaSendTo: unsafe extern "system" fn(Socket, *const c_void, u32, *mut u32, u32, *const u8, i32, *mut c_void, *const c_void) -> i32;
        static WsaRecvFrom: unsafe extern "system" fn(Socket, *const c_void, u32, *mut u32, *mut u32, *mut u8, *mut i32, *mut c_void, *const c_void) -> i32;
        static WsaGetOverlappedResult: unsafe extern "system" fn(Socket, *const c_void, *mut u32, i32, *mut u32) -> i32;
    }

    type GetSockNameFn = unsafe extern "system" fn(Socket, *mut u8, *mut i32) -> i32;
    type Proc = unsafe extern "system" fn() -> isize;
    type SendToFn = unsafe extern "system" fn(Socket, *const u8, i32, i32, *const u8, i32) -> i32;
    type RecvFromFn = unsafe extern "system" fn(Socket, *mut u8, i32, i32, *mut u8, *mut i32) -> i32;
    type WsaSendToFn = unsafe extern "system" fn(Socket, *const c_void, u32, *mut u32, u32, *const u8, i32, *mut c_void, *const c_void) -> i32;
    type WsaRecvFromFn = unsafe extern "system" fn(Socket, *const c_void, u32, *mut u32, *mut u32, *mut u8, *mut i32, *mut c_void, *const c_void) -> i32;
    type GetOverlappedResultFn = unsafe extern "system" fn(Socket, *const c_void, *mut u32, i32, *mut u32) -> i32;

    /// `WSABUF`: a buffer's length and address.
    #[repr(C)]
    struct WsaBuf {
        len: u32,
        buf: usize,
    }

    /// A receive under way on the peer socket: where the sender's address and the packet will be.
    #[derive(Clone, Copy)]
    struct Recv {
        from: usize,
        buf: usize,
        cap: usize,
    }

    /// The last piece of a large packet, being sent with the game's `OVERLAPPED`: kept until
    /// that `OVERLAPPED` is used again, and the packet's whole length, which the game is told
    /// was sent.
    struct Sending {
        _piece: Vec<u8>,
        _buf: Box<WsaBuf>,
        len: u32,
    }

    /// How often a hello goes again to a port of the server the game keeps sending to.
    const HELLO_AGAIN: Duration = Duration::from_secs(20);
    /// When a hello last went to each of the server's ports (the address echo's, the relay's).
    static HELLOS: Mutex<Option<HashMap<SocketAddrV4, Instant>>> = Mutex::new(None);

    /// The most large packets being sent at once (the game has a few `OVERLAPPED`s).
    const MAX_SENDING: usize = 64;

    static TRACKER: Mutex<Option<Tracker>> = Mutex::new(None);
    /// Receives under way: the `OVERLAPPED`'s address, and where what comes will be.
    static PENDING: Mutex<Option<HashMap<usize, Recv>>> = Mutex::new(None);
    /// Large packets' last pieces being sent, by `OVERLAPPED`.
    static SENDING: Mutex<Option<HashMap<usize, Sending>>> = Mutex::new(None);
    static JOINER: Mutex<Option<Joiner>> = Mutex::new(None);
    /// The next large packet's number.
    static NUMBER: AtomicU16 = AtomicU16::new(0);
    /// Large packets sent in pieces, and put back together.
    static SPLIT: AtomicU64 = AtomicU64::new(0);
    static JOINED: AtomicU64 = AtomicU64::new(0);
    static GETSOCKNAME: std::sync::OnceLock<GetSockNameFn> = std::sync::OnceLock::new();

    fn with(f: impl FnOnce(&mut Tracker)) {
        let mut t = TRACKER.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        f(t.get_or_insert_with(Tracker::default));
    }

    /// An IPv4 address in a `SOCKADDR` the game passed (read only once its length says it's one).
    fn address(at: *const u8, len: usize) -> Option<SocketAddrV4> {
        if at.is_null() || len < SOCKADDR_IN {
            return None;
        }
        let bytes = crate::memory::read(at as usize, SOCKADDR_IN)?;
        if u16::from_le_bytes([bytes[0], bytes[1]]) != AF_INET {
            return None;
        }
        let port = u16::from_be_bytes([bytes[2], bytes[3]]);
        Some(SocketAddrV4::new(Ipv4Addr::new(bytes[4], bytes[5], bytes[6], bytes[7]), port))
    }

    /// Whether `s` is the game's peer-to-peer socket.
    fn is_peer_socket(s: Socket) -> bool {
        let Some(getsockname) = GETSOCKNAME.get() else {
            return false;
        };
        let mut name = [0u8; SOCKADDR_IN];
        let mut len = SOCKADDR_IN as i32;
        // SAFETY: a buffer of `len` bytes for the socket's address.
        if unsafe { getsockname(s, name.as_mut_ptr(), &raw mut len) } != 0 {
            return false;
        }
        u16::from_le_bytes([name[0], name[1]]) == AF_INET && u16::from_be_bytes([name[2], name[3]]) == crosscom_client_net::keep::peer_port()
    }

    /// Runs `f` (this module's counting) leaving the thread's last error as it was. The game reads
    /// `WSAGetLastError` right after a call (a receive under way says `WSA_IO_PENDING`, a socket
    /// with nothing to read `WSAEWOULDBLOCK`), and `getsockname` or a memory read in between
    /// would change it: a pending receive taken for a failed one breaks the game's connections.
    fn quietly(f: impl FnOnce()) {
        // SAFETY: plain calls on this thread's last error.
        let error = unsafe { GetLastError() };
        f();
        unsafe { SetLastError(error) };
    }

    /// The first bytes of a packet the game sent or received (`data`, `len` bytes): enough
    /// for its header (see `wire.rs`).
    fn head(data: usize, len: usize) -> Vec<u8> {
        if data == 0 || len == 0 {
            return Vec::new();
        }
        crate::memory::read(data, len.min(super::READ_BYTES)).unwrap_or_default()
    }

    /// The code that made the call: the return addresses up the stack, as the exe asks for its
    /// addresses (the exe's relocation taken off), for the line telling of a first send.
    fn callers() -> String {
        use windows_sys::Win32::System::Diagnostics::Debug::RtlCaptureStackBackTrace;
        let mut frames = [std::ptr::null_mut::<c_void>(); 12];
        // SAFETY: `frames` holds the 12 pointers asked for.
        let got = unsafe { RtlCaptureStackBackTrace(2, 12, frames.as_mut_ptr(), std::ptr::null_mut()) };
        let delta = crate::memory::exe_base_delta().unwrap_or(0);
        frames[..usize::from(got)]
            .iter()
            .map(|f| format!("{:#x}", (*f as usize).wrapping_sub(delta)))
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn sent(s: Socket, to: *const u8, len: i32, data: usize, size: usize) {
        if let Some(peer) = address(to, usize::try_from(len).unwrap_or(0)).filter(|_| is_peer_socket(s)) {
            // The first send to an address: which code of the game made it.
            let mut new = false;
            with(|t| new = !t.knows(peer));
            if new {
                info!(
                    "Peer {peer}: its first packet is sent from the game's code, calls up the stack (exe addresses): {}",
                    callers()
                );
            }
            let packet = head(data, size);
            with(|t| t.sent(peer, Instant::now(), &packet, size));
        }
    }

    fn heard(s: Socket, from: *const u8, data: usize, size: usize) {
        if let Some(peer) = address(from, SOCKADDR_IN).filter(|_| is_peer_socket(s)) {
            let packet = head(data, size);
            with(|t| t.heard(peer, Instant::now(), &packet, size));
            restore_source(from);
        }
    }

    /// A buffer's address and length, from the `WSABUF`s the game passed (one, as it does).
    fn wsabuf(bufs: *const c_void, count: u32) -> Option<(usize, usize)> {
        if bufs.is_null() || count != 1 {
            return None;
        }
        // SAFETY: the game's one WSABUF, valid for this call.
        let b = unsafe { &*bufs.cast::<WsaBuf>() };
        (b.buf != 0).then_some((b.buf, b.len as usize))
    }

    /// The `OVERLAPPED`'s count of bytes done, which `WSAGetOverlappedResult` gives the game.
    fn set_done(ov: *const c_void, n: usize) {
        // SAFETY: the game's OVERLAPPED: Internal, then InternalHigh, the count.
        unsafe { *ov.cast::<usize>().cast_mut().add(1) = n };
    }

    /// `len` bytes at `data`, sent from the peer socket to another player, in pieces if too
    /// large to cross some connections whole.
    fn pieces(s: Socket, data: usize, len: usize, to: *const u8, tolen: i32) -> Option<Vec<Vec<u8>>> {
        if len <= crate::split::MAX_DATAGRAM || data == 0 || address(to, usize::try_from(tolen).unwrap_or(0)).is_none() || !is_peer_socket(s) {
            return None;
        }
        // SAFETY: the game's packet, `len` bytes, valid for this call.
        let packet = unsafe { std::slice::from_raw_parts(data as *const u8, len) };
        let pieces = crate::split::split(NUMBER.fetch_add(1, Ordering::Relaxed), packet)?;
        SPLIT.fetch_add(1, Ordering::Relaxed);
        Some(pieces)
    }

    /// `n` bytes came into `buf` (room for `cap`) on `s`, from the address at `from`: if they're
    /// a piece, what the game reads instead, and its length. A piece of a packet not yet complete
    /// becomes one zero byte, too short to be any packet: the game drops it as it does any junk.
    fn rewrite(s: Socket, from: *const u8, buf: usize, n: usize, cap: usize) -> Option<usize> {
        if buf == 0 || n == 0 || n > cap {
            return None;
        }
        // SAFETY: the `n` bytes the receive put in the game's buffer.
        let packet = unsafe { std::slice::from_raw_parts(buf as *const u8, n) };
        if !crate::split::might_be_piece(packet) || !is_peer_socket(s) {
            return None;
        }
        let peer = address(from, SOCKADDR_IN)?;
        let arrived = JOINER
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_or_insert_with(Joiner::default)
            .take(peer, packet, Instant::now());
        let whole = match arrived {
            Arrived::NotAPiece => return None,
            Arrived::Whole(whole) if whole.len() <= cap => whole,
            Arrived::Held | Arrived::Whole(_) => vec![0],
        };
        if whole.len() > 1 {
            JOINED.fetch_add(1, Ordering::Relaxed);
        }
        // SAFETY: the game's buffer has room for `cap` bytes.
        unsafe { std::ptr::copy_nonoverlapping(whole.as_ptr(), buf as *mut u8, whole.len()) };
        Some(whole.len())
    }

    /// Before the game's packet from its peer-to-peer socket to a port of the server: a hello
    /// (`keep::hello`), the first time and every [`HELLO_AGAIN`].
    fn hello_first(s: Socket, to: *const u8, tolen: i32) {
        let Some(dest) = address(to, usize::try_from(tolen).unwrap_or(0)) else {
            return;
        };
        let server = TRACKER.lock().unwrap_or_else(std::sync::PoisonError::into_inner).as_ref().and_then(|t| t.server);
        // Not to a game's own port there: the hosting player's game, on the server's machine.
        if server != Some(*dest.ip()) || dest.port() == crosscom_client_net::keep::GAME_PEER_PORT || !is_peer_socket(s) {
            return;
        }
        let due = {
            let mut hellos = HELLOS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let hellos = hellos.get_or_insert_with(HashMap::new);
            let due = hellos.get(&dest).is_none_or(|at| at.elapsed() >= HELLO_AGAIN);
            if due {
                if hellos.len() >= 64 {
                    hellos.clear();
                }
                hellos.insert(dest, Instant::now());
            }
            due
        };
        if due {
            let packet = crosscom_client_net::keep::hello();
            unsafe { SendTo.call(s, packet.as_ptr(), packet.len() as i32, 0, to, tolen) };
        }
    }

    /// Whether a send from the peer socket to `to` is one the server says not to make (see
    /// `keep::avoided`): it's not sent, and the first of each is told of.
    fn not_sent(s: Socket, to: *const u8, tolen: i32) -> bool {
        let Some(peer) = address(to, usize::try_from(tolen).unwrap_or(0)).filter(|_| is_peer_socket(s)) else {
            return false;
        };
        if !crosscom_client_net::keep::avoided(peer) || crosscom_client_net::keep::route_of(peer).is_some() {
            return false;
        }
        static TOLD: Mutex<Vec<SocketAddrV4>> = Mutex::new(Vec::new());
        let mut told = TOLD.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if !told.contains(&peer) && told.len() < 64 {
            told.push(peer);
            info!("Peer {peer}: not sent to: the server says no match packets go there (the other player is reached through the relay)");
        }
        true
    }

    /// Addresses the game was sent to by way of a relay route (the route and the address the game
    /// dialled).
    static REDIRECTED: Mutex<Vec<(SocketAddrV4, SocketAddrV4)>> = Mutex::new(Vec::new());
    /// Routes the game itself sent to after sends to another address were redirected there (it
    /// dialled the route, as the match loads): what comes from them is from them, not from the
    /// address the game dialled earlier, whose connection is the older one and ends.
    static DIALLED_ROUTES: Mutex<Vec<SocketAddrV4>> = Mutex::new(Vec::new());
    /// Address buffers for sends redirected (kept for a while: an overlapped send may read its
    /// address after the call returns).
    static ROUTE_BUFS: Mutex<(usize, Vec<Box<[u8; SOCKADDR_IN]>>)> = Mutex::new((0, Vec::new()));

    /// Where a send from the peer socket to `to` really goes: for an address the server names a
    /// relay route for, a copy of the address with the route's in it (and the game's address kept
    /// to put back on what comes from the route); else `to` itself.
    fn redirect(s: Socket, to: *const u8, tolen: i32) -> *const u8 {
        let Some(peer) = address(to, usize::try_from(tolen).unwrap_or(0)).filter(|_| is_peer_socket(s)) else {
            return to;
        };
        let Some(route) = crosscom_client_net::keep::route_of(peer) else {
            let redirected_there = REDIRECTED.lock().unwrap_or_else(std::sync::PoisonError::into_inner).iter().any(|(r, _)| *r == peer);
            if redirected_there {
                let mut dialled = DIALLED_ROUTES.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                if !dialled.contains(&peer) && dialled.len() < 64 {
                    dialled.push(peer);
                    info!("Peer {peer}: the game now sends to this relay route itself; what comes from it is left as from it");
                }
            }
            return to;
        };
        let Some(mut bytes) = crate::memory::read(to as usize, SOCKADDR_IN) else {
            return to;
        };
        bytes[2..4].copy_from_slice(&route.port().to_be_bytes());
        bytes[4..8].copy_from_slice(&route.ip().octets());
        let mut redirected = REDIRECTED.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if !redirected.contains(&(route, peer)) && redirected.len() < 64 {
            redirected.push((route, peer));
            info!("Peer {peer}: sent through the relay at {route} instead (the other player is reached there)");
        }
        drop(redirected);
        let mut bufs = ROUTE_BUFS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let at = bufs.0;
        bufs.0 = (at + 1) % 256;
        let mut buf = Box::new([0u8; SOCKADDR_IN]);
        buf.copy_from_slice(&bytes[..SOCKADDR_IN]);
        let pointer = buf.as_ptr();
        if at < bufs.1.len() {
            bufs.1[at] = buf;
        } else {
            bufs.1.push(buf);
        }
        pointer
    }

    /// What came from `from` is from a relay route the game's sends were redirected to: it is put
    /// as from the address the game dialled. (When the game also sent to the route itself, in a
    /// lobby that ended at the same relay port, the game's older connection there is the one that
    /// ends when the match loads.)
    fn restore_source(from: *const u8) {
        let Some(source) = address(from, SOCKADDR_IN) else { return };
        let dialled = {
            let redirected = REDIRECTED.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            redirected.iter().find(|(route, _)| *route == source).map(|(_, peer)| *peer)
        };
        let Some(peer) = dialled else { return };
        if DIALLED_ROUTES.lock().unwrap_or_else(std::sync::PoisonError::into_inner).contains(&source) {
            return;
        }
        // SAFETY: the game's own address buffer for this receive (a SOCKADDR_IN or larger).
        unsafe {
            let at = from.cast_mut();
            std::ptr::copy_nonoverlapping(peer.port().to_be_bytes().as_ptr(), at.add(2), 2);
            std::ptr::copy_nonoverlapping(peer.ip().octets().as_ptr(), at.add(4), 4);
        }
    }

    fn send_to(s: Socket, buf: *const u8, len: i32, flags: i32, to: *const u8, tolen: i32) -> i32 {
        if not_sent(s, to, tolen) {
            return len;
        }
        let mut split = None;
        let mut real = to;
        quietly(|| {
            real = redirect(s, to, tolen);
            hello_first(s, real, tolen);
            sent(s, to, tolen, buf as usize, usize::try_from(len).unwrap_or(0));
            split = pieces(s, buf as usize, usize::try_from(len).unwrap_or(0), to, tolen);
        });
        if let Some(split) = split {
            for piece in &split {
                let r = unsafe { SendTo.call(s, piece.as_ptr(), piece.len() as i32, flags, real, tolen) };
                if r == SOCKET_ERROR {
                    return r;
                }
            }
            return len;
        }
        unsafe { SendTo.call(s, buf, len, flags, real, tolen) }
    }

    fn recv_from(s: Socket, buf: *mut u8, len: i32, flags: i32, from: *mut u8, fromlen: *mut i32) -> i32 {
        loop {
            let n = unsafe { RecvFrom.call(s, buf, len, flags, from, fromlen) };
            if n == SOCKET_ERROR {
                return n;
            }
            let mut out = Some(n);
            quietly(|| {
                heard(s, from, buf as usize, usize::try_from(n).unwrap_or(0));
                if flags & MSG_PEEK == 0 {
                    match rewrite(s, from, buf as usize, usize::try_from(n).unwrap_or(0), usize::try_from(len).unwrap_or(0)) {
                        // A piece of a packet not yet complete: read the next one instead.
                        Some(1) => out = None,
                        Some(m) => out = i32::try_from(m).ok(),
                        None => {}
                    }
                }
            });
            if let Some(n) = out {
                return n;
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn wsa_send_to(s: Socket, bufs: *const c_void, count: u32, sent_bytes: *mut u32, flags: u32, to: *const u8, tolen: i32, ov: *mut c_void, done: *const c_void) -> i32 {
        if not_sent(s, to, tolen) {
            // As if it went: the bytes the game gave, and (with a completion routine or an
            // OVERLAPPED) nothing left for it to wait for.
            let n = wsabuf(bufs, count).map_or(0, |(_, len)| u32::try_from(len).unwrap_or(0));
            if !sent_bytes.is_null() {
                // SAFETY: the game's own out-parameter, valid for this call.
                unsafe { *sent_bytes = n };
            }
            if !ov.is_null() {
                set_done(ov, n as usize);
            }
            return 0;
        }
        let mut split = None;
        let mut real = to;
        quietly(|| {
            real = redirect(s, to, tolen);
            hello_first(s, real, tolen);
            let (data, size) = wsabuf(bufs, count).unwrap_or((0, 0));
            sent(s, to, tolen, data, size);
            let mut sending = SENDING.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let sending = sending.get_or_insert_with(HashMap::new);
            if !ov.is_null() {
                sending.remove(&(ov as usize));
            }
            // With a completion routine, or too many under way, it goes whole.
            if done.is_null() && sending.len() < MAX_SENDING {
                split = wsabuf(bufs, count).and_then(|(buf, len)| Some((len, pieces(s, buf, len, to, tolen)?)));
            }
        });
        let Some((whole, mut split)) = split else {
            return unsafe { WsaSendTo.call(s, bufs, count, sent_bytes, flags, real, tolen, ov, done) };
        };
        // All but the last piece at once; the last with the game's OVERLAPPED, which tells the game
        // when it's sent.
        let last = split.pop().expect("a packet in pieces has two or more");
        for piece in &split {
            let r = unsafe { SendTo.call(s, piece.as_ptr(), piece.len() as i32, flags as i32, real, tolen) };
            if r == SOCKET_ERROR {
                return r;
            }
        }
        let buf = Box::new(WsaBuf {
            len: last.len() as u32,
            buf: last.as_ptr() as usize,
        });
        let at: *const c_void = std::ptr::from_ref(&*buf).cast();
        let whole = u32::try_from(whole).unwrap_or(u32::MAX);
        let kept = Sending {
            _piece: last,
            _buf: buf,
            len: whole,
        };
        if !ov.is_null() {
            // Kept until this OVERLAPPED is used again: the send may finish after this returns.
            SENDING
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get_or_insert_with(HashMap::new)
                .insert(ov as usize, kept);
            let result = unsafe { WsaSendTo.call(s, at, 1, sent_bytes, flags, real, tolen, ov, done) };
            if result == 0 {
                told_sent(sent_bytes, ov, whole);
            }
            return result;
        }
        let result = unsafe { WsaSendTo.call(s, at, 1, sent_bytes, flags, real, tolen, ov, done) };
        drop(kept);
        if result == 0 {
            told_sent(sent_bytes, ov, whole);
        }
        result
    }

    /// The game is told the whole packet was sent, not its last piece.
    fn told_sent(sent_bytes: *mut u32, ov: *mut c_void, whole: u32) {
        if !sent_bytes.is_null() {
            // SAFETY: the game's count of bytes sent.
            unsafe { *sent_bytes = whole };
        }
        if !ov.is_null() {
            set_done(ov, whole as usize);
        }
    }

    /// The receive started with `ov` completed: its sender (if it was the peer socket's) is
    /// counted, and with `got` (the count the game reads) a piece is dealt with before the game
    /// reads it.
    fn completed(s: Socket, ov: usize, got: Option<*mut u32>) {
        let recv = PENDING.lock().unwrap_or_else(std::sync::PoisonError::into_inner).as_mut().and_then(|p| p.remove(&ov));
        let Some(recv) = recv else { return };
        // What came: the count the game is given, else the OVERLAPPED's (InternalHigh).
        let n = match got.filter(|g| !g.is_null()) {
            // SAFETY: the game's count of bytes received.
            Some(g) => unsafe { *g as usize },
            // SAFETY: the game's OVERLAPPED, whose receive completed.
            None => unsafe { *(ov as *const usize).add(1) },
        };
        heard(s, recv.from as *const u8, recv.buf, n.min(recv.cap));
        if let Some(got) = got.filter(|g| !g.is_null()) {
            // SAFETY: the game's count of bytes received.
            let n = unsafe { *got } as usize;
            if let Some(m) = rewrite(s, recv.from as *const u8, recv.buf, n, recv.cap) {
                unsafe { *got = m as u32 };
                set_done(ov as *const c_void, m);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn wsa_recv_from(s: Socket, bufs: *const c_void, count: u32, got: *mut u32, flags: *mut u32, from: *mut u8, fromlen: *mut i32, ov: *mut c_void, done: *const c_void) -> i32 {
        // The last receive with this OVERLAPPED is over (the game only starts another after).
        if !ov.is_null() {
            quietly(|| {
                completed(s, ov as usize, None);
                if let Some(sending) = SENDING.lock().unwrap_or_else(std::sync::PoisonError::into_inner).as_mut() {
                    sending.remove(&(ov as usize));
                }
            });
        }
        let result = unsafe { WsaRecvFrom.call(s, bufs, count, got, flags, from, fromlen, ov, done) };
        quietly(|| {
            // SAFETY: the game's flags, in and out.
            let peek = !flags.is_null() && unsafe { *flags } & MSG_PEEK as u32 != 0;
            let place = wsabuf(bufs, count).filter(|_| !peek);
            if result == 0 {
                let n = if got.is_null() { 0 } else { unsafe { *got as usize } };
                let (buf, cap) = place.unwrap_or((0, 0));
                heard(s, from, buf, n.min(cap));
                // Done at once: what came is in the buffer now.
                if let (Some((buf, cap)), false) = (place, got.is_null()) {
                    // SAFETY: the game's count of bytes received.
                    let n = unsafe { *got } as usize;
                    if let Some(m) = rewrite(s, from, buf, n, cap) {
                        unsafe { *got = m as u32 };
                        if !ov.is_null() {
                            set_done(ov, m);
                        }
                    }
                }
            } else if !ov.is_null() && !from.is_null() && is_peer_socket(s) {
                // Under way (or failed, then never completed: replaced by the next one).
                let (buf, cap) = place.unwrap_or((0, 0));
                let mut pending = PENDING.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                let pending = pending.get_or_insert_with(HashMap::new);
                if pending.len() < 64 || pending.contains_key(&(ov as usize)) {
                    pending.insert(ov as usize, Recv { from: from as usize, buf, cap });
                }
            }
        });
        result
    }

    fn wsa_get_overlapped_result(s: Socket, ov: *const c_void, got: *mut u32, wait: i32, flags: *mut u32) -> i32 {
        let ok = unsafe { WsaGetOverlappedResult.call(s, ov, got, wait, flags) };
        if ok != 0 && !ov.is_null() {
            quietly(|| {
                let whole = SENDING
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .as_ref()
                    .and_then(|m| m.get(&(ov as usize)).map(|k| k.len));
                match whole {
                    Some(whole) => told_sent(got, ov.cast_mut(), whole),
                    None => completed(s, ov as usize, Some(got)),
                }
            });
        }
        ok
    }

    fn proc(module: windows_sys::Win32::Foundation::HMODULE, name: &std::ffi::CStr) -> Option<Proc> {
        unsafe { GetProcAddress(module, name.as_ptr().cast()) }
    }

    /// Hooks ws2_32's sends and receives, and starts the thread that writes what they saw.
    pub(crate) fn install(server: Option<String>) {
        let module = unsafe { GetModuleHandleA(c"ws2_32.dll".as_ptr().cast()) };
        if module.is_null() {
            error!("ws2_32.dll isn't loaded; the game's traffic with other players isn't logged");
            return;
        }
        let found = (
            proc(module, c"getsockname"),
            proc(module, c"sendto"),
            proc(module, c"recvfrom"),
            proc(module, c"WSASendTo"),
            proc(module, c"WSARecvFrom"),
            proc(module, c"WSAGetOverlappedResult"),
        );
        let (Some(gsn), Some(st), Some(rf), Some(wst), Some(wrf), Some(gor)) = found else {
            error!("ws2_32.dll lacks a send or receive call; the game's traffic with other players isn't logged");
            return;
        };
        // SAFETY: each is the ws2_32 function of that name, whose signature is the one given.
        let result = unsafe {
            let _ = GETSOCKNAME.set(std::mem::transmute::<Proc, GetSockNameFn>(gsn));
            SendTo
                .initialize(std::mem::transmute::<Proc, SendToFn>(st), send_to)
                .and_then(|h| h.enable())
                .and_then(|()| RecvFrom.initialize(std::mem::transmute::<Proc, RecvFromFn>(rf), recv_from)?.enable())
                .and_then(|()| WsaSendTo.initialize(std::mem::transmute::<Proc, WsaSendToFn>(wst), wsa_send_to)?.enable())
                .and_then(|()| WsaRecvFrom.initialize(std::mem::transmute::<Proc, WsaRecvFromFn>(wrf), wsa_recv_from)?.enable())
                .and_then(|()| {
                    WsaGetOverlappedResult
                        .initialize(std::mem::transmute::<Proc, GetOverlappedResultFn>(gor), wsa_get_overlapped_result)?
                        .enable()
                })
        };
        if let Err(e) = result {
            error!("Couldn't hook the game's sends and receives; its traffic with other players isn't logged: {e}");
            return;
        }
        std::thread::spawn(move || watch(server));
    }

    /// The server's own UDP addresses (not players), and its IP (other ports there are the
    /// relay), found again until known.
    struct Server {
        name: Option<String>,
        own: Vec<SocketAddrV4>,
        ip: Option<Ipv4Addr>,
        next_try: Instant,
    }

    impl Server {
        /// Looks the server's address up (quickly, by name) and then its own ports (from its
        /// info, which may take a while or fail: tried again a minute later).
        fn refresh(&mut self) {
            let Some(name) = self.name.clone() else {
                return;
            };
            if self.ip.is_none() {
                use std::net::ToSocketAddrs;
                let host = crosscom_client_common::http::address(&name).0;
                self.ip = (host.as_str(), 0).to_socket_addrs().ok().and_then(|mut a| {
                    a.find_map(|a| match a {
                        SocketAddr::V4(a) => Some(*a.ip()),
                        SocketAddr::V6(_) => None,
                    })
                });
            }
            if !self.own.is_empty() || Instant::now() < self.next_try {
                return;
            }
            match crosscom_client_net::check::server_udp(&name) {
                Ok(addresses) => {
                    self.own = addresses
                        .into_iter()
                        .filter_map(|a| match a {
                            SocketAddr::V4(a) => Some(a),
                            SocketAddr::V6(_) => None,
                        })
                        .collect();
                    self.ip = self.own.first().map(|a| *a.ip()).or(self.ip);
                }
                Err(_) => self.next_try = Instant::now() + Duration::from_secs(60),
            }
        }

        /// Whether `peer` is the server itself (its sign-in ports, where the game's address
        /// echo goes), not a player. Until its ports are known, anything at its address is
        /// taken for it: the relay only carries players once they're in a lobby.
        fn is_server(&self, peer: SocketAddrV4) -> bool {
            self.own.contains(&peer) || (self.own.is_empty() && Some(*peer.ip()) == self.ip)
        }

        fn who(&self, peer: SocketAddrV4) -> String {
            if Some(*peer.ip()) == self.ip && peer.port() == crosscom_client_net::keep::GAME_PEER_PORT {
                format!("{peer} (the player hosting the server, on its PC)")
            } else if Some(*peer.ip()) == self.ip {
                format!("{peer} (a player, through the server's relay)")
            } else {
                peer.to_string()
            }
        }
    }

    /// Writes what the game's socket did, and the lobby and match it was in, as they change.
    fn watch(server: Option<String>) {
        let mut server = Server {
            name: server,
            own: Vec::new(),
            ip: None,
            next_try: Instant::now(),
        };
        let mut stage = crate::lobby::Stage::Menus;
        // A stage is logged once it has held for a second look: the game writes a lobby's sizes
        // in steps (the client then sets its minimum), which would log each step.
        let mut seen = stage;
        let mut said = (0, 0);
        let mut said_at: Option<Instant> = None;
        loop {
            std::thread::sleep(Duration::from_secs(1));
            server.refresh();
            {
                let mut t = TRACKER.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                t.get_or_insert_with(Tracker::default).set_server(server.ip);
            }
            let now = crate::lobby::stage();
            let held = now == seen;
            seen = now;
            if held && now != stage {
                info!("{}", now.describe());
                // Out of the menus into a Quick Match lobby of its own: the search found none.
                let hosts_quick_match = matches!(now, crate::lobby::Stage::Lobby(l) if l.host && l.kind == crate::lobby::Kind::QuickMatch);
                if stage == crate::lobby::Stage::Menus && hosts_quick_match {
                    crate::overlay::hosting_after_a_search();
                }
                stage = now;
            }
            let events = {
                let mut t = TRACKER.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                let Some(t) = t.as_mut() else { continue };
                t.tick(Instant::now())
            };
            for event in events.iter().filter(|e| !server.is_server(peer_of(e))) {
                if matches!(event, super::Event::Packet { .. }) {
                    log::debug!("{}", super::line(event, |p| server.who(p)));
                } else {
                    info!("{}", super::line(event, |p| server.who(p)));
                }
            }
            // Large packets in pieces: said the first time, then once a minute while it goes on.
            let pieces = (SPLIT.load(Ordering::Relaxed), JOINED.load(Ordering::Relaxed));
            if pieces != said && said_at.is_none_or(|at| at.elapsed() >= Duration::from_secs(60)) {
                info!(
                    "Large packets between players: {} sent in pieces, {} put back together (some connections drop packets over {} bytes)",
                    pieces.0,
                    pieces.1,
                    crate::split::MAX_DATAGRAM
                );
                said = pieces;
                said_at = Some(Instant::now());
            }
        }
    }

    fn peer_of(event: &super::Event) -> SocketAddrV4 {
        use super::Event;
        match *event {
            Event::Trying { peer, .. }
            | Event::Answered { peer, .. }
            | Event::NoAnswer { peer, .. }
            | Event::Quiet { peer, .. }
            | Event::Back { peer, .. }
            | Event::Done { peer, .. }
            | Event::FirstPacket { peer, .. }
            | Event::Packet { peer, .. }
            | Event::Stopped { peer, .. } => peer,
        }
    }
}

#[cfg(windows)]
pub(crate) use hooks::install;

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: &str) -> SocketAddrV4 {
        s.parse().unwrap()
    }

    #[test]
    fn a_player_who_answers_then_goes_quiet() {
        let mut t = Tracker::default();
        let start = Instant::now();
        let peer = at("203.0.113.7:2346");
        t.sent(peer, start, &[], 20);
        assert_eq!(t.tick(start), vec![Event::Trying { peer, heard_first: false }]);
        t.sent(peer, start + Duration::from_millis(500), &[], 20);
        t.heard(peer, start + Duration::from_secs(1), &[], 20);
        assert_eq!(
            t.tick(start + Duration::from_secs(1)),
            vec![Event::Answered {
                peer,
                after: Duration::from_secs(1)
            }]
        );
        for i in 2..30 {
            t.heard(peer, start + Duration::from_secs(i), &[], 20);
        }
        assert_eq!(t.tick(start + Duration::from_secs(30)), vec![]);
        let quiet_at = start + Duration::from_secs(29) + QUIET;
        assert_eq!(
            t.tick(quiet_at),
            vec![Event::Quiet {
                peer,
                after: Duration::from_secs(28),
                quiet: QUIET
            }]
        );
        assert_eq!(t.tick(quiet_at + Duration::from_secs(1)), vec![], "said once");
        t.heard(peer, quiet_at + Duration::from_secs(2), &[], 20);
        assert_eq!(
            t.tick(quiet_at + Duration::from_secs(2)),
            vec![Event::Back {
                peer,
                gap: QUIET + Duration::from_secs(2)
            }]
        );
    }

    #[test]
    fn an_idle_link_pinging_every_ten_seconds_is_not_quiet() {
        let mut t = Tracker::default();
        let start = Instant::now();
        let peer = at("203.0.113.7:2346");
        t.sent(peer, start, &[], 20);
        t.heard(peer, start + Duration::from_secs(1), &[], 20);
        t.tick(start + Duration::from_secs(1));
        // Nothing but the game's own ping, every GAME_PING (and the game's answer to ours).
        let mut at_s = 1;
        for _ in 0..6 {
            at_s += GAME_PING.as_secs();
            for second in at_s - GAME_PING.as_secs() + 1..at_s {
                assert_eq!(t.tick(start + Duration::from_secs(second)), vec![], "no quiet line {second} s in");
            }
            t.heard(peer, start + Duration::from_secs(at_s), &[], 20);
        }
        assert!(QUIET > GAME_PING, "longer than the ping it is measured against");
        // A late ping (2 s) is within the margin too; a missed one is not.
        let last = start + Duration::from_secs(at_s);
        assert_eq!(t.tick(last + GAME_PING + Duration::from_secs(1)), vec![]);
        let said = t.tick(last + QUIET);
        assert!(matches!(said.as_slice(), [Event::Quiet { .. }]), "{said:?}");
    }

    #[test]
    fn a_player_who_never_answers() {
        let mut t = Tracker::default();
        let start = Instant::now();
        let peer = at("198.51.100.4:41000");
        for i in 0..20 {
            t.sent(peer, start + Duration::from_millis(500 * i), &[], 20);
        }
        t.tick(start);
        assert_eq!(t.tick(start + Duration::from_secs(9)), vec![]);
        assert_eq!(t.tick(start + NO_ANSWER), vec![Event::NoAnswer { peer, sent: 20, after: NO_ANSWER }]);
        assert_eq!(t.tick(start + NO_ANSWER + Duration::from_secs(1)), vec![], "said once");
        let last = start + Duration::from_millis(500 * 19);
        assert_eq!(
            t.tick(last + FORGET),
            vec![Event::Done {
                peer,
                sent: 20,
                heard: 0,
                lasted: Duration::from_millis(500 * 19),
                wire: Default::default(),
            }]
        );
        assert!(t.peers.is_empty());
    }

    #[test]
    fn a_player_who_sends_first_and_is_answered() {
        let mut t = Tracker::default();
        let start = Instant::now();
        let peer = at("192.0.2.9:2346");
        t.heard(peer, start, &[], 20);
        t.sent(peer, start + Duration::from_millis(100), &[], 20);
        t.heard(peer, start + Duration::from_millis(200), &[], 20);
        assert_eq!(
            t.tick(start + Duration::from_secs(1)),
            vec![Event::Trying { peer, heard_first: true }],
            "no answer to report: it sent first"
        );
    }

    #[test]
    fn the_servers_reachability_check_is_no_player() {
        let mut t = Tracker::default();
        t.set_server(Some("144.202.110.74".parse().unwrap()));
        let now = Instant::now();
        let check = at("144.202.110.74:52024");
        let mut probe = [0xa5, 0, 0xe8, 0xaa, 0xaa, 0x3a, 0xa2, 0x75, 2, 0, 0, 0, 0, 0];
        t.heard(check, now, &probe, 14);
        probe[1] = 1;
        t.sent(check, now + Duration::from_millis(50), &probe, 14);
        probe[1] = 0;
        t.heard(check, now + Duration::from_millis(90), &probe, 14);
        assert_eq!(t.tick(now + NO_ANSWER), vec![], "the server's check, answered by the game");
        assert!(t.knows(check), "its answer isn't a first send to a new peer");
        // A player through the relay: the game sends to its relay URL first.
        let relayed = at("144.202.110.74:21300");
        t.sent(relayed, now, &[], 20);
        t.heard(relayed, now + Duration::from_millis(80), &[], 20);
        assert_eq!(
            t.tick(now + Duration::from_secs(1)),
            vec![
                Event::Trying {
                    peer: relayed,
                    heard_first: false
                },
                Event::Answered {
                    peer: relayed,
                    after: Duration::from_millis(80)
                }
            ]
        );
    }

    #[test]
    fn a_relay_on_the_servers_address_that_sent_first_is_a_player() {
        let mut t = Tracker::default();
        t.set_server(Some("144.202.110.74".parse().unwrap()));
        let start = Instant::now();
        let relay = at("144.202.110.74:21032");
        // The relay forwards the other game's message before this game has sent there: a message
        // isn't the server's reachability check (a probe), so the player is counted from the start.
        t.heard(relay, start, &message(11), 20);
        assert!(t.peers.contains_key(&relay), "not held as a server check");
        assert!(!t.checks.contains(&relay));
        t.sent(relay, start + Duration::from_millis(300), &message(8), 17);
        let events = t.tick(start + Duration::from_secs(1));
        assert!(events.contains(&Event::Trying { peer: relay, heard_first: true }), "{events:?}");
        assert_eq!(events.iter().filter(|e| matches!(e, Event::FirstPacket { .. })).count(), 2, "{events:?}");
        assert!(t.knows(relay), "later sends to it are no longer first sends");
    }

    #[test]
    fn a_server_check_that_turns_out_to_be_a_relay_is_a_player() {
        let mut t = Tracker::default();
        t.set_server(Some("144.202.110.74".parse().unwrap()));
        let start = Instant::now();
        let relay = at("144.202.110.74:21032");
        let probe = [0xa5, 0, 0xe8, 0xaa, 0xaa, 0x3a, 0xa2, 0x75, 2, 0, 0, 0, 0, 0];
        // A probe first looks like the server's check: the game's answer to it is left out.
        t.heard(relay, start, &probe, 14);
        t.sent(relay, start + Duration::from_millis(50), &probe, 14);
        assert!(t.checks.contains(&relay));
        assert_eq!(t.tick(start + Duration::from_millis(100)), vec![]);
        // A message arrives from it: it's a player through a relay on the server's own machine.
        t.heard(relay, start + Duration::from_millis(200), &message(11), 20);
        assert!(t.peers.contains_key(&relay));
        assert!(!t.checks.contains(&relay));
        t.sent(relay, start + Duration::from_millis(300), &message(11), 20);
        let events = t.tick(start + Duration::from_secs(1));
        assert!(events.contains(&Event::Trying { peer: relay, heard_first: true }), "{events:?}");
        assert_eq!(events.iter().filter(|e| matches!(e, Event::FirstPacket { .. })).count(), 2, "{events:?}");
    }

    #[test]
    fn a_message_sent_to_a_server_check_address_shows_a_player_through_its_relay() {
        let mut t = Tracker::default();
        t.set_server(Some("144.202.110.74".parse().unwrap()));
        let start = Instant::now();
        let relay = at("144.202.110.74:21032");
        let probe = [0xa5, 0, 0xe8, 0xaa, 0xaa, 0x3a, 0xa2, 0x75, 2, 0, 0, 0, 0, 0];
        t.heard(relay, start, &probe, 14);
        assert!(t.checks.contains(&relay));
        t.sent(relay, start + Duration::from_millis(100), &message(11), 20);
        assert!(t.peers.contains_key(&relay));
        assert!(!t.checks.contains(&relay));
        let events = t.tick(start + Duration::from_secs(1));
        assert!(events.contains(&Event::Trying { peer: relay, heard_first: false }), "{events:?}");
        assert!(t.knows(relay));
    }

    /// A message between games of `body` bytes after its 9-byte head (see `wire.rs`).
    fn message(body: u32) -> Vec<u8> {
        let mut p = vec![0xd5, 0x03, 0x54, 0x01];
        p.extend_from_slice(&body.to_le_bytes());
        p.extend_from_slice(&[0x5a; 16]);
        p
    }

    #[test]
    fn says_which_game_stopped_sending_first() {
        let mut t = Tracker::default();
        let start = Instant::now();
        let peer = at("203.0.113.7:21034");
        let s = |ms: u64| start + Duration::from_millis(ms);
        let probe = [0xa5, 0, 0xe8, 0xaa, 0xaa, 0x3a, 0xa2, 0x75, 2, 0, 0, 0, 0, 0];
        t.sent(peer, s(0), &probe, 14);
        let mut answer = probe;
        answer[1] = 1;
        t.heard(peer, s(400), &answer, 14);
        let events = t.tick(s(400));
        assert!(
            events
                .iter()
                .any(|e| matches!(e, Event::FirstPacket { sent: true, bytes, .. } if bytes == "a5 00 e8 aa aa 3a a2 75 02 00 00 00")),
            "{events:?}"
        );
        assert_eq!(events.iter().filter(|e| matches!(e, Event::Packet { .. })).count(), 2, "{events:?}");
        // Messages both ways; then this game stops, and the other a second and a half later.
        t.sent(peer, s(600), &message(11), 20);
        t.heard(peer, s(1000), &message(16), 25);
        t.sent(peer, s(2100), &message(7), 16);
        t.heard(peer, s(2200), &message(7), 16);
        t.heard(peer, s(3700), &message(5), 14);
        assert!(!t.tick(s(5000)).iter().any(|e| matches!(e, Event::Stopped { .. })), "not yet");
        let events = t.tick(s(6700));
        let stopped = events.iter().find(|e| matches!(e, Event::Stopped { .. })).expect("stopped");
        assert_eq!(
            line(stopped, |p| p.to_string()),
            "Peer 203.0.113.7:21034: messages stopped after 3.1 s: this game stopped sending first, 1.6 s before the other. \
             Sent 2 messages (36 bytes), 1 probes; received 3 messages (55 bytes), 1 probes. \
             Last seconds (sent / received): -3 s 1m 20b 1p / 1p; -2 s - / 1m 25b; -1 s 1m 16b / 1m 16b; -0 s - / 1m 14b"
        );
        assert!(!t.tick(s(7000)).iter().any(|e| matches!(e, Event::Stopped { .. })), "said once");
        // Messages again: a later stop is said too.
        t.heard(peer, s(8000), &message(7), 16);
        t.sent(peer, s(8100), &message(7), 16);
        assert!(t.tick(s(11_200)).iter().any(|e| matches!(e, Event::Stopped { this_game_first: false, .. })));
    }

    #[test]
    fn strangers_are_bounded() {
        let mut t = Tracker::default();
        let now = Instant::now();
        for i in 0..200u16 {
            t.heard(SocketAddrV4::new(std::net::Ipv4Addr::new(192, 0, 2, 1), 1000 + i), now, &[], 20);
        }
        assert_eq!(t.peers.len(), MAX_PEERS);
    }

    #[test]
    fn lines_say_what_happened() {
        let peer = at("203.0.113.7:2346");
        let who = |p: SocketAddrV4| p.to_string();
        assert_eq!(
            line(
                &Event::NoAnswer {
                    peer: at("192.168.2.154:2346"),
                    sent: 10,
                    after: Duration::from_secs(10)
                },
                who
            ),
            "Peer 192.168.2.154:2346: no answer after 10.0 s (10 packets sent) at its address on its own network, which only players on that network reach"
        );
        assert_eq!(
            line(
                &Event::NoAnswer {
                    peer,
                    sent: 12,
                    after: Duration::from_secs(10)
                },
                who
            ),
            "Peer 203.0.113.7:2346: no answer after 10.0 s (12 packets sent): the routers between don't let its packets through"
        );
        assert_eq!(
            line(
                &Event::Done {
                    peer,
                    sent: 5,
                    heard: 3,
                    lasted: Duration::from_secs(125),
                    wire: Default::default(),
                },
                who
            ),
            "Peer 203.0.113.7:2346: done (5 packets sent, 3 received, over 2 min 5 s)"
        );
    }
}
