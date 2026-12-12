//! The Cross-Com network's coordinator. Member servers join it with a token and report in every
//! so often (`api`); it looks for new signed releases on GitHub (`github`) and rolls them out to
//! the members (`rollout`), telling each server in its heartbeat answer. What it keeps
//! is in one SQLite file (`store`) that the admin's commands (`main`, `status`) share with the
//! service.
//!
//! It never supplies code: a server's own root updater downloads the release and checks it against
//! the release key. See `docs/private/plan-auto-update.md`.

pub mod api;
pub mod github;
pub mod proxy;
pub mod rollout;
pub mod status;
pub mod store;

/// Whether two byte strings are equal, in time that doesn't say where they differ.
#[must_use]
pub fn same(a: &[u8], b: &[u8]) -> bool {
    use subtle::ConstantTimeEq as _;
    a.len() == b.len() && bool::from(a.ct_eq(b))
}

/// Seconds since 1970.
#[must_use]
pub fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}
