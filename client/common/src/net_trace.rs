//! Why a host's game refuses a joiner: where its refusals are in the game's exe, and the words for
//! them in the log (`net_trace` in the client DLL does the tracing).
//!
//! A joiner the host's game turns away is sent one message ("you are removed", with a code), and
//! the joiner's menus then show a reason for it. The code is sent from a few places of the host's
//! session code, each depending on state that only the host's game keeps (its count of open
//! slots, its closed flag, its table of reservations, the member it expects a message from). To
//! see which fired, and with what state, the game's code is watched at the places below, each
//! found by its bytes (the exe has two builds, DirectX 11 and 9, which differ; the DirectX 11
//! one comes in copies that differ by a patch of their own, so no address is taken as given) and
//! only when found exactly once. A place that isn't found is left out, and the rest still run.
//!
//! The patterns say what the code does, in the words of the notes they come from; `??` stands for
//! an address the loader may move. Nothing of the game is stored here but these bytes.

use crate::quick_match::address_at;
use crate::quick_match::find_all;
use crate::quick_match::Pattern;

/// Which build of the exe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Build {
    Dx11,
    Dx9,
}

impl Build {
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Dx11 => "DirectX 11",
            Self::Dx9 => "DirectX 9",
        }
    }
}

/// A register a function is given its session in (the exe's own conventions differ by build).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Register {
    Eax,
    Ecx,
    Esi,
}

