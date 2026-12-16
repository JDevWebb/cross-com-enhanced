//! Whether the reason trace's hooks are still in the library, from the bytes at their two sites
//! (see `reason_trace`).
//!
//! The game loads its AI library again and again at the same address. Between loads the old
//! hook's bytes are gone with the old image and the new image has its own code back, so a look
//! at them says whether the hooks made for the old load are still the ones in the image. A read
//! that fails does not say that: the bytes may simply be on their way out, and acting on that
//! would put a second hook over the first.

/// What a look at the hooks' bytes says about the load they were made in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Standing {
    /// The bytes are the ones the detours wrote: the same image, still hooked.
    Hooked,
    /// The bytes can be read and are not those: the library was loaded again at the same
    /// place (or the hooks were taken out). It is due for the hooks again.
    Reloaded,
    /// The bytes can't be read: nothing can be said yet; look again later.
    Unknown,
}

/// What the bytes at one hook site say, from what could be read (`seen`) and the bytes the
/// detour wrote there (`patch`).
fn site(seen: Option<&[u8]>, patch: &[u8]) -> Standing {
    match seen {
        None => Standing::Unknown,
        Some(bytes) if bytes == patch => Standing::Hooked,
        Some(_) => Standing::Reloaded,
    }
}

/// The standing of the trace from what could be read at its setter and handler.
///
/// Both sites must still show their patch for the load to be the same one. If either can't be
/// read the answer is [`Standing::Unknown`], not "reloaded": a second hook put over a live
/// first one would have a trampoline that jumps back into its own stub for ever.
pub(crate) fn standing(setter: Option<&[u8]>, setter_patch: &[u8], handler: Option<&[u8]>, handler_patch: &[u8]) -> Standing {
    match (site(setter, setter_patch), site(handler, handler_patch)) {
        (Standing::Unknown, _) | (_, Standing::Unknown) => Standing::Unknown,
        (Standing::Hooked, Standing::Hooked) => Standing::Hooked,
        _ => Standing::Reloaded,
    }
}

/// Where the five-byte relative jump (`E9 rel32`) at `at` goes, if `bytes` starts with one.
pub(crate) fn jump_target(at: usize, bytes: &[u8]) -> Option<usize> {
    let (opcode, rest) = bytes.split_first()?;
    let rel = rest.get(..4)?;
    if *opcode != 0xe9 {
        return None;
    }
    let rel = i32::from_le_bytes([rel[0], rel[1], rel[2], rel[3]]);
    Some(at.wrapping_add(5).wrapping_add(rel as usize))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_site_is_only_hooked_while_its_own_bytes_are_there() {
        let patch = [0xe9, 0x10, 0x20, 0x30, 0x40];
        assert_eq!(site(Some(&patch), &patch), Standing::Hooked);
        assert_eq!(site(Some(&[0x53, 0x55, 0x8b, 0x6c, 0x24]), &patch), Standing::Reloaded);
        assert_eq!(site(None, &patch), Standing::Unknown);
    }

    #[test]
    fn both_sites_have_to_be_there() {
        let patch = [0xe9, 1, 2, 3, 4];
        assert_eq!(standing(Some(&patch), &patch, Some(&patch), &patch), Standing::Hooked);
        assert_eq!(standing(Some(&patch), &patch, Some(&[0x53, 0x55, 0x8b, 0x6c, 0x24]), &patch), Standing::Reloaded);
        assert_eq!(standing(None, &patch, Some(&patch), &patch), Standing::Unknown, "an unreadable site is not a reload");
        assert_eq!(standing(Some(&patch), &patch, None, &patch), Standing::Unknown);
    }

    #[test]
    fn a_relative_jump_is_followed() {
        let at = 0x1000_usize;
        assert_eq!(jump_target(at, &[0xe9, 0x10, 0, 0, 0]), Some(0x1015));
        assert_eq!(jump_target(at, &[0xe9, 0xfb, 0xff, 0xff, 0xff]), Some(0x1000), "backwards");
        assert_eq!(jump_target(at, &[0x53, 0x55, 0x8b, 0x6c, 0x24]), None);
        assert_eq!(jump_target(at, &[0xe9, 0x10]), None);
    }
}
