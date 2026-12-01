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