/// The peer-send helper: sends a message by id to a peer slot (`push ebp; mov ebp, esp; sub esp,
/// 0x24; mov [ebp-0x24], ecx; mov byte [ebp-1], 0`, then reading the connection's size limit).
/// The same bytes are in both builds.
const SEND: Pattern = "55 8B EC 83 EC 24 89 4D DC C6 45 FF 00 8B 45 DC 8B 48 08 66 8B 51 04 66 89 55 EE";
/// DirectX 9 only: the session's own send (id, data, length, peer slot, two flags), which calls the
/// helper above, so the helper's caller is always this and not the sender. Starts `push ecx; mov
/// eax, ecx; mov ecx, [eax+0x20]; test ecx, ecx; jz`, then reads a flag and a per-peer byte.
const SEND_WRAPPER_DX9: Pattern = "51 8B C1 8B 48 20 85 C9 74 47 80 7C 24 1C 00 0F B6 54 24 14 8A 44 02 28 88 04 24";
/// A peer has connected to the session (event 1), where it is refused for being full or closed:
/// the session in EAX (DirectX 11) or ECX (DirectX 9), the peer's slot on the stack. It reads the
/// host test (+0x19a4, +0x3504), the party's group byte (0xff), then the member count against the
/// maximum and the closed flag.
const CONNECTED_DX11: Pattern = "51 8B 88 A4 19 00 00 85 C9 74 6F 80 B9 04 35 00 00 00 75 66 8B 0D ?? ?? ?? ?? 85 C9 74 09 80 B9 44 01 00 00 FF 75 53";
const CONNECTED_DX9: Pattern = "51 8B C1 8B 90 A4 19 00 00 8D 88 84 19 00 00 85 D2 74 62 80 BA 04 35 00 00 00 75 59 8B 15 ?? ?? ?? ?? 85 D2 74 09 80 BA 44 01 00 00 FF 75 46";
/// Where the party object's address is kept, as that function's code reads it (offsets of the
/// operand in the patterns).
const CONNECTED_PARTY_DX11: usize = 22;
const CONNECTED_PARTY_DX9: usize = 30;
/// The check of a join request's slot: the open-slot counter, the reservation table, and the
/// answer in AL (0: refused). The session is in ESI (DirectX 11) or ECX (DirectX 9), the joiner's
/// group byte on the stack.
const ACCEPT_DX11: Pattern = "A1 ?? ?? ?? ?? 83 78 24 00 53 8A 5C 24 08 74 0E 8B 40 24 8B 10 8B C8 8B 42 10 FF D0 EB 0E 8B 40 20 85 C0 74 0B 8B C8 E8 ?? ?? ?? ?? 84 C0 75 29";
const ACCEPT_DX9: Pattern = "53 56 8B F1 8B 0D ?? ?? ?? ?? 32 DB E8 ?? ?? ?? ?? 84 C0 75 18 8B 86 A8 1A 00 00 85 C0 76 75 48 89 86 A8 1A 00 00";
const ACCEPT_PARTY_DX11: usize = 1;
const ACCEPT_PARTY_DX9: usize = 6;
/// What a joiner's game does when the host removes it: stores the code the message carries as the
/// session's end code (+0x1ab0) and leaves.
const REMOVED_DX11: Pattern = "83 EC 0C 8B 44 24 10 56 8B F1 8B 08 8B 41 03 83 C1 03 57 8D 7C 24 08 89 86 B0 1A 00 00";
const REMOVED_DX9: Pattern = "8B 44 24 04 56 8B F1 8B 08 8B 41 03 83 C1 03 6A 03 6A 0E 89 86 B0 1A 00 00";
/// A message sent to a connection by its type (thiscall, four arguments); type 0 is the welcome
/// between the two games. The same in both builds.
const CONNECTION_SEND: Pattern = "55 8B EC 83 EC 18 89 4D F0 8B 4D F0 E8 ?? ?? ?? ?? 0F B6 C0 85 C0 75 11 8B 4D F0 C7 41 24 04 00 00 00 32 C0 E9 D8 00 00";
/// The host's accept of a pending connection: sends the welcome (type 0) to it. Its first lines
/// are `push ebp; mov ebp, esp; sub esp, 0x74; mov [ebp-0x6c], ecx; mov ecx, [ebp-0x6c]; call`,
/// then a test of the result and of a count at +0x3418. The same in both builds.
const HOST_ACCEPT: Pattern = "55 8B EC 83 EC 74 89 4D 94 8B 4D 94 E8 ?? ?? ?? ?? 0F B6 C0 85 C0 75 05 E9 2F 03 00 00 8B 4D 94 83 B9 18 34 00 00 00 75 05 E9 1E 03 00 00";
/// A joiner's game takes the host's welcome (the one it answers). The same in both builds.
const WELCOME: Pattern = "55 8B EC 83 EC 5C 89 4D A4 8B 45 08 8B 08 83 C1 03 51 8D 4D F8 E8 ?? ?? ?? ?? 8B 55 A4 8A 45 F8 88 82 3C 04 00 00";
/// DirectX 11 only: the getter of the party-service object (`cmp [x], 0; je; mov eax, [x]; mov
/// eax, [eax+0xec]`); its flag at +0x150 puts a host's slot counting in reservation mode.
const SERVICE_DX11: Pattern = "55 8B EC 83 3D ?? ?? ?? ?? 00 74 0D A1 ?? ?? ?? ?? 8B 80 EC 00 00 00 EB 02 33 C0 5D C3";
const SERVICE_OPERAND: usize = 5;
/// The function that opens the game's peer socket (called with the multiplexer in ECX, the
/// network object and its address block, `object + 0x50`, on the stack): its port is at +6 of the
/// block. Both builds.
const OPEN_SOCKET: Pattern = "55 8B EC 83 EC 24 89 4D DC 6A 11 6A 02 6A 02 FF 15 ?? ?? ?? ?? 89 45 F8 83 7D F8 FF 75 08 8B 45 F8 E9 B2 00 00 00 C6 45 FC 01";

/// How many bytes after a function's start the code that returns into it is (a little over its
/// size): the joiner's welcome handler, the host's accept, and the DirectX 9 session send.
pub const WELCOME_SPAN: usize = 0x130;
pub const HOST_ACCEPT_SPAN: usize = 0x360;
pub const WRAPPER_SPAN: usize = 0x60;

