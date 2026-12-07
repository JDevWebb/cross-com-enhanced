//! Rolling a release out to the member servers: every server that takes updates is told, each when
//! nobody is playing on it ([`QUIET_WAIT`] into the rollout, whatever). There is no first server
//! to try it on: the release is signed, the server's own updater checks it and puts the old
//! program back if the new one doesn't answer, and an updater that fails keeps its server from
//! being told again (see [`update_for`]).
//!
//! The stages are **rolling** (servers are told), **done** (they all run it), **halted** (an admin
//! stopped it, until `resume`) and **idle**. Nothing here reads a clock or a database: [`tick`]
//! and [`update_for`] take the state and the time, so every rule is tested.
//!
//! The coordinator only chooses *which signed release, and when*: the server asks its root
//! updater, which checks the release against the release key. A compromised coordinator can
//! delay an update or move a server one step; it can't have it run anything unsigned.

use serde::Serialize;

/// Seen this recently, a server counts as up (seconds).
pub const FRESH: i64 = 180;
/// A server with players on is told this long into the rollout whatever.
pub const QUIET_WAIT: i64 = 2 * 3600;

/// Where a rollout is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Stage {
    Idle,
    Rolling,
    Done,
    Halted,
}

impl Stage {
    pub fn name(self) -> &'static str {
        match self {
            Stage::Idle => "idle",
            Stage::Rolling => "rolling",
            Stage::Done => "done",
            Stage::Halted => "halted",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        [Stage::Idle, Stage::Rolling, Stage::Done, Stage::Halted].into_iter().find(|s| s.name() == text)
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
    /// When it reported that (the server's own clock): tells one report from another.
    pub at: i64,
}

impl Updater {
    /// It refused or went back from `target`, in a report an admin hasn't `retry`d (`cleared` is
    /// the `at` of the report they let go).
    fn failed_for(&self, target: &str, cleared: Option<i64>) -> bool {
        self.version == target && matches!(self.state.as_str(), "failed" | "rolled-back") && cleared != Some(self.at)
    }
}

/// What a member is for in the network. Only the admin sets it (`set-role`): a member's own word
/// about itself is never taken.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Role {
    /// Joined, and nothing more yet.
    #[default]
    None,
    /// The matchmaking server: sign-in, lobbies, the players' own relay.
    Mm,
    /// A relay node: forwards matches' traffic for players the matchmaking server hands it.
    Relay,
    /// A game server of its own (its own players, not part of matchmaking).
    Game,
}

impl Role {
    pub const ALL: [Role; 4] = [Role::None, Role::Mm, Role::Relay, Role::Game];

    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Role::None => "none",
            Role::Mm => "mm",
            Role::Relay => "relay",
            Role::Game => "game",
        }
    }

    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|r| r.name() == text)
    }
}

/// What the coordinator knows of a member server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Member {
    pub id: String,
    pub version: String,
    /// Whether it takes updates (the server's `auto_update`).
    pub auto_update: bool,
    /// Players signed in on it (its last heartbeat).
    pub players: u32,
    /// Its relay's ports in use (its last heartbeat; 0 from a server that doesn't say).
    pub relay_ports: u32,
    pub last_seen: i64,
    pub updater: Option<Updater>,
    /// The `at` of the failed report an admin said to retry past (see [`Updater::failed_for`]).
    pub cleared: Option<i64>,
    /// What the admin set for it.
    pub role: Role,
    pub region: Option<String>,
    /// The one address its joins and heartbeats are taken from, if pinned.
    pub pinned_ip: Option<String>,
    /// The relay ports it may hand out (`21032-21047`).
    pub ports: Option<String>,
    /// Whether the matchmaking server may use it.
    pub enabled: bool,
}

impl Member {
    fn fresh(&self, now: i64) -> bool {
        now - self.last_seen <= FRESH
    }

