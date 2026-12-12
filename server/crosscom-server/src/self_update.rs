//! Updating this server to a newer release, with the root updater's help (`deploy/linux`).
//!
//! The server runs unprivileged and can't change its own program. To update, it writes the release
//! it should run to `update-request` in its folder; the updater (a root service started by that
//! file) checks the release against the release key, swaps it in, restarts the server and puts the
//! old one back if the new one doesn't answer. It leaves its result in `update-status.json`, which
//! this reads (and `/api/info` shows).
//!
//! **On Windows** there's no root updater: the server checks GitHub itself as it starts
//! ([`update_on_start`]) and, when a newer release is out, puts it in its own place and starts it
//! (on by default; `auto_update = false` turns it off, and a server the launcher hosts is told
//! not to: it's the launcher's own copy, which moves with the launcher). It never updates while
//! running: only at a start, when nobody is playing on it.
//!
//! On Linux, only with `auto_update = true`: a server that hasn't opted in doesn't ask. Asking is for the
//! admin (`crosscom-server update 0.2.0`) now, and for the network's coordinator later; neither
//! can have the server run a release the release key hasn't signed, because the updater is what
//! checks, not this.

use std::io::Read as _;
use std::io::Write as _;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use std::time::Instant;

use serde::Deserialize;
use serde::Serialize;
use slog::info;
use slog::warn;
use slog::Logger;

use crate::clients;

/// The server in a release, for this platform.
#[cfg(windows)]
pub const ASSET: &str = "crosscom-server-windows-x86_64.exe";
#[cfg(not(windows))]
pub const ASSET: &str = "crosscom-server-linux-x86_64";
/// Set for the server an update starts, which doesn't look again: a release that doesn't say
/// what its tag says can't have it update in circles.
pub const JUST_UPDATED: &str = "CROSSCOM_JUST_UPDATED";

/// The request's file name, in the server's folder; `cross-com-update.path` starts the updater when
/// it appears.
pub const REQUEST: &str = "update-request";
/// Where the updater leaves its result (root's: this only reads it).
pub const STATUS: &str = "/var/lib/cross-com-update/update-status.json";
/// The most of the status file that's read.
const MAX_STATUS: u64 = 4096;

/// How an update went, as the updater recorded it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct Status {
    /// `ok`, `failed` or `rolled-back`.
    pub state: String,
    /// The release asked for.
    pub version: String,
    /// The release that ran before.
    #[serde(default)]
    pub from: String,
    /// When (Unix seconds).
    #[serde(default)]
    pub at: u64,
    /// Why, for a failure (the log has it; `/api/info` leaves it out).
    #[serde(default, skip_serializing)]
    pub message: String,
}

/// What `/api/info` says of updates: only a server that updates itself says anything.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Shown {
    /// Whether this server updates itself when asked.
    pub enabled: bool,
    /// How the last update went, if there has been one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last: Option<Status>,
}

/// Reads the updater's status from `path`, if it has left one that makes sense.
#[must_use]
pub fn status(path: &Path) -> Option<Status> {
    let file = std::fs::File::open(path).ok()?;
    let mut text = String::new();
    file.take(MAX_STATUS).read_to_string(&mut text).ok()?;
    let status: Status = serde_json::from_str(&text).ok()?;
    (clients::parse(&status.version).is_some() && matches!(status.state.as_str(), "ok" | "failed" | "rolled-back")).then_some(status)
}

/// Looks for a newer release as the server starts (on Windows), and when there is one, puts it
/// in this program's place and starts it with the same arguments. True when it's running: this
/// one is to exit. Not finding out (no network, GitHub down) or not being able to install is
/// logged and the server goes on as it is.
#[must_use]
pub fn update_on_start(logger: &Logger) -> bool {
    update_on_start_with(logger, clients::RELEASE, crosscom_release::latest, |latest| {
        let exe = std::env::current_exe().map_err(|e| format!("couldn't find this program: {e}"))?;
        // A release that didn't stay up on this machine isn't tried at every start.
        if std::fs::read_to_string(failed_marker(&exe)).is_ok_and(|v| v.trim() == latest.version) {
            return Err(format!(
                "{} didn't start on this machine before, so it isn't tried again; a newer release will be",
                latest.version
            ));
        }
        let (me, held) = crosscom_release::install_over_running(latest, clients::RELEASE, ASSET)?;
        let spawned = std::process::Command::new(&me).args(std::env::args_os().skip(1)).env(JUST_UPDATED, "1").spawn();
        drop(held);
        let went = match spawned {
            Ok(mut child) => match stays_up(&mut child, GRACE, Duration::from_millis(250)) {
                None => return Ok(()),
                Some(status) => format!("it stopped within {} s ({status})", GRACE.as_secs()),
            },
            Err(e) => format!("it didn't start ({e})"),
        };
        // The new one is no good here: this one, still running, goes back in its place and carries on.
        let _ = std::fs::write(failed_marker(&me), &latest.version);
        match crosscom_release::put_back(&me) {
            Ok(()) => Err(format!(
                "{} is in place but {went}: the old release is back, and this server goes on as it was",
                latest.version
            )),
            Err(e) => Err(format!(
                "{} is in place but {went}, and the old release couldn't be put back ({e}): put {}.old back by hand",
                latest.version,
                me.display()
            )),
        }
    })
}

