//! Looking for new releases: GitHub's latest, recorded only when `SHA256SUMS.sig` is the release
//! key's signature for that release (so a release someone slipped onto the page doesn't start a
//! rollout), and handed to the rollout.

use std::time::Duration;

use crate::rollout;
use crate::store::Store;

/// How often GitHub is asked.
pub const CHECK_EVERY: Duration = Duration::from_secs(10 * 60);

/// What looking found.
#[derive(Debug, PartialEq, Eq)]
pub enum Found {
    /// A newer signed release, which started a rollout.
    Started(String),
    /// A signed release that changes nothing (already the target, older, or releases are pinned).
    Nothing(String),
}

/// Asks GitHub (`latest`, injected for tests) and, if what it names is signed (`verify`), records
/// it and lets the rollout decide.
pub fn look(
    store: &Store,
    now: i64,
    latest: impl FnOnce() -> Result<crosscom_release::Latest, String>,
    verify: impl FnOnce(&crosscom_release::Latest) -> Result<(), String>,
) -> Result<Found, String> {
    let latest = latest()?;
    if rollout::parse(&latest.version).is_none() {
        return Err(format!("GitHub's latest, {:?}, isn't a release number", latest.version));
    }
    verify(&latest)?;
    store.record_release(&latest.version, now)?;
    let started = store.with_rollout(|r| rollout::release_found(r, &latest.version, now))?;
    Ok(if started { Found::Started(latest.version) } else { Found::Nothing(latest.version) })
}

/// The real thing.
pub fn look_now(store: &Store, now: i64) -> Result<Found, String> {
    look(store, now, crosscom_release::latest, crosscom_release::verify)
}

#[cfg(test)]
mod tests {
    use crosscom_release::Latest;

    use super::*;

    #[test]
    fn only_a_signed_newer_release_starts_a_rollout() {
        let store = Store::memory().unwrap();
        let ok = |_: &Latest| Ok(());
        assert_eq!(look(&store, 1, || Ok(Latest::announced("0.2.0")), ok), Ok(Found::Started("0.2.0".into())));
        assert_eq!(store.rollout().unwrap().target.as_deref(), Some("0.2.0"));
        assert_eq!(look(&store, 2, || Ok(Latest::announced("0.2.0")), ok), Ok(Found::Nothing("0.2.0".into())));
        // Not signed: nothing recorded, nothing started.
        let e = look(&store, 3, || Ok(Latest::announced("0.3.0")), |_| Err("isn't signed".into())).unwrap_err();
        assert!(e.contains("signed"));
        assert_eq!(store.rollout().unwrap().target.as_deref(), Some("0.2.0"));
        assert_eq!(store.releases().unwrap(), ["0.2.0"]);
        // GitHub unreachable, or naming something that isn't a release.
        assert!(look(&store, 4, || Err("offline".into()), ok).is_err());
        assert!(look(&store, 4, || Ok(Latest::announced("nightly")), ok).is_err());
    }
}
