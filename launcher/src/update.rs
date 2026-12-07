//! The launcher keeping itself up to date, from this project's GitHub releases: the checks and
//! the swapping are `crosscom-release`'s (shared with the server); this is the launcher's own
//! asset and what it tells the player.

pub use crosscom_release::enabled;
pub use crosscom_release::latest;
pub use crosscom_release::Latest;
pub use crosscom_release::Release;
pub use crosscom_release::Standing;
pub use crosscom_release::RELEASES_PAGE;
pub use crosscom_release::UNOFFICIAL_SAID;

/// The launcher in a release, for this platform.
#[cfg(windows)]
pub const LAUNCHER_ASSET: &str = "crosscom-launcher.exe";
#[cfg(not(windows))]
pub const LAUNCHER_ASSET: &str = "crosscom-launcher-linux-x86_64";

/// Whether this launcher is what its release published.
#[must_use]
pub fn standing(current: &str) -> Standing {
    crosscom_release::standing(current, LAUNCHER_ASSET)
}

/// Why this launcher doesn't update itself, when it doesn't.
#[must_use]
pub fn disabled_why(current: &str) -> Option<&'static str> {
    use crosscom_release::Why;
    match crosscom_release::why_not(current)? {
        Why::Development => Some("This is a development build: it doesn't update itself. Get a new one from whoever sent it, or from the releases page."),
        Why::NoKey => Some("This launcher was built without the release key, so it can't check an update: get new releases from the releases page."),
    }
}

/// Replaces this launcher with `latest`'s, if it's newer than `current`, and starts it. On
/// success the caller exits: the new launcher is running.
pub fn update_self(latest: &Latest, current: &str) -> Result<(), String> {
    if let Some(why) = disabled_why(current) {
        return Err(why.into());
    }
    if !latest.newer_than(current) {
        return Err(format!("release {} isn't newer than this launcher ({current}); not installed", latest.version));
    }
    if standing(current) == Standing::Unofficial {
        return Err(UNOFFICIAL_SAID.into());
    }
    // Held open until it has started: nothing can change it in between.
    let (me, _held) = crosscom_release::install_over_running(latest, current, LAUNCHER_ASSET)?;
    std::process::Command::new(&me)
        .spawn()
        .map_err(|e| format!("the new launcher is in place, but didn't start ({e}): start it again"))?;
    Ok(())
}

/// Deletes the previous launcher an update left behind.
pub fn clean_up() {
    crosscom_release::clean_up();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_development_build_doesnt_update_itself() {
        assert!(disabled_why("0.2.0-dev").is_some_and(|w| w.contains("development build")));
        assert!(!enabled("0.2.0-dev"));
    }
}