    /// Nobody plays on it and nothing is relayed through it.
    fn empty(&self) -> bool {
        self.players == 0 && self.relay_ports == 0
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
    begin(r, version, now);
    true
}

fn begin(r: &mut Rollout, version: &str, now: i64) {
    // What a rollback goes back to is a release the servers ran: the one before this, but only if
    // it got everywhere (or was itself a rollback's target); one that never did stays unnamed.
    let ran = r.stage == Stage::Done || r.rollback;
    let before = r.target.take();
    if ran {
        r.previous = before;
    }
    r.target = Some(version.to_owned());
    r.stage = Stage::Rolling;
    r.stage_since = now;
    r.rollback = false;
    r.note = if r.paused { "paused".into() } else { String::new() };
}

/// The admin sets the target by hand (the same as a release found, even when it's pinned).
pub fn set_target(r: &mut Rollout, version: &str, now: i64) -> Result<(), String> {
    let new = parse(version).ok_or_else(|| format!("{version:?} isn't a release number (such as 0.2.0)"))?;
    if let Some(t) = r.target.as_deref().and_then(parse) {
        if new == t {
            return Err(format!("{version} is the target already"));
        }
        if new < t {
            return Err(format!("{version} is older than the target: servers don't go back by `release`, use `rollback`"));
        }
    }
    begin(r, version, now);
    Ok(())
}

/// Puts every server back to the release before the target, at once: they go back to the copy their
/// last update kept (14 days).
pub fn roll_back(r: &mut Rollout, now: i64) -> Result<(), String> {
    if r.rollback {
        return Err("it's rolled back already: set the release you want with `release`".into());
    }
    let previous = r.previous.clone().ok_or("there's no release before this one to go back to")?;
    let was = r.target.take();
    r.target = Some(previous);
    r.previous = was;
    r.stage = Stage::Rolling;
    r.stage_since = now;
    r.rollback = true;
    // The release we left is still the newest on GitHub: it mustn't start again by itself.
    r.pinned = true;
    r.note = "rolled back; new releases are pinned until `unpin`".into();
    Ok(())
}

/// Stops a rollout where it is; nobody is told anything until it's resumed or a new release comes.
pub fn halt(r: &mut Rollout, why: &str) {
    r.stage = Stage::Halted;
    r.note = why.to_owned();
}

/// Lets a paused or halted rollout go on.
pub fn resume(r: &mut Rollout, now: i64) {
    r.paused = false;
    if r.stage == Stage::Halted && r.target.is_some() {
        r.stage = Stage::Rolling;
        r.stage_since = now;
        r.note = "resumed by an admin".into();
    } else if r.note == "paused" {
        r.note.clear();
    }
}

/// Moves a rollout along, given how the servers stand now: done when every server that takes
/// updates runs the target.
pub fn tick(r: &mut Rollout, members: &[Member], now: i64) {
    let Some(target) = r.target.as_deref() else { return };
    if r.paused || r.stage != Stage::Rolling {
        return;
    }
    if members.iter().filter(|m| m.auto_update && m.fresh(now)).all(|m| m.version == target) {
        r.stage = Stage::Done;
        r.note = "every server runs it".into();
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
    if m.updater.as_ref().is_some_and(|u| u.failed_for(target, m.cleared)) {
        return None;
    }
    // A server that comes in after the rollout was done is told as well.
    let allowed = matches!(r.stage, Stage::Rolling | Stage::Done);
    // A rollback goes out at once; an update waits for the server to be empty: no players, no
    // relay ports in use. After QUIET_WAIT it goes whatever, except to a relay node with ports in
    // use: that would cut matches in progress, and a relay frees its ports by itself once they
    // go quiet.
    let waited = now - r.stage_since >= QUIET_WAIT && !(m.role == Role::Relay && m.relay_ports > 0);
    let quiet = r.rollback || m.empty() || waited;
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
            relay_ports: 0,
            last_seen: T0,
            updater: None,
            cleared: None,
            role: Role::None,
            region: None,
            pinned_ip: None,
            ports: None,
            enabled: false,
        }
    }

