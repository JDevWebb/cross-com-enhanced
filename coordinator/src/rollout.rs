//! Rolling a release out to the member servers, in stages (modelled on 5th Echelon's):
//!
//! 1. **canary**: one server, the quietest that takes updates, is told to update in its heartbeat
//!    answer;
//! 2. **verifying**: once it runs the release it must keep reporting in for [`HEALTHY_FOR`];
//! 3. **rolling**: every other server is told;
//! 4. **done**, when they all run it.
//!
//! A canary that doesn't come back, whose updater failed or rolled back, or that stops reporting
//! halts the rollout, and it waits for an admin. A server is told when nobody is playing on it, or
//! [`QUIET_WAIT`] into its stage whatever. Nothing here reads a clock or a database: [`tick`] and
//! [`update_for`] take the state and the time, so every rule is tested.
//!
//! The coordinator only chooses *which signed release, and when*: the server asks its root
//! updater, which checks the release against the release key. A compromised coordinator can
//! delay an update or move a server one step; it can't have it run anything unsigned.

use serde::Serialize;

/// Seen this recently, a server counts as up (seconds).
pub const FRESH: i64 = 180;
/// The canary must keep reporting in on the new release this long.
pub const HEALTHY_FOR: i64 = 10 * 60;
/// A canary that hasn't updated after this long halts the rollout.
pub const CANARY_TIMEOUT: i64 = 3 * 3600;
/// A server with players on is told this long into a stage whatever.
pub const QUIET_WAIT: i64 = 2 * 3600;

/// Where a rollout is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Stage {
    Idle,
    Canary,
    Verifying,
    Rolling,
    Done,
    Halted,
}

impl Stage {
    pub fn name(self) -> &'static str {
        match self {
            Stage::Idle => "idle",
            Stage::Canary => "canary",
            Stage::Verifying => "verifying",
            Stage::Rolling => "rolling",
            Stage::Done => "done",
            Stage::Halted => "halted",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        [Stage::Idle, Stage::Canary, Stage::Verifying, Stage::Rolling, Stage::Done, Stage::Halted]
            .into_iter()
            .find(|s| s.name() == text)
    }
}

/// The one rollout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rollout {
    /// The release servers are to run.
    pub target: Option<String>,
    /// The release before it: what a rollback goes back to.
    pub previous: Option<String>,
    pub stage: Stage,
    pub canary: Option<String>,
    /// When the stage began (Unix seconds).
    pub stage_since: i64,
    /// No server is told anything while paused; it carries over to the next release.
    pub paused: bool,
    /// No new release starts a rollout on its own.
    pub pinned: bool,
    /// What the admin sees: why it waits, or why it halted.
    pub note: String,
    /// The target is the release before: servers go back to the copy their update kept.
    pub rollback: bool,
}

impl Default for Rollout {
    fn default() -> Self {
        Self {
            target: None,
            previous: None,
            stage: Stage::Idle,
            canary: None,
            stage_since: 0,
            paused: false,
            pinned: false,
            note: String::new(),
            rollback: false,
        }
    }
}

/// How the updater on a server last reported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Updater {
    /// `ok`, `failed` or `rolled-back`.
    pub state: String,
    /// The release it was about.
    pub version: String,
}

impl Updater {
    fn failed_for(&self, target: &str) -> bool {
        self.version == target && matches!(self.state.as_str(), "failed" | "rolled-back")
    }
}

/// What the coordinator knows of a member server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Member {
    pub id: String,
    pub version: String,
    /// Whether it takes updates (the server's `auto_update`).
    pub auto_update: bool,
    pub players: u32,
    pub last_seen: i64,
    pub updater: Option<Updater>,
}

impl Member {
    fn fresh(&self, now: i64) -> bool {
        now - self.last_seen <= FRESH
    }
}

/// major.minor.patch of a release ("0.2.0"); nothing with a suffix: a release.
#[must_use]
pub fn parse(version: &str) -> Option<[u32; 3]> {
    let mut parts = version.split('.');
    let mut number = || {
        let p = parts.next()?;
        (!p.is_empty() && p.len() <= 9 && p.bytes().all(|b| b.is_ascii_digit())).then(|| p.parse().ok()).flatten()
    };
    let v = [number()?, number()?, number()?];
    parts.next().is_none().then_some(v)
}