/// How long the old server waits to see that the one it started stays up.
const GRACE: Duration = Duration::from_secs(20);

/// Where a release that didn't stay up is written down (next to the program).
#[must_use]
pub fn failed_marker(exe: &Path) -> PathBuf {
    crosscom_release::with_suffix(exe, ".update-failed")
}

/// Watches `child` for `grace`: `None` if it's still running at the end, otherwise how it ended.
fn stays_up(child: &mut std::process::Child, grace: Duration, poll: Duration) -> Option<std::process::ExitStatus> {
    let end = Instant::now() + grace;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) => {}
            // Can't tell: not something to undo an update over.
            Err(_) => return None,
        }
        if Instant::now() >= end {
            return None;
        }
        std::thread::sleep(poll);
    }
}

fn update_on_start_with(
    logger: &Logger,
    running: &str,
    latest: impl FnOnce() -> Result<crosscom_release::Latest, String>,
    install: impl FnOnce(&crosscom_release::Latest) -> Result<(), String>,
) -> bool {
    if std::env::var_os(JUST_UPDATED).is_some() {
        return false;
    }
    if let Some(why) = crosscom_release::why_not(running) {
        info!(
            logger,
            "Not looking for a newer release: {}",
            match why {
                crosscom_release::Why::Development => "this is a development build",
                crosscom_release::Why::NoKey => "this build has no release key",
            }
        );
        return false;
    }
    let latest = match latest() {
        Ok(latest) => latest,
        Err(e) => {
            warn!(logger, "Couldn't look for a newer release: {e}");
            return false;
        }
    };
    if !latest.newer_than(running) {
        info!(logger, "This is the newest release ({running})");
        return false;
    }
    info!(logger, "Cross-Com {} is out (this is {running}): updating", latest.version);
    match install(&latest) {
        Ok(()) => true,
        Err(e) => {
            warn!(logger, "Couldn't update to {}: {e}", latest.version);
            false
        }
    }
}

/// What the server says in `/api/info`, or nothing when it doesn't update itself.
#[must_use]
pub fn shown(enabled: bool, status_path: &Path) -> Option<Shown> {
    enabled.then(|| Shown {
        enabled,
        last: status(status_path),
    })
}

/// Why `version` can't be asked for, or the release number to write.
///
/// # Errors
/// It isn't `major.minor.patch` (a `-dev` build isn't a release), or isn't newer than `running`:
/// the updater goes back only to the copy it kept, which `rollback` asks for.
pub fn check_version(version: &str, running: &str, rollback: bool) -> Result<String, String> {
    let version = version.trim();
    let wanted = clients::parse(version)
        .filter(|_| version.chars().all(|c| c.is_ascii_digit() || c == '.'))
        .ok_or_else(|| format!("{version:?} isn't a release number (such as 0.2.0)"))?;
    let now = clients::parse(running).ok_or_else(|| format!("this server's own release, {running}, isn't a release number"))?;
    if wanted == now {
        return Err(format!("this server already runs {version}"));
    }
    if wanted < now && !rollback {
        return Err(format!(
            "{version} is older than the {running} that runs now; ask with --rollback to go back to the copy the last update kept"
        ));
    }
    Ok(version.to_owned())
}

/// Asks the updater for `version`: writes the request, whole, so the updater never reads half of it.
///
/// # Errors
/// The folder can't be written, or a request is waiting already.
pub fn request(dir: &Path, version: &str) -> Result<PathBuf, String> {
    let path = dir.join(REQUEST);
    if path.exists() {
        return Err(format!("a request is waiting already ({}): the updater hasn't taken it", path.display()));
    }
    let temp = dir.join(format!("{REQUEST}.tmp"));
    let written = std::fs::File::create(&temp).and_then(|mut f| {
        f.write_all(version.as_bytes())?;
        f.write_all(b"\n")?;
        f.sync_all()
    });
    written
        .and_then(|()| std::fs::rename(&temp, &path))
        .map_err(|e| format!("couldn't write {}: {e}", path.display()))?;
    Ok(path)
}