/// Where the places are, as addresses in the exe as loaded, and the words of what wasn't found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Points {
    pub build: Build,
    pub send: Option<usize>,
    pub send_wrapper: Option<usize>,
    pub connected: Option<usize>,
    pub accept: Option<usize>,
    pub removed: Option<usize>,
    pub connection_send: Option<usize>,
    pub welcome: Option<usize>,
    pub host_accept: Option<usize>,
    pub open_socket: Option<usize>,
    /// Where the game keeps the address of its party object, and of its party-service object.
    pub party_at: Option<u32>,
    pub service_at: Option<u32>,
    /// Which places weren't found (or found twice), for the log.
    pub missing: Vec<String>,
}

impl Points {
    /// The register the session is in on entering the connected check, and the join request's
    /// slot check.
    #[must_use]
    pub fn session_registers(&self) -> (Register, Register) {
        match self.build {
            Build::Dx11 => (Register::Eax, Register::Esi),
            Build::Dx9 => (Register::Ecx, Register::Ecx),
        }
    }
}

/// Every place `pattern` is found in the `sections` (each an address and its bytes).
fn find(sections: &[(usize, &[u8])], pattern: Pattern) -> Vec<usize> {
    sections.iter().flat_map(|(at, bytes)| find_all(bytes, pattern).into_iter().map(move |i| at + i)).collect()
}

/// `address` of `pattern`, if it's there exactly once; else why not, in `missing`.
fn once(sections: &[(usize, &[u8])], pattern: Pattern, what: &str, missing: &mut Vec<String>) -> Option<usize> {
    match find(sections, pattern).as_slice() {
        [at] => Some(*at),
        [] => {
            missing.push(format!("{what}: not found"));
            None
        }
        _ => {
            missing.push(format!("{what}: found more than once"));
            None
        }
    }
}

/// The operand `at + operand` of the pattern found at `found`, from the `sections`.
fn operand(sections: &[(usize, &[u8])], found: usize, operand: usize) -> Option<u32> {
    sections
        .iter()
        .find(|(at, bytes)| found >= *at && found + operand + 4 <= at + bytes.len())
        .map(|(at, bytes)| address_at(bytes, found - at + operand))
}

/// Finds the places in the exe's code `sections`, each the address it's loaded at and its bytes.
///
/// # Errors
/// The exe is neither build (its session code isn't found), so nothing is traced.
pub fn locate(sections: &[(usize, &[u8])]) -> Result<Points, String> {
    let dx11 = find(sections, CONNECTED_DX11);
    let dx9 = find(sections, CONNECTED_DX9);
    let build = match (dx11.len(), dx9.len()) {
        (1, 0) => Build::Dx11,
        (0, 1) => Build::Dx9,
        (0, 0) => return Err("not a build known: the session's connect check isn't there".into()),
        _ => return Err("the session's connect check is there more than once".into()),
    };
    let mut missing = Vec::new();
    let m = &mut missing;
    let dx11_only = build == Build::Dx11;
    let (connected, accept, removed, party_pattern) = if dx11_only {
        (
            dx11.first().copied(),
            once(sections, ACCEPT_DX11, "join request's slot check", m),
            once(sections, REMOVED_DX11, "removal message received", m),
            (CONNECTED_PARTY_DX11, ACCEPT_PARTY_DX11),
        )
    } else {
        (
            dx9.first().copied(),
            once(sections, ACCEPT_DX9, "join request's slot check", m),
            once(sections, REMOVED_DX9, "removal message received", m),
            (CONNECTED_PARTY_DX9, ACCEPT_PARTY_DX9),
        )
    };
    let party_at = connected.and_then(|at| operand(sections, at, party_pattern.0));
    let party_from_accept = accept.and_then(|at| operand(sections, at, party_pattern.1));
    // Both read the party object's address from the same place; one that disagrees is a bad find.
    let party_at = match (party_at, party_from_accept) {
        (Some(a), Some(b)) if a != b => {
            m.push("the party object: the two places that name it disagree".into());
            None
        }
        (a, b) => a.or(b),
    };
    let service = if dx11_only { once(sections, SERVICE_DX11, "party service getter", m) } else { None };
    let service_at = service.and_then(|at| operand(sections, at, SERVICE_OPERAND));
    Ok(Points {
        build,
        send: once(sections, SEND, "peer send", m),
        send_wrapper: if dx11_only { None } else { once(sections, SEND_WRAPPER_DX9, "session send", m) },
        connected,
        accept,
        removed,
        connection_send: once(sections, CONNECTION_SEND, "connection send", m),
        welcome: once(sections, WELCOME, "welcome taken", m),
        host_accept: once(sections, HOST_ACCEPT, "host's accept of a connection", m),
        open_socket: once(sections, OPEN_SOCKET, "peer socket opened", m),
        party_at,
        service_at,
        missing,
    })
}