/// A new signed release is out: it becomes the target and starts a rollout, unless releases are
/// pinned or it isn't newer than the target. Returns whether a rollout started.
pub fn release_found(r: &mut Rollout, version: &str, now: i64) -> bool {
    let Some(new) = parse(version) else { return false };
    if r.pinned || r.target.as_deref().and_then(parse).is_some_and(|t| new <= t) {
        return false;
    }
    begin(r, version, false, now);
    true
}

fn begin(r: &mut Rollout, version: &str, rollback: bool, now: i64) {
    r.previous = r.target.take();
    r.target = Some(version.to_owned());
    r.stage = Stage::Canary;
    r.canary = None;
    r.stage_since = now;
    r.rollback = rollback;
    r.note = if r.paused { "paused".into() } else { String::new() };
}

/// The admin sets the target by hand (the same as a release found, even when it's pinned).
pub fn set_target(r: &mut Rollout, version: &str, now: i64) -> Result<(), String> {
    let new = parse(version).ok_or_else(|| format!("{version:?} isn't a release number (such as 0.2.0)"))?;
    if r.target.as_deref().and_then(parse).is_some_and(|t| new == t) {
        return Err(format!("{version} is the target already"));
    }
    begin(r, version, false, now);
    Ok(())
}

/// Puts every server back to the release before the target, at once: they go back to the copy their
/// last update kept (14 days).
pub fn roll_back(r: &mut Rollout, now: i64) -> Result<(), String> {
    let previous = r.previous.clone().ok_or("there's no release before this one to go back to")?;
    let was = r.target.take();
    r.target = Some(previous);
    r.previous = was;
    r.stage = Stage::Rolling;
    r.canary = None;
    r.stage_since = now;
    r.rollback = true;
    r.note = "rolling back".into();
    Ok(())
}

/// Lets the rest of the servers go without waiting for the canary's ten minutes.
pub fn promote(r: &mut Rollout, now: i64) -> Result<(), String> {
    if !matches!(r.stage, Stage::Canary | Stage::Verifying | Stage::Halted) {
        return Err(format!("there's nothing to promote while it's {}", r.stage.name()));
    }
    r.stage = Stage::Rolling;
    r.stage_since = now;
    r.note = "promoted by an admin".into();
    Ok(())
}

/// Stops a rollout where it is; nobody is told anything until it's promoted or a new release comes.
pub fn halt(r: &mut Rollout, why: &str) {
    r.stage = Stage::Halted;
    r.note = why.to_owned();
}

