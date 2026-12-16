//! Why the game left a lobby.
//!
//! The game's AI library (`AICLASS_PC_F.dll`) keeps, with its menus' state, the reason for the
//! last change of screen: what picks the message it shows a player who was put out of a lobby.
//! Where that is kept is found from the library's code, so the client can log it (`reason`): a
//! join that ends by the game's own choice then says which of its rules ended it.
//!
//! The place is found by its surrounding code, only when found exactly once: a party member's
//! game leaving a party whose leader has a DLC pack it hasn't, which names both the menus and
//! the one reason known so far.

use crate::quick_match::address_at;
use crate::quick_match::find_once;
use crate::quick_match::Pattern;

/// As a party's leader starts a search: the leader's packs against this game's in a call, `test
/// al, al; jnz stay`, then the party is left: `mov eax, [menus]; add eax, 0x1a0; push eax; mov
/// eax, 0xb` (the menus' state, and the reason: content this game hasn't).
const PARTY_CHECK: Pattern = "E8 ?? ?? ?? ?? 83 C4 04 84 C0 75 1D A1 ?? ?? ?? ?? 05 A0 01 00 00 50 B8 0B 00 00 00";
const PARTY_MENUS: usize = 13;

/// The code that sets the reason, for tracing which rule set it (`trace_points`). The setter takes
/// the reason in EAX and the screen in ECX (`push ebx; push ebp; mov ebp, [esp+0xc]; push esi;
/// push edi; mov edi, ecx; mov esi, eax; test edi, edi; jnz`, then a call through the table of
/// the exe's functions), and keeps the reason only when it outranks the one set. The screen
/// handler is the one place that writes a reason (9) itself, in one of its cases.
const SETTER: Pattern = "53 55 8B 6C 24 0C 56 57 8B F9 8B F0 85 FF 75 59 A1 ?? ?? ?? ?? 51 8B 88 18 18 00 00 FF D1 83 C4 04 8B D0 83 FE 11 77 0B";
const HANDLER: Pattern = "A1 ?? ?? ?? ?? 8B 88 18 18 00 00 53 57 33 DB 53 FF D1 BF 10 00 00 00 83 C4 04 3B C7 0F 87 AF 00 00 00";

/// Where, in a section's `image`, the reason's setter and the screen handler start (offsets).
///
/// # Errors
/// Either isn't found exactly once: a game build these patterns weren't made for.
pub fn trace_points(image: &[u8]) -> Result<(usize, usize), String> {
    let setter = find_once(image, SETTER).map_err(|e| format!("reason setter: {e}"))?;
    let handler = find_once(image, HANDLER).map_err(|e| format!("screen handler: {e}"))?;
    Ok((setter, handler))
}

/// Whether the bytes at the setter and at the handler are this build's code, as `trace_points`
/// finds it, and not a hook's jump over it. The caller reads at least as many bytes at each
/// place as their patterns are long.
///
/// Used just before the reason trace's hooks are put in (again): the game loads the library
/// again at the same address, and a second hook over the first would make a trampoline that
/// jumps back into its own stub.
#[must_use]
pub fn trace_intact(setter: &[u8], handler: &[u8]) -> bool {
    let matches = |image: &[u8], pattern: Pattern| {
        let pattern = crate::quick_match::bytes(pattern);
        image.len() >= pattern.len() && image.iter().zip(&pattern).all(|(b, p)| p.is_none_or(|p| *b == p))
    };
    matches(setter, SETTER) && matches(handler, HANDLER)
}

/// From the address the library keeps for its menus (`menus`) to their state.
pub const STATE_OBJECT: usize = 0x1a0;
/// In the state: the screen the menus are on, and the reason for the last change.
pub const SCREEN: usize = 0x1d54;
pub const REASON: usize = 0x2074;

/// Where the library keeps the address of its menus, as its code addresses it: an absolute
/// address, already relocated.
///
/// # Errors
/// The place isn't found exactly once: a game build this pattern wasn't made for.
pub fn menus(image: &[u8]) -> Result<u32, String> {
    let party = find_once(image, PARTY_CHECK).map_err(|e| format!("menus' state: {e}"))?;
    Ok(address_at(image, party + PARTY_MENUS))
}

/// What a reason means, for those known.
#[must_use]
pub fn reason(code: u32) -> Option<&'static str> {
    match code {
        0xb => Some("the host has DLC content this game doesn't have"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quick_match::bytes;

    fn image(menus_at: u32) -> Vec<u8> {
        let mut image = vec![0xCC; 32];
        let mut party: Vec<u8> = bytes(PARTY_CHECK).iter().map(|b| b.unwrap_or(0x11)).collect();
        party[PARTY_MENUS..PARTY_MENUS + 4].copy_from_slice(&menus_at.to_le_bytes());
        image.extend(party);
        image.extend(vec![0xCC; 32]);
        image
    }

    #[test]
    fn finds_the_menus() {
        assert_eq!(menus(&image(0x1077_12c0)).unwrap(), 0x1077_12c0);
    }

    #[test]
    fn finds_the_setter_and_the_handler() {
        let mut image = vec![0xCC; 16];
        let at_setter = image.len();
        image.extend(bytes(SETTER).iter().map(|b| b.unwrap_or(0x22)));
        image.extend(vec![0xCC; 16]);
        let at_handler = image.len();
        image.extend(bytes(HANDLER).iter().map(|b| b.unwrap_or(0x33)));
        assert_eq!(trace_points(&image), Ok((at_setter, at_handler)));
        assert!(trace_points(&image[..at_handler]).is_err(), "the handler missing");
        let mut twice = image.clone();
        twice.extend(bytes(SETTER).iter().map(|b| b.unwrap_or(0)));
        assert!(trace_points(&twice).is_err(), "the setter found twice");
    }

    #[test]
    fn the_trace_code_is_recognized_until_a_hook_is_over_it() {
        let setter: Vec<u8> = bytes(SETTER).iter().map(|b| b.unwrap_or(0x22)).collect();
        let handler: Vec<u8> = bytes(HANDLER).iter().map(|b| b.unwrap_or(0x33)).collect();
        assert!(trace_intact(&setter, &handler));
        let mut hooked = setter.clone();
        hooked[..5].copy_from_slice(&[0xe9, 0x78, 0x56, 0x34, 0x12]);
        assert!(!trace_intact(&hooked, &handler), "the setter's jump over it");
        let mut hooked = handler.clone();
        hooked[0] = 0xe9;
        assert!(!trace_intact(&setter, &hooked), "the handler's jump over it");
        assert!(!trace_intact(&setter[..10], &handler), "too few bytes to tell");
    }

    #[test]
    fn nothing_on_an_unknown_build() {
        assert!(menus(&[0x90; 256]).is_err());
        let mut twice = image(1);
        twice.extend(image(1));
        assert!(menus(&twice).is_err(), "found twice: not the build this was made for");
    }

    #[test]
    fn names_the_reason_it_knows() {
        assert!(reason(0xb).is_some());
        assert_eq!(reason(0x12), None);
    }
}