/// The retail exe's address of the connect check, which the sender names below are for (the
/// builds' other code is at its addresses only when this is).
const KNOWN_CONNECTED: [(Build, u32); 2] = [(Build::Dx11, 0x00a5_3510), (Build::Dx9, 0x0075_ea70)];

/// Which part of the session code sent a message, by the address the send returns to (as the
/// retail exe has it; `connected` is the connect check's address as loaded, `base_delta` how far
/// the exe was loaded from where it asks to be). Only for a build laid out as the one these were
/// read from.
#[must_use]
pub fn sender(build: Build, connected: usize, base_delta: usize, returns_to: usize) -> Option<&'static str> {
    let known = KNOWN_CONNECTED.iter().find(|(b, _)| *b == build)?.1 as usize;
    if connected.wrapping_sub(base_delta) != known {
        return None;
    }
    let at = u32::try_from(returns_to.wrapping_sub(base_delta)).ok()?;
    Some(match (build, at) {
        (Build::Dx11, 0x00a5_358a) => "the connect check (full or closed)",
        (Build::Dx11, 0x00a5_87a0 | 0x00a5_87fe) => "the join request (no open slot or reservation)",
        (Build::Dx11, 0x00a5_724c) => "the URL list from an unexpected member",
        (Build::Dx11, 0x00a5_89a7) => "the clean-up after a host change (not a member)",
        (Build::Dx11, 0x00a5_e950) => "the console's kick command",
        (Build::Dx9, 0x0075_eae4) => "the connect check (full or closed)",
        (Build::Dx9, 0x0076_2cff) => "the join request (probably the full case; not confirmed)",
        (Build::Dx9, 0x0076_5681) => "the URL list from an unexpected member",
        _ => return None,
    })
}

/// What a host's session keeps that decides a refusal, copied when one happens. Plain numbers, so
/// the log's line for it can be made and tested without the game.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Session {
    /// Open slots left (+0x1aa8), the most players (+0x1978) and the members now (+0x18bc).
    pub open_slots: u32,
    pub most: u32,
    pub members: u32,
    /// The closed flag (+0x19fc), whether this game is a server host (+0x19a4 set), and whether
    /// the lobby is advertised (+0x19f8 set).
    pub closed: bool,
    pub host: bool,
    pub advertised: bool,
    /// The member a message is expected from: the token byte (+0x1acd), the queue's head (+0x1acc)
    /// and the game's own connection index (+0x19f4).
    pub token: u8,
    pub head: u8,
    pub own_index: u32,
    /// The end code the session last had (+0x1ab0).
    pub end_code: u32,
    /// The reservation table (+0x1a2c): 16 entries of 8 bytes: the group id, the slots reserved
    /// for it, the slots in use, and a tick of expiry (not said).
    pub table: [[u8; 8]; 16],
    /// The party object's group byte (+0x144), if there is a party object, and whether the
    /// party-service flag is set (None: not known on this build).
    pub party_group: Option<u8>,
    pub party_service: Option<bool>,
}

/// How many words a [`Session`] takes in a ring of events (`to_words`).
pub const SESSION_WORDS: usize = 8 + 32;

