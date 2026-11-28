//! Which clients may play here: Cross-Com's launcher and its client in the game say their
//! release, and one older than `min_client_version` (by default this server's own release) is
//! refused, with what to do about it. So is one that says nothing: every client from before this
//! check (0.1.3 and older).
//!
//! - The launcher says it in the `X-Crosscom-Launcher` header of its sign-in and sign-up.
//! - The game's client adds it to the CD key it hands the game, as `;client=0.1.4`, before the
//!   DLC packs (`packs`): it comes with the game's own sign-in, so the game itself is checked,
//!   however it was started.
//!
//! Logs and router reports are taken from any client: they're how an old one's trouble is found.

use std::sync::OnceLock;

/// This server's release.
pub const RELEASE: &str = env!("CROSSCOM_RELEASE");

/// What the client adds to the CD key, before its value.
const MARK: &str = ";client=";

/// The header the launcher says its release in.
pub const LAUNCHER_HEADER: &str = "x-crosscom-launcher";

static MINIMUM: OnceLock<Option<[u32; 3]>> = OnceLock::new();

/// major.minor.patch of a release ("0.1.4", "0.1.4-dev").
#[must_use]
pub fn parse(version: &str) -> Option<[u32; 3]> {
    let mut parts = version.trim().split('-').next()?.split('.').map(|p| p.parse().ok());
    let v = [parts.next()??, parts.next()??, parts.next()??];
    parts.next().is_none().then_some(v)
}

fn show([major, minor, patch]: [u32; 3]) -> String {
    format!("{major}.{minor}.{patch}")
}

/// What `min_client_version` sets: the oldest release let in, or none for "off". Unset or empty,
/// this server's own release.
///
/// # Errors
/// The setting isn't `major.minor.patch` or `off`.
pub fn minimum_from(setting: Option<&str>) -> Result<Option<[u32; 3]>, String> {
    match setting.map(str::trim) {
        None | Some("") => Ok(parse(RELEASE)),
        Some(off) if off.eq_ignore_ascii_case("off") => Ok(None),
        Some(v) => parse(v)
            .map(Some)
            .ok_or_else(|| format!("min_client_version {v:?} isn't major.minor.patch (such as 0.1.4) or \"off\"")),
    }
}

/// Sets the oldest client let in (once, as the server starts).
pub fn set_minimum(minimum: Option<[u32; 3]>) {
    let _ = MINIMUM.set(minimum);
}

/// The oldest client let in, if there's a limit.
#[must_use]
pub fn minimum() -> Option<String> {
    MINIMUM.get().copied().flatten().map(show)
}

/// Which client is asking.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Launcher,
    Game,
}

/// Whether a client saying it's `said` (`None`: it says nothing) may sign in; when not, what to
/// tell the player.
///
/// # Errors
/// What to tell the player: the client is older than the server lets in.
pub fn check(kind: Kind, said: Option<&str>) -> Result<(), String> {
    check_against(MINIMUM.get().copied().flatten(), kind, said)
}

fn check_against(minimum: Option<[u32; 3]>, kind: Kind, said: Option<&str>) -> Result<(), String> {
    let Some(minimum) = minimum else { return Ok(()) };
    let what = match said.and_then(parse) {
        Some(v) if v >= minimum => return Ok(()),
        Some(v) => show(v),
        None => "an older version".to_owned(),
    };
    let fix = match kind {
        Kind::Launcher => {
            "Update the launcher: it offers the update in the bar under its title, or download the latest release from https://github.com/JDevWebb/cross-com-enhanced/releases"
        }
        Kind::Game => "Start the game with Play in an up-to-date Cross-Com launcher: Play updates the game's client",
    };
    let which = match kind {
        Kind::Launcher => "this launcher",
        Kind::Game => "this game's client",
    };
    Err(format!("This server needs Cross-Com {} or newer, and {which} is {what}. {fix}.", show(minimum)))
}

/// The release the game's client says, from the CD key it signed in with (`None`: it says
/// nothing).
#[must_use]
pub fn from_online_key(key: &str) -> Option<&str> {
    let (_, rest) = key.split_once(MARK)?;
    let version = rest.split(';').next()?;
    (!version.is_empty() && version.len() <= 32 && version.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')).then_some(version)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_parse_as_releases() {
        assert_eq!(parse("0.1.4"), Some([0, 1, 4]));
        assert_eq!(parse("0.1.4-dev"), Some([0, 1, 4]));
        assert_eq!(parse("0.1"), None);
        assert_eq!(parse("0.1.4.5"), None);
        assert_eq!(parse("x.1.4"), None);
    }

    #[test]
    fn the_setting_defaults_to_this_release_and_can_be_off() {
        assert_eq!(minimum_from(None), Ok(parse(RELEASE)));
        assert_eq!(minimum_from(Some(" ")), Ok(parse(RELEASE)));
        assert_eq!(minimum_from(Some("OFF")), Ok(None));
        assert_eq!(minimum_from(Some("0.1.3")), Ok(Some([0, 1, 3])));
        assert!(minimum_from(Some("soon")).is_err());
    }

    #[test]
    fn older_clients_and_silent_ones_are_refused_with_what_to_do() {
        let min = Some([0, 1, 4]);
        assert_eq!(check_against(min, Kind::Game, Some("0.1.4")), Ok(()));
        assert_eq!(check_against(min, Kind::Game, Some("0.1.4-dev")), Ok(()));
        assert_eq!(check_against(min, Kind::Launcher, Some("0.2.0")), Ok(()));
        let old = check_against(min, Kind::Launcher, Some("0.1.3")).unwrap_err();
        assert!(old.contains("needs Cross-Com 0.1.4 or newer, and this launcher is 0.1.3"), "{old}");
        assert!(old.contains("Update the launcher"), "{old}");
        let silent = check_against(min, Kind::Game, None).unwrap_err();
        assert!(silent.contains("this game's client is an older version"), "{silent}");
        assert!(silent.contains("Play"), "{silent}");
        assert!(check_against(min, Kind::Game, Some("rubbish")).is_err());
        assert_eq!(check_against(None, Kind::Game, None), Ok(()), "off");
    }

    #[test]
    fn the_game_says_its_release_in_its_cd_key() {
        assert_eq!(from_online_key("AAAA-BBBB;client=0.1.4;packs=13"), Some("0.1.4"));
        assert_eq!(from_online_key("CROSSCOM;client=0.1.4-dev"), Some("0.1.4-dev"));
        assert_eq!(from_online_key("AAAA-BBBB;packs=13"), None, "an older client");
        assert_eq!(from_online_key("AAAA;client=;packs=1"), None);
        assert_eq!(from_online_key("AAAA;client=0.1.4 x"), None);
        // An older server reads the packs as before.
        assert_eq!(
            crate::packs::from_online_key("AAAA-BBBB;client=0.1.4;packs=13"),
            Some(crate::packs::ARCTIC | crate::packs::KHYBER)
        );
    }
}