/// What `crosscom-server update [VERSION] [--rollback]` prints, and whether it worked.
#[must_use]
pub fn command(auto_update: bool, dir: &Path, status_path: &Path, version: Option<&str>, rollback: bool) -> (String, bool) {
    if cfg!(windows) {
        let mut out = format!(
            "This is Cross-Com {}. On Windows the server looks for a newer release when it starts{}.\n",
            clients::RELEASE,
            if auto_update { "" } else { ", but updating itself is off (auto_update = false)" }
        );
        if version.is_some() {
            out += "It doesn't update while it runs: stop it and start it again (or start the launcher, which hosts its own copy).\n";
        }
        return (out, version.is_none());
    }
    let Some(version) = version else {
        let mut out = format!(
            "This is Cross-Com {}; updating itself is {}.\n",
            clients::RELEASE,
            if auto_update { "on" } else { "off (auto_update)" }
        );
        match status(status_path) {
            Some(s) if s.state == "ok" => out += &format!("The last update, to {}, worked.\n", s.version),
            Some(s) if s.state == "rolled-back" => out += &format!("The last update, to {}, didn't answer, and {} is back: {}\n", s.version, s.from, s.message),
            Some(s) => out += &format!("The last update, to {}, failed: {}\n", s.version, s.message),
            None => out += "No update has been made here, or the updater isn't installed (deploy/linux/install-updater.sh).\n",
        }
        return (out, true);
    };
    if !auto_update {
        return (
            "This server doesn't update itself: set auto_update = true in its settings (and install the updater, deploy/linux/install-updater.sh).\n".into(),
            false,
        );
    }
    let checked = check_version(version, clients::RELEASE, rollback).and_then(|v| request(dir, &v).map(|path| (v, path)));
    match checked {
        Ok((v, path)) => (
            format!(
                "Asked the updater for {v} ({}). It checks the release and restarts the server; watch with `crosscom-server update`.\n",
                path.display()
            ),
            true,
        ),
        Err(e) => (format!("{e}\n"), false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quiet() -> Logger {
        Logger::root(slog::Discard, slog::o!())
    }

    #[test]
    fn a_newer_release_is_installed_at_a_start_and_nothing_else_is() {
        use crosscom_release::Latest;
        let installed = std::cell::Cell::new(0);
        let install = |_: &Latest| {
            installed.set(installed.get() + 1);
            Ok(())
        };
        // Newer: installed, and this one is to exit.
        assert!(update_on_start_with(&quiet(), "0.1.9", || Ok(Latest::announced("0.2.0")), install));
        assert_eq!(installed.get(), 1);
        // The same release, or an older one on GitHub: left alone.
        assert!(!update_on_start_with(&quiet(), "0.1.9", || Ok(Latest::announced("0.1.9")), install));
        assert!(!update_on_start_with(&quiet(), "0.1.9", || Ok(Latest::announced("0.1.8")), install));
        // A development build doesn't look at all.
        assert!(!update_on_start_with(&quiet(), "0.2.0-dev", || panic!("looked"), install));
        // GitHub unreachable, or the install refused: the server runs as it is.
        assert!(!update_on_start_with(&quiet(), "0.1.9", || Err("offline".into()), install));
        assert!(!update_on_start_with(&quiet(), "0.1.9", || Ok(Latest::announced("0.2.0")), |_| Err("not signed".into())));
        assert_eq!(installed.get(), 1);
    }

    #[test]
    fn a_server_that_stops_at_once_is_noticed_and_one_that_stays_isnt() {
        // `sh` here, `cmd` and `ping` (a few seconds of waiting) on Windows.
        let spawn = |dies: bool| {
            let mut c = if cfg!(windows) {
                let mut c = std::process::Command::new(if dies { "cmd" } else { "ping" });
                c.args(if dies { vec!["/C", "exit 3"] } else { vec!["-n", "6", "127.0.0.1"] });
                c
            } else {
                let mut c = std::process::Command::new("sh");
                c.args(["-c", if dies { "exit 3" } else { "sleep 5" }]);
                c
            };
            c.stdout(std::process::Stdio::null()).spawn().unwrap()
        };
        let mut dies = spawn(true);
        let status = stays_up(&mut dies, Duration::from_secs(5), Duration::from_millis(10));
        assert_eq!(status.and_then(|s| s.code()), Some(3));
        let mut stays = spawn(false);
        assert!(stays_up(&mut stays, Duration::from_millis(300), Duration::from_millis(10)).is_none());
        let _ = stays.kill();
        let _ = stays.wait();
    }

    /// What an update that didn't take relies on: the program that was running when it was moved to
    /// `.old` is still running, and goes back to its place while it runs.
    #[cfg(windows)]
    #[test]
    fn a_running_program_can_be_put_back_in_its_place() {
        let dir = std::env::temp_dir().join(format!("crosscom-runback-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("prog.exe");
        std::fs::copy(r"C:\Windows\System32\ping.exe", &exe).unwrap();
        let mut running = std::process::Command::new(&exe)
            .args(["-n", "8", "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        // The update: the running exe moves aside and the new one takes its place.
        let old = crosscom_release::with_suffix(&exe, ".old");
        std::fs::rename(&exe, &old).unwrap();
        std::fs::write(&exe, "new program").unwrap();
        assert!(running.try_wait().unwrap().is_none(), "the old one is still running from .old");
        // It didn't stay up: the old one goes back, while it runs.
        crosscom_release::put_back(&exe).unwrap();
        assert!(std::fs::metadata(&exe).unwrap().len() > 1000, "ping.exe is back");
        assert!(!old.exists());
        assert!(running.try_wait().unwrap().is_none(), "and keeps running");
        let _ = running.kill();
        let _ = running.wait();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_a_release_number_newer_than_this_one_is_asked_for() {
        assert_eq!(check_version("0.2.0", "0.1.9", false).as_deref(), Ok("0.2.0"));
        assert!(check_version("0.2.0-dev", "0.1.9", false).is_err());
        assert!(check_version("../0.2.0", "0.1.9", false).is_err());
        assert!(check_version("0.2", "0.1.9", false).is_err());
        assert!(check_version("0.1.9", "0.1.9", false).unwrap_err().contains("already"));
        assert!(check_version("0.1.8", "0.1.9", false).unwrap_err().contains("--rollback"));
        assert_eq!(check_version("0.1.8", "0.1.9", true).as_deref(), Ok("0.1.8"));
        // A build between releases (0.1.10-dev) counts as 0.1.10.
        assert_eq!(check_version("0.1.10", "0.1.9", false).as_deref(), Ok("0.1.10"));
    }

    #[test]
    fn a_request_is_written_whole_and_not_over_another() {
        let dir = tempfile::tempdir().unwrap();
        let path = request(dir.path(), "0.2.0").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "0.2.0\n");
        assert!(!dir.path().join("update-request.tmp").exists());
        assert!(request(dir.path(), "0.2.1").unwrap_err().contains("waiting"));
    }

    #[test]
    fn the_updaters_status_is_read_and_made_safe() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("status.json");
        assert_eq!(status(&file), None);
        std::fs::write(&file, r#"{"state":"ok","version":"0.2.0","from":"0.1.9","at":5,"message":"installed"}"#).unwrap();
        let s = status(&file).unwrap();
        assert_eq!((s.state.as_str(), s.version.as_str(), s.from.as_str(), s.at), ("ok", "0.2.0", "0.1.9", 5));
        // The reason stays in the log: the public answer has no message.
        assert!(!serde_json::to_string(&shown(true, &file).unwrap()).unwrap().contains("installed"));
        for bad in [r#"{"state":"weird","version":"0.2.0"}"#, r#"{"state":"ok","version":"x"}"#, "not json", ""] {
            std::fs::write(&file, bad).unwrap();
            assert_eq!(status(&file), None, "{bad}");
        }
        std::fs::write(&file, "x".repeat(10_000)).unwrap();
        assert_eq!(status(&file), None);
    }

    #[test]
    fn a_server_that_doesnt_update_itself_says_nothing_and_asks_nothing() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(shown(false, &dir.path().join("none")), None);
        let (said, ok) = command(false, dir.path(), &dir.path().join("none"), Some("99.0.0"), false);
        assert!(!ok && said.contains("auto_update"));
        assert!(!dir.path().join("update-request").exists());
    }

    #[cfg(not(windows))]
    #[test]
    fn the_command_asks_and_reports() {
        let dir = tempfile::tempdir().unwrap();
        let none = dir.path().join("none");
        let (said, ok) = command(true, dir.path(), &none, Some("99.0.0"), false);
        assert!(ok && said.contains("99.0.0"), "{said}");
        assert_eq!(std::fs::read_to_string(dir.path().join("update-request")).unwrap(), "99.0.0\n");
        let (said, ok) = command(true, dir.path(), &none, None, false);
        assert!(ok && said.contains("on"), "{said}");
    }
}