impl Session {
    /// The fields as plain words, to carry them from the game's thread to the log's.
    #[must_use]
    pub fn to_words(&self) -> [u32; SESSION_WORDS] {
        let mut w = [0u32; SESSION_WORDS];
        w[0] = self.open_slots;
        w[1] = self.most;
        w[2] = self.members;
        w[3] = u32::from(self.closed)
            | u32::from(self.host) << 1
            | u32::from(self.advertised) << 2
            | u32::from(self.party_group.is_some()) << 3
            | u32::from(self.party_service.is_some()) << 4
            | u32::from(self.party_service == Some(true)) << 5;
        w[4] = self.own_index;
        w[5] = self.end_code;
        w[6] = u32::from(self.token) | u32::from(self.head) << 8 | u32::from(self.party_group.unwrap_or(0)) << 16;
        for (i, e) in self.table.iter().enumerate() {
            w[8 + i * 2] = u32::from_le_bytes([e[0], e[1], e[2], e[3]]);
            w[9 + i * 2] = u32::from_le_bytes([e[4], e[5], e[6], e[7]]);
        }
        w
    }

    /// The inverse of [`Session::to_words`].
    #[must_use]
    pub fn from_words(w: &[u32; SESSION_WORDS]) -> Self {
        let mut table = [[0u8; 8]; 16];
        for (i, e) in table.iter_mut().enumerate() {
            e[..4].copy_from_slice(&w[8 + i * 2].to_le_bytes());
            e[4..].copy_from_slice(&w[9 + i * 2].to_le_bytes());
        }
        Self {
            open_slots: w[0],
            most: w[1],
            members: w[2],
            closed: w[3] & 1 != 0,
            host: w[3] & 2 != 0,
            advertised: w[3] & 4 != 0,
            party_group: (w[3] & 8 != 0).then_some((w[6] >> 16) as u8),
            party_service: (w[3] & 16 != 0).then_some(w[3] & 32 != 0),
            own_index: w[4],
            end_code: w[5],
            token: w[6] as u8,
            head: (w[6] >> 8) as u8,
            table,
        }
    }

    /// The fields as the log says them.
    #[must_use]
    pub fn describe(&self) -> String {
        let reservations: Vec<String> = self
            .table
            .iter()
            .enumerate()
            .filter(|(_, e)| e[1] != 0 || e[2] != 0 || (e[0] != 0xff && e[0] != 0))
            .map(|(i, e)| format!("[{i}] id {:#04x} reserved {} used {}", e[0], e[1], e[2]))
            .collect();
        let party = match self.party_group {
            Some(g) => format!("party group {g:#04x}"),
            None => "no party object".into(),
        };
        let service = match self.party_service {
            Some(true) => ", party service on (slots counted by reservation)",
            Some(false) => ", party service off",
            None => "",
        };
        format!(
            "open slots {}, most {}, members {}, closed {}, server host {}, advertised {}, expected sender: token {:#04x} head {:#04x} (own index {}), end code {}, {party}{service}, reservations {}",
            self.open_slots,
            self.most,
            self.members,
            yes(self.closed),
            yes(self.host),
            yes(self.advertised),
            self.token,
            self.head,
            self.own_index,
            self.end_code,
            if reservations.is_empty() { "none".to_owned() } else { reservations.join(", ") },
        )
    }
}

fn yes(b: bool) -> &'static str {
    if b {
        "yes"
    } else {
        "no"
    }
}

/// The line for one message sent with the removal id.
#[must_use]
pub fn removal_line(code: u32, slot: u8, sender: Option<&str>, from: usize, at_ms: u64, session: Option<&Session>) -> String {
    let who = sender.map_or_else(|| format!("the code that returns to {from:#x} (not named)"), |s| format!("{s} (returning to {from:#x})"));
    let state = session.map_or_else(|| "its session isn't known yet".to_owned(), Session::describe);
    format!("The game sent a \"you are removed\" message: code {code} to peer slot {slot}, by {who}, {at_ms} ms into the run; the host's session: {state}")
}