/// A cheap, stable stand-in for a random choice among equally quiet servers.
fn tiebreak(target: &str, id: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in target.bytes().chain(id.bytes()) {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// Moves a rollout along, given how the servers stand now.
pub fn tick(r: &mut Rollout, members: &[Member], now: i64) {
    let Some(target) = r.target.clone() else { return };
    if r.paused {
        return;
    }
    let takers = || members.iter().filter(|m| m.auto_update && m.fresh(now));
    match r.stage {
        Stage::Idle | Stage::Done | Stage::Halted => {}
        Stage::Canary => {
            let canary = r.canary.as_deref().and_then(|id| members.iter().find(|m| m.id == id));
            let Some(c) = canary else {
                // Choose one: the quietest that takes updates and isn't there yet.
                let chosen = takers()
                    .filter(|m| m.version != target)
                    .min_by_key(|m| (m.players, tiebreak(&target, &m.id)))
                    .map(|m| m.id.clone());
                match chosen {
                    Some(id) => {
                        r.canary = Some(id);
                        r.stage_since = now;
                        r.note = "waiting for the canary to update".into();
                    }
                    None => {
                        r.stage = Stage::Done;
                        r.note = "every server runs it already".into();
                    }
                }
                return;
            };
            if c.version == target {
                r.stage = Stage::Verifying;
                r.stage_since = now;
                r.note = "the canary runs it: watching it".into();
            } else if c.updater.as_ref().is_some_and(|u| u.failed_for(&target)) {
                halt(r, &format!("the canary {} couldn't update to {target}", c.id));
            } else if now - r.stage_since > CANARY_TIMEOUT {
                halt(r, &format!("the canary {} hasn't updated to {target} in {} hours", c.id, CANARY_TIMEOUT / 3600));
            }
        }
        Stage::Verifying => {
            let Some(c) = r.canary.as_deref().and_then(|id| members.iter().find(|m| m.id == id)) else {
                halt(r, "the canary is gone");
                return;
            };
            if c.version != target || c.updater.as_ref().is_some_and(|u| u.failed_for(&target)) {
                halt(r, &format!("the canary {} no longer runs {target}", c.id));
            } else if !c.fresh(now) {
                halt(r, &format!("the canary {} stopped reporting", c.id));
            } else if now - r.stage_since >= HEALTHY_FOR {
                r.stage = Stage::Rolling;
                r.stage_since = now;
                r.note = "the canary is healthy: the rest are told".into();
            }
        }
        Stage::Rolling => {
            if takers().all(|m| m.version == target) {
                r.stage = Stage::Done;
                r.note = "every server runs it".into();
            }
        }
    }
}

/// What a server is told in its heartbeat answer: the release to move to, if it should.
#[must_use]
pub fn update_for(r: &Rollout, m: &Member, now: i64) -> Option<String> {
    let target = r.target.as_deref()?;
    if r.paused || !m.auto_update || m.version == target {
        return None;
    }
    // Not again and again at a server whose updater just said no to this release.
    if m.updater.as_ref().is_some_and(|u| u.failed_for(target)) {
        return None;
    }
    let allowed = match r.stage {
        Stage::Idle | Stage::Halted | Stage::Verifying => false,
        Stage::Canary => r.canary.as_deref() == Some(m.id.as_str()),
        // A rollback goes out at once; an update waits for the server to be empty.
        Stage::Rolling | Stage::Done => true,
    };
    let quiet = r.rollback || m.players == 0 || now - r.stage_since >= QUIET_WAIT;
    (allowed && quiet).then(|| target.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    const T0: i64 = 1_000_000;

    fn member(id: &str, version: &str, players: u32) -> Member {
        Member {
            id: id.into(),
            version: version.into(),
            auto_update: true,
            players,
            last_seen: T0,
            updater: None,
        }
    }

    fn started(version: &str) -> Rollout {
        let mut r = Rollout::default();
        assert!(release_found(&mut r, version, T0));
        r
    }

    #[test]
    fn a_newer_release_starts_a_rollout_and_an_older_or_pinned_one_doesnt() {
        let mut r = Rollout::default();
        assert!(release_found(&mut r, "0.2.0", T0));
        assert_eq!((r.target.as_deref(), r.stage), (Some("0.2.0"), Stage::Canary));
        assert!(!release_found(&mut r, "0.2.0", T0), "the same");
        assert!(!release_found(&mut r, "0.1.9", T0), "older");
        assert!(!release_found(&mut r, "0.3.0-dev", T0), "not a release");
        assert!(release_found(&mut r, "0.2.1", T0));
        assert_eq!(r.previous.as_deref(), Some("0.2.0"));
        r.pinned = true;
        assert!(!release_found(&mut r, "0.3.0", T0), "pinned");
        // By hand, even when pinned.
        set_target(&mut r, "0.3.0", T0).unwrap();
        assert_eq!(r.target.as_deref(), Some("0.3.0"));
        assert!(set_target(&mut r, "0.3.0", T0).is_err());
        assert!(set_target(&mut r, "x", T0).is_err());
    }

    #[test]
    fn the_quietest_server_that_takes_updates_is_the_canary() {
        let mut r = started("0.2.0");
        let mut off = member("off", "0.1.9", 0);
        off.auto_update = false;
        let mut gone = member("gone", "0.1.9", 0);
        gone.last_seen = T0 - 1000;
        let members = [member("busy", "0.1.9", 9), member("quiet", "0.1.9", 1), off, gone, member("there", "0.2.0", 0)];
        tick(&mut r, &members, T0);
        assert_eq!(r.canary.as_deref(), Some("quiet"));
        // Only the canary is told, and only because it's empty or it's been long enough.
        assert_eq!(update_for(&r, &members[1], T0), None, "a player is on it");
        assert_eq!(update_for(&r, &members[1], T0 + QUIET_WAIT), Some("0.2.0".into()));
        assert_eq!(update_for(&r, &members[0], T0 + QUIET_WAIT), None, "not the canary");
        let empty = member("quiet", "0.1.9", 0);
        assert_eq!(update_for(&r, &empty, T0), Some("0.2.0".into()));
    }

    #[test]
    fn a_healthy_canary_lets_the_rest_go_and_then_it_is_done() {
        let mut r = started("0.2.0");
        // "a" is the quieter, so it's the canary.
        let mut a = member("a", "0.1.9", 0);
        let mut b = member("b", "0.1.9", 1);
        tick(&mut r, &[a.clone(), b.clone()], T0);
        assert_eq!(r.canary.as_deref(), Some("a"));
        // The canary updates: watched for ten minutes, and nobody else is told meanwhile.
        a.version = "0.2.0".into();
        a.last_seen = T0 + 30;
        b.last_seen = T0 + 30;
        tick(&mut r, &[a.clone(), b.clone()], T0 + 30);
        assert_eq!(r.stage, Stage::Verifying);
        assert_eq!(update_for(&r, &Member { players: 0, ..b.clone() }, T0 + 60), None, "not until the canary has proved it");
        // Ten minutes on, still reporting: the rest are told (when empty).
        let later = T0 + 30 + HEALTHY_FOR;
        a.last_seen = later;
        b.last_seen = later;
        tick(&mut r, &[a.clone(), b.clone()], later);
        assert_eq!(r.stage, Stage::Rolling);
        assert_eq!(update_for(&r, &Member { players: 0, ..b.clone() }, later), Some("0.2.0".into()));
        assert_eq!(update_for(&r, &b, later), None, "a player is on it");
        assert_eq!(update_for(&r, &b, later + QUIET_WAIT), Some("0.2.0".into()), "after a while, whatever");
        // The other server arrives: done.
        b.version = "0.2.0".into();
        tick(&mut r, &[a, b], later + 60);
        assert_eq!(r.stage, Stage::Done);
    }

    #[test]
    fn a_canary_that_fails_stalls_or_vanishes_halts_the_rollout() {
        let failed = |version: &str| Updater {
            state: "rolled-back".into(),
            version: version.into(),
        };
        // Its updater says it couldn't.
        let mut r = started("0.2.0");
        let mut c = member("a", "0.1.9", 0);
        tick(&mut r, std::slice::from_ref(&c), T0);
        c.updater = Some(failed("0.2.0"));
        tick(&mut r, std::slice::from_ref(&c), T0 + 60);
        assert_eq!(r.stage, Stage::Halted);
        assert!(r.note.contains("couldn't update"));
        assert_eq!(update_for(&r, &c, T0 + 61), None);
        // It never updates.
        let mut r = started("0.2.0");
        let c = member("a", "0.1.9", 0);
        tick(&mut r, std::slice::from_ref(&c), T0);
        let late = Member {
            last_seen: T0 + CANARY_TIMEOUT + 1,
            ..c.clone()
        };
        tick(&mut r, std::slice::from_ref(&late), T0 + CANARY_TIMEOUT + 1);
        assert_eq!(r.stage, Stage::Halted);
        // It updates and then goes quiet.
        let mut r = started("0.2.0");
        let mut c = member("a", "0.1.9", 0);
        tick(&mut r, std::slice::from_ref(&c), T0);
        c.version = "0.2.0".into();
        tick(&mut r, std::slice::from_ref(&c), T0 + 10);
        assert_eq!(r.stage, Stage::Verifying);
        tick(&mut r, std::slice::from_ref(&c), T0 + 10 + FRESH + 1);
        assert_eq!(r.stage, Stage::Halted);
        assert!(r.note.contains("stopped reporting"));
    }

    #[test]
    fn a_halted_rollout_waits_for_an_admin_and_promote_lets_it_go() {
        let mut r = started("0.2.0");
        let c = member("a", "0.1.9", 0);
        tick(&mut r, std::slice::from_ref(&c), T0);
        halt(&mut r, "stopped by an admin");
        assert_eq!(update_for(&r, &c, T0), None);
        tick(&mut r, std::slice::from_ref(&c), T0 + 9999);
        assert_eq!(r.stage, Stage::Halted);
        promote(&mut r, T0 + 5).unwrap();
        assert_eq!(update_for(&r, &c, T0 + 6), Some("0.2.0".into()));
        assert!(promote(&mut Rollout::default(), T0).is_err());
    }

    #[test]
    fn pausing_tells_nobody_and_carries_over_to_the_next_release() {
        let mut r = started("0.2.0");
        r.paused = true;
        let c = member("a", "0.1.9", 0);
        tick(&mut r, std::slice::from_ref(&c), T0);
        assert_eq!((r.canary.clone(), update_for(&r, &c, T0)), (None, None));
        assert!(release_found(&mut r, "0.2.1", T0 + 1));
        assert!(r.paused, "still paused for the next release");
        assert_eq!(update_for(&r, &c, T0 + 1), None);
    }

    #[test]
    fn a_rollback_goes_to_the_release_before_at_once() {
        let mut r = started("0.2.0");
        assert!(roll_back(&mut r, T0).is_err(), "nothing before the first");
        assert!(release_found(&mut r, "0.2.1", T0));
        roll_back(&mut r, T0 + 1).unwrap();
        assert_eq!((r.target.as_deref(), r.stage, r.rollback), (Some("0.2.0"), Stage::Rolling, true));
        let busy = member("a", "0.2.1", 7);
        assert_eq!(update_for(&r, &busy, T0 + 2), Some("0.2.0".into()), "players or not");
        let mut done = busy.clone();
        done.version = "0.2.0".into();
        assert_eq!(update_for(&r, &done, T0 + 3), None);
    }

    #[test]
    fn nobody_is_told_who_doesnt_take_updates_who_runs_it_or_who_just_refused_it() {
        let mut r = started("0.2.0");
        r.stage = Stage::Rolling;
        let mut m = member("a", "0.1.9", 0);
        assert_eq!(update_for(&r, &m, T0), Some("0.2.0".into()));
        m.updater = Some(Updater {
            state: "failed".into(),
            version: "0.2.0".into(),
        });
        assert_eq!(update_for(&r, &m, T0), None, "its updater refused this release");
        m.updater = Some(Updater {
            state: "failed".into(),
            version: "0.1.5".into(),
        });
        assert_eq!(update_for(&r, &m, T0), Some("0.2.0".into()), "an older failure doesn't count");
        m.auto_update = false;
        assert_eq!(update_for(&r, &m, T0), None);
        assert_eq!(update_for(&Rollout::default(), &member("b", "0.1.9", 0), T0), None);
    }

    #[test]
    fn one_server_alone_is_its_own_canary() {
        let mut r = started("0.2.0");
        let mut only = member("only", "0.1.9", 0);
        tick(&mut r, std::slice::from_ref(&only), T0);
        assert_eq!(r.canary.as_deref(), Some("only"));
        only.version = "0.2.0".into();
        tick(&mut r, std::slice::from_ref(&only), T0 + 5);
        let later = Member {
            last_seen: T0 + HEALTHY_FOR + 5,
            ..only.clone()
        };
        tick(&mut r, std::slice::from_ref(&only), T0 + 6);
        tick(&mut r, std::slice::from_ref(&later), T0 + HEALTHY_FOR + 6);
        tick(&mut r, std::slice::from_ref(&later), T0 + HEALTHY_FOR + 7);
        assert_eq!(r.stage, Stage::Done);
    }

    #[test]
    fn release_numbers_are_strict() {
        assert_eq!(parse("0.2.0"), Some([0, 2, 0]));
        for bad in ["", "0.2", "0.2.0.1", "0.2.0-dev", "v0.2.0", "0.2.x", "../0.2.0", "0.2.0 ", "1234567890.0.0"] {
            assert_eq!(parse(bad), None, "{bad:?}");
        }
    }
}