    #[test]
    fn relay_ports_in_use_keep_an_update_back_and_a_relay_is_never_cut_off() {
        let r = started("0.2.0");
        let relaying = Member {
            relay_ports: 2,
            ..member("mm", "0.1.9", 0)
        };
        assert_eq!(update_for(&r, &relaying, T0), None, "no players, but matches go through its relay");
        assert_eq!(
            update_for(&r, &relaying, T0 + QUIET_WAIT),
            Some("0.2.0".into()),
            "a server of players is told after a while"
        );
        let relay = Member {
            role: Role::Relay,
            ..relaying.clone()
        };
        assert_eq!(update_for(&r, &relay, T0 + QUIET_WAIT * 10), None, "a relay node isn't, while ports are in use");
        let idle = Member { relay_ports: 0, ..relay.clone() };
        assert_eq!(update_for(&r, &idle, T0), Some("0.2.0".into()), "told as soon as it's quiet");
        let mut back = r.clone();
        back.rollback = true;
        assert_eq!(update_for(&back, &relay, T0), Some("0.2.0".into()), "a rollback goes whatever");
    }

    #[test]
    fn roles_by_name() {
        for r in Role::ALL {
            assert_eq!(Role::parse(r.name()), Some(r));
        }
        assert_eq!(Role::parse("admin"), None);
        assert_eq!(Role::default(), Role::None);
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
        assert_eq!((r.target.as_deref(), r.stage), (Some("0.2.0"), Stage::Rolling));
        assert!(!release_found(&mut r, "0.2.0", T0), "the same");
        assert!(!release_found(&mut r, "0.1.9", T0), "older");
        assert!(!release_found(&mut r, "0.3.0-dev", T0), "not a release");
        r.stage = Stage::Done;
        assert!(release_found(&mut r, "0.2.1", T0));
        assert_eq!(r.previous.as_deref(), Some("0.2.0"));
        // A release that never got everywhere isn't what a rollback goes back to.
        assert!(release_found(&mut r, "0.2.2", T0));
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
    fn every_server_is_told_at_once_each_when_it_is_empty() {
        let r = started("0.2.0");
        let (a, b) = (member("a", "0.1.9", 0), member("b", "0.1.9", 5));
        assert_eq!(update_for(&r, &a, T0), Some("0.2.0".into()), "empty: told now, with no first server to wait for");
        assert_eq!(update_for(&r, &b, T0), None, "players are on it");
        assert_eq!(update_for(&r, &b, T0 + QUIET_WAIT), Some("0.2.0".into()), "after a while, whatever");
        let mut done = a.clone();
        done.version = "0.2.0".into();
        assert_eq!(update_for(&r, &done, T0), None, "it runs it");
    }

    #[test]
    fn it_is_done_when_every_server_that_takes_updates_runs_it() {
        let mut r = started("0.2.0");
        let mut a = member("a", "0.1.9", 0);
        let mut off = member("off", "0.1.9", 0);
        off.auto_update = false;
        let gone = Member {
            last_seen: T0 - 1000,
            ..member("gone", "0.1.9", 0)
        };
        tick(&mut r, &[a.clone(), off.clone(), gone.clone()], T0);
        assert_eq!(r.stage, Stage::Rolling, "a doesn't run it yet");
        a.version = "0.2.0".into();
        tick(&mut r, &[a.clone(), off, gone], T0 + 60);
        assert_eq!(r.stage, Stage::Done, "a server that doesn't take updates, or isn't there, isn't waited for");
        // A server that joins later is still told.
        assert_eq!(update_for(&r, &member("late", "0.1.9", 0), T0 + 90), Some("0.2.0".into()));
    }

    #[test]
    fn a_halted_rollout_tells_nobody_until_it_is_resumed() {
        let mut r = started("0.2.0");
        let c = member("a", "0.1.9", 0);
        halt(&mut r, "stopped by an admin");
        assert_eq!(update_for(&r, &c, T0), None);
        tick(&mut r, std::slice::from_ref(&c), T0 + 9999);
        assert_eq!(r.stage, Stage::Halted);
        resume(&mut r, T0 + 5);
        assert_eq!(update_for(&r, &c, T0 + 6), Some("0.2.0".into()));
    }

    #[test]
    fn pausing_tells_nobody_and_carries_over_to_the_next_release() {
        let mut r = started("0.2.0");
        r.paused = true;
        let c = member("a", "0.1.9", 0);
        assert_eq!(update_for(&r, &c, T0), None);
        assert!(release_found(&mut r, "0.2.1", T0 + 1));
        assert!(r.paused, "still paused for the next release");
        assert_eq!(update_for(&r, &c, T0 + 1), None);
        resume(&mut r, T0 + 2);
        assert_eq!(update_for(&r, &c, T0 + 2), Some("0.2.1".into()));
    }

    #[test]
    fn a_rollback_goes_to_the_release_before_at_once() {
        let mut r = started("0.2.0");
        assert!(roll_back(&mut r, T0).is_err(), "nothing before the first");
        r.stage = Stage::Done;
        assert!(release_found(&mut r, "0.2.1", T0));
        roll_back(&mut r, T0 + 1).unwrap();
        assert_eq!((r.target.as_deref(), r.stage, r.rollback), (Some("0.2.0"), Stage::Rolling, true));
        assert!(r.pinned, "the release it left must not start again by itself");
        assert!(!release_found(&mut r, "0.2.1", T0 + 2), "GitHub's latest is still the bad one");
        assert!(roll_back(&mut r, T0 + 2).is_err(), "twice is an error");
        assert!(set_target(&mut r, "0.1.0", T0 + 2).is_err(), "an older release isn't set by hand");
        let busy = member("a", "0.2.1", 7);
        assert_eq!(update_for(&r, &busy, T0 + 2), Some("0.2.0".into()), "players or not");
        let mut done = busy.clone();
        done.version = "0.2.0".into();
        assert_eq!(update_for(&r, &done, T0 + 3), None);
    }

    #[test]
    fn nobody_is_told_who_doesnt_take_updates_who_runs_it_or_who_just_refused_it() {
        let r = started("0.2.0");
        let mut m = member("a", "0.1.9", 0);
        assert_eq!(update_for(&r, &m, T0), Some("0.2.0".into()));
        m.updater = Some(Updater {
            state: "failed".into(),
            version: "0.2.0".into(),
            at: 100,
        });
        assert_eq!(update_for(&r, &m, T0), None, "its updater refused this release");
        m.updater = Some(Updater {
            state: "rolled-back".into(),
            version: "0.2.0".into(),
            at: 100,
        });
        assert_eq!(update_for(&r, &m, T0), None, "or went back from it");
        // An admin's retry lets that report go; the same one doesn't block again, a new one does.
        m.updater = Some(Updater {
            state: "failed".into(),
            version: "0.2.0".into(),
            at: 100,
        });
        m.cleared = Some(100);
        assert_eq!(update_for(&r, &m, T0), Some("0.2.0".into()), "retried");
        m.updater.as_mut().unwrap().at = 200;
        assert_eq!(update_for(&r, &m, T0), None, "it failed again after the retry");
        m.cleared = None;
        m.updater = Some(Updater {
            state: "failed".into(),
            version: "0.1.5".into(),
            at: 100,
        });
        assert_eq!(update_for(&r, &m, T0), Some("0.2.0".into()), "an older failure doesn't count");
        m.auto_update = false;
        assert_eq!(update_for(&r, &m, T0), None);
        assert_eq!(update_for(&Rollout::default(), &member("b", "0.1.9", 0), T0), None);
    }

    #[test]
    fn release_numbers_are_strict() {
        assert_eq!(parse("0.2.0"), Some([0, 2, 0]));
        for bad in ["", "0.2", "0.2.0.1", "0.2.0-dev", "v0.2.0", "0.2.x", "../0.2.0", "0.2.0 ", "1234567890.0.0"] {
            assert_eq!(parse(bad), None, "{bad:?}");
        }
    }
}