/// The line for a join request the slot check refused.
#[must_use]
pub fn refused_line(group: u8, at_ms: u64, session: &Session) -> String {
    format!(
        "The game's slot check refused a joiner: group byte {group:#04x}, {at_ms} ms into the run; the host's session: {}",
        session.describe()
    )
}

/// A joiner's game was removed by the host.
#[must_use]
pub fn removed_line(code: Option<u32>, at_ms: u64) -> String {
    match code {
        Some(code) => format!("The host's game removed this game from its lobby: code {code}, {at_ms} ms into the run (code 3 is shown as the menus' reason 10)"),
        None => format!("The host's game removed this game from its lobby (its code couldn't be read), {at_ms} ms into the run"),
    }
}

/// A peer connected to this game's session.
#[must_use]
pub fn connected_line(slot: u8, at_ms: u64) -> String {
    format!("Handshake: a peer connected to the session in slot {slot}, {at_ms} ms into the run")
}

/// The welcome was sent to a connection (`answer`: the joiner's reply to it, else the host's own).
#[must_use]
pub fn welcome_sent_line(answer: bool, sent: bool, connection: u32, since_ms: Option<u64>, at_ms: u64) -> String {
    let what = if answer { "the joiner's answer to the welcome" } else { "the host's welcome" };
    let result = if sent { "sent" } else { "not sent (the connection wasn't ready)" };
    format!("Handshake: {what} {result} (connection {connection:#x}), {at_ms} ms into the run{}", since(since_ms))
}

/// The host's welcome reached this joiner.
#[must_use]
pub fn welcome_taken_line(connection: u32, since_ms: Option<u64>, at_ms: u64) -> String {
    format!(
        "Handshake: the host's welcome reached this game (connection {connection:#x}), {at_ms} ms into the run{}",
        since(since_ms)
    )
}

fn since(ms: Option<u64>) -> String {
    ms.map_or_else(String::new, |ms| format!(" ({ms} ms after the last handshake step)"))
}

/// One line of what messages the game has sent, by id: (id, how many, bytes of data in all).
#[must_use]
pub fn messages_line(counts: &[(u8, u64, u64)], closing: bool, secs: u64) -> String {
    let mut line = String::new();
    let _ = write_messages(&mut line, counts, closing, secs);
    line
}

/// [`messages_line`] into `out`, which needn't allocate (the line when the game closes is written
/// where nothing may be waited for).
///
/// # Errors
/// `out` fails (a buffer that is full).
pub fn write_messages(out: &mut impl std::fmt::Write, counts: &[(u8, u64, u64)], closing: bool, secs: u64) -> std::fmt::Result {
    let total: u64 = counts.iter().map(|c| c.1).sum();
    let bytes: u64 = counts.iter().map(|c| c.2).sum();
    let when = if closing { "when the game closed, after" } else { "after" };
    write!(
        out,
        "Messages the game sent to its peers, by id (how many / bytes of data), {when} {secs} s: {total} in all, {bytes} B:"
    )?;
    for (n, (id, count, size)) in counts.iter().enumerate() {
        write!(out, "{} {id:#04x}: {count} / {size} B", if n == 0 { "" } else { "," })?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quick_match::bytes;

    fn fill(pattern: Pattern, wild: u8) -> Vec<u8> {
        bytes(pattern).iter().map(|b| b.unwrap_or(wild)).collect()
    }

    /// An exe's code made of the patterns of `build`, apart by padding, as (address, bytes).
    fn exe(build: Build, drop: &[&str]) -> Vec<u8> {
        let all: Vec<(&str, Pattern, bool)> = vec![
            ("send", SEND, true),
            ("wrapper", SEND_WRAPPER_DX9, build == Build::Dx9),
            ("connected", if build == Build::Dx11 { CONNECTED_DX11 } else { CONNECTED_DX9 }, true),
            ("accept", if build == Build::Dx11 { ACCEPT_DX11 } else { ACCEPT_DX9 }, true),
            ("removed", if build == Build::Dx11 { REMOVED_DX11 } else { REMOVED_DX9 }, true),
            ("connection", CONNECTION_SEND, true),
            ("welcome", WELCOME, true),
            ("accepting", HOST_ACCEPT, true),
            ("service", SERVICE_DX11, build == Build::Dx11),
            ("socket", OPEN_SOCKET, true),
        ];
        let mut code = Vec::new();
        for (name, pattern, there) in all {
            if there && !drop.contains(&name) {
                let mut f = fill(pattern, 0x11);
                if name == "connected" || name == "accept" {
                    let at = match (build, name) {
                        (Build::Dx11, "connected") => CONNECTED_PARTY_DX11,
                        (Build::Dx9, "connected") => CONNECTED_PARTY_DX9,
                        (Build::Dx11, _) => ACCEPT_PARTY_DX11,
                        (Build::Dx9, _) => ACCEPT_PARTY_DX9,
                    };
                    f[at..at + 4].copy_from_slice(&0x00fe_9cc4u32.to_le_bytes());
                }
                if name == "service" {
                    f[SERVICE_OPERAND..SERVICE_OPERAND + 4].copy_from_slice(&0x00fc_778cu32.to_le_bytes());
                }
                code.extend(f);
            }
            code.extend([0xCC; 16]);
        }
        code
    }

    #[test]
    fn finds_every_place_in_each_build() {
        let code = exe(Build::Dx11, &[]);
        let points = locate(&[(0x40_1000, &code)]).unwrap();
        assert_eq!(points.build, Build::Dx11);
        assert!(points.missing.is_empty(), "{:?}", points.missing);
        assert_eq!(points.send, Some(0x40_1000));
        assert_eq!(points.party_at, Some(0x00fe_9cc4));
        assert_eq!(points.service_at, Some(0x00fc_778c));
        assert_eq!(points.send_wrapper, None, "DirectX 9 only");
        assert_eq!(points.session_registers(), (Register::Eax, Register::Esi));

        let code = exe(Build::Dx9, &[]);
        let points = locate(&[(0x40_1000, &code)]).unwrap();
        assert_eq!(points.build, Build::Dx9);
        assert!(points.missing.is_empty(), "{:?}", points.missing);
        assert!(points.send_wrapper.is_some());
        assert_eq!(points.service_at, None);
        assert_eq!(points.session_registers(), (Register::Ecx, Register::Ecx));
    }

    #[test]
    fn a_place_not_found_once_is_left_out_and_the_rest_stay() {
        let code = exe(Build::Dx11, &["accept", "welcome"]);
        let points = locate(&[(0x40_1000, &code)]).unwrap();
        assert_eq!(points.accept, None);
        assert_eq!(points.welcome, None);
        assert!(points.send.is_some() && points.removed.is_some());
        assert_eq!(points.missing.len(), 2, "{:?}", points.missing);
        // Twice is as good as none.
        let mut twice = exe(Build::Dx11, &[]);
        twice.extend(fill(WELCOME, 0));
        let points = locate(&[(0x40_1000, &twice)]).unwrap();
        assert_eq!(points.welcome, None);
        assert!(points.missing.iter().any(|m| m.contains("more than once")));
    }

    #[test]
    fn an_unknown_exe_traces_nothing() {
        assert!(locate(&[(0x40_1000, &[0x90; 64])]).is_err());
        let mut both = exe(Build::Dx11, &[]);
        both.extend(exe(Build::Dx9, &[]));
        assert!(locate(&[(0x40_1000, &both)]).is_err(), "both builds' connect checks");
        let mut twice = exe(Build::Dx11, &[]);
        twice.extend(exe(Build::Dx11, &[]));
        assert!(locate(&[(0x40_1000, &twice)]).is_err(), "the connect check twice");
    }

    #[test]
    fn senders_are_named_only_on_the_layout_they_were_read_from() {
        let retail = 0x00a5_3510;
        assert_eq!(sender(Build::Dx11, retail, 0, 0x00a5_358a), Some("the connect check (full or closed)"));
        assert_eq!(sender(Build::Dx11, retail, 0, 0x00a5_87fe), Some("the join request (no open slot or reservation)"));
        assert_eq!(sender(Build::Dx11, retail, 0, 0x00a6_1d4f), None, "another sender");
        assert_eq!(sender(Build::Dx11, 0x00a5_3520, 0, 0x00a5_358a), None, "another layout");
        // Loaded elsewhere: the offsets still hold.
        assert_eq!(
            sender(Build::Dx11, retail + 0x1000_0000, 0x1000_0000, 0x00a5_358a + 0x1000_0000),
            Some("the connect check (full or closed)")
        );
        assert_eq!(sender(Build::Dx9, 0x0075_ea70, 0, 0x0076_5681), Some("the URL list from an unexpected member"));
    }

    #[test]
    fn the_refusal_says_what_the_host_had() {
        let mut session = Session {
            open_slots: 0,
            most: 8,
            members: 3,
            closed: true,
            host: true,
            token: 0xff,
            head: 2,
            own_index: 1,
            party_group: Some(0xff),
            party_service: Some(true),
            ..Session::default()
        };
        session.table[15] = [0xff, 0, 3, 0, 0, 0, 0, 0];
        session.table[3] = [0x03, 2, 0, 0, 0, 0, 0, 0];
        let line = removal_line(3, 4, Some("the connect check (full or closed)"), 0x00a5_358a, 1234, Some(&session));
        assert!(
            line.contains("code 3 to peer slot 4, by the connect check (full or closed) (returning to 0xa5358a), 1234 ms"),
            "{line}"
        );
        assert!(line.contains("open slots 0, most 8, members 3, closed yes, server host yes, advertised no"), "{line}");
        assert!(line.contains("party group 0xff, party service on"), "{line}");
        assert!(line.contains("[3] id 0x03 reserved 2 used 0, [15] id 0xff reserved 0 used 3"), "{line}");
        assert!(removal_line(3, 4, None, 0x1234, 0, None).contains("not named"));
        assert!(refused_line(0x07, 50, &session).contains("group byte 0x07"));
        assert!(Session::default().describe().contains("reservations none"));
    }

    #[test]
    fn the_other_lines_read_plainly() {
        assert!(removed_line(Some(3), 10).contains("code 3"));
        assert!(removed_line(None, 10).contains("couldn't be read"));
        assert!(connected_line(2, 5).contains("slot 2"));
        assert!(welcome_sent_line(false, true, 0x1234, Some(40), 100).contains("the host's welcome sent (connection 0x1234), 100 ms into the run (40 ms after"));
        assert!(welcome_sent_line(true, false, 0, None, 100).contains("joiner's answer to the welcome not sent"));
        assert!(welcome_taken_line(0xabc, None, 7).ends_with("7 ms into the run"));
        let line = messages_line(&[(0x23, 2, 40), (0x25, 1, 4)], false, 30);
        assert_eq!(
            line,
            "Messages the game sent to its peers, by id (how many / bytes of data), after 30 s: 3 in all, 44 B: 0x23: 2 / 40 B, 0x25: 1 / 4 B"
        );
        let mut out = String::new();
        write_messages(&mut out, &[], true, 5).unwrap();
        assert_eq!(
            out,
            "Messages the game sent to its peers, by id (how many / bytes of data), when the game closed, after 5 s: 0 in all, 0 B:"
        );
        let mut session = Session {
            open_slots: 3,
            most: 8,
            members: 5,
            closed: true,
            token: 7,
            head: 2,
            own_index: 1,
            end_code: 3,
            party_group: Some(0x0f),
            party_service: Some(false),
            ..Session::default()
        };
        session.table[4] = [1, 2, 3, 4, 5, 6, 7, 8];
        assert_eq!(Session::from_words(&session.to_words()), session, "carried as words");
        assert_eq!(Session::from_words(&Session::default().to_words()), Session::default());
    }
}
