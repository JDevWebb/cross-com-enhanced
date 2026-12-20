//! Sending the game's logs to the server (see `crosscom_client_common::runs`): the run that
//! just ended once a game the launcher started exits, and any others still pending, also as the
//! launcher starts. Unless `send_logs = false` in `crosscom.toml`.
//!
//! The server only takes them from an address the account has played from lately, so a player
//! who hasn't played online from this PC yet has them wait (`Refused::NotSignedIn`).

use std::path::Path;
use std::time::Duration;
use std::time::SystemTime;

use crosscom_client_common::logging;
use crosscom_client_common::runs;
use crosscom_client_common::runs::Refused;
use crosscom_client_common::runs::Sent;
use crosscom_client_common::server_info;
use crosscom_client_common::system;

use crate::server;
use crate::settings;

/// How long one upload may take in all.
const TIMEOUT: Duration = Duration::from_secs(60);

/// What came of sending.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Outcome {
    /// The runs the server took, newest first.
    pub sent: Vec<Sent>,
    /// Why the rest weren't, if they weren't.
    pub refused: Option<Refused>,
    /// Nothing was tried: `send_logs = false`, or no server or account set up.
    pub off: bool,
}

/// Whether the game has `path` open: Windows won't let it be opened without sharing then.
#[cfg(windows)]
fn in_use(path: &Path) -> bool {
    use std::os::windows::fs::OpenOptionsExt;
    const ERROR_SHARING_VIOLATION: i32 = 32;
    match std::fs::OpenOptions::new().read(true).share_mode(0).open(path) {
        Ok(_) => false,
        Err(e) => e.raw_os_error() == Some(ERROR_SHARING_VIOLATION),
    }
}

/// Whether a process (the game, under Wine) has `path` open: its open files are in `/proc`.
#[cfg(target_os = "linux")]
fn in_use(path: &Path) -> bool {
    let Ok(path) = std::fs::canonicalize(path) else { return false };
    std::fs::read_dir("/proc")
        .into_iter()
        .flatten()
        .flatten()
        .filter(|p| p.file_name().to_string_lossy().bytes().all(|b| b.is_ascii_digit()))
        .any(|p| {
            std::fs::read_dir(p.path().join("fd"))
                .into_iter()
                .flatten()
                .flatten()
                .any(|fd| std::fs::read_link(fd.path()).is_ok_and(|to| to == path))
        })
}

#[cfg(not(any(windows, target_os = "linux")))]
fn in_use(_path: &Path) -> bool {
    false
}

/// Why the game's exit code isn't known.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitReason {
    /// No launcher-started process exit code was available: the game was watched by its log
    /// only (under Wine its process isn't the launcher's to wait for), its process ended before
    /// its code could be read, or the launcher got no code from the process it started.
    NoLauncher,
    /// The first exe exited cleanly and no relaunched game process was seen before the wait
    /// ended.
    RelaunchTimeout,
    /// The game was still running (its log still held open) when the watch's 24 hour cap came.
    StillOpen,
}

impl ExitReason {
    /// The name the server keeps and shows.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NoLauncher => "no_launcher",
            Self::RelaunchTimeout => "relaunch_timeout",
            Self::StillOpen => "still_open",
        }
    }
}

/// How the game a launcher run belongs to ended: its exit code when one was seen, or why none
/// is known (`None` when `code` is `Some`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Exit {
    pub code: Option<i32>,
    pub reason: Option<ExitReason>,
}

impl Exit {
    /// An exit code the launcher saw.
    #[must_use]
    pub const fn code(code: i32) -> Self {
        Self { code: Some(code), reason: None }
    }

    /// No exit code, with why.
    #[must_use]
    pub const fn unknown(reason: ExitReason) -> Self {
        Self { code: None, reason: Some(reason) }
    }
}

/// What the launcher knows of the process it started: the pid and when it started it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Launch {
    /// The pid of the first exe (`Child::id`), which relaunches the game through
    /// `Future Soldier.exe` and exits.
    pub pid: u32,
    /// When the launcher started it, taken before spawning it: the relaunched game process was
    /// created at or after this, so an unrelated game already running earlier isn't taken for
    /// it.
    pub at: SystemTime,
}

/// How long after the first exe exits the game has to show itself (a process started since the
/// launch, or under Wine its `crosscom.log` held open): longer than the old 15 s name-only
/// window for a slow relaunch, short enough not to hold a launcher up for one that never came.
const RELAUNCH_WAIT: Duration = Duration::from_secs(90);
/// The longest a watch waits for the game to end: a game can run a long time, not forever.
const AT_MOST: Duration = Duration::from_secs(24 * 3600);

/// A game-named process in a snapshot: its pid and when it started (Windows' 100 ns ticks since
/// 1601, `None` when the system wouldn't say).
#[cfg(any(windows, test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct GameProcess {
    pid: u32,
    started: Option<u64>,
}

/// What a look at the running game-named processes found.
#[cfg(any(windows, test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Look {
    /// The earliest game process created since the launcher started this run, other than the
    /// first exe itself: the relaunched game.
    fresh: Option<u32>,
    /// A game process was already running when the launcher started this run: a log held open
    /// may be its, not the relaunch's.
    older: bool,
}

/// Sorts a snapshot of game-named processes into the relaunch (a game started since the launcher
/// did, other than its first exe) and older games. Pure so the decision is tested off Windows.
#[cfg(any(windows, test))]
fn look(processes: &[GameProcess], launched_at: u64, first_pid: u32) -> Look {
    let mut older = false;
    let mut fresh: Option<(u64, u32)> = None;
    for process in processes {
        if process.pid == first_pid {
            continue;
        }
        match process.started {
            Some(started) if started >= launched_at => {
                if fresh.is_none_or(|(at, _)| started < at) {
                    fresh = Some((started, process.pid));
                }
            }
            // Started before the launcher's first exe (or its time is unknown): not the relaunch.
            _ => older = true,
        }
    }
    Look {
        fresh: fresh.map(|(_, pid)| pid),
        older,
    }
}

/// What watching the game after the launcher's first exe exited came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Watched {
    /// A relaunched game process ended, with its exit code when it could be read.
    #[cfg(any(windows, test))]
    Exited(Option<i32>),
    /// The game was still running (its log still held open) at the 24 h cap.
    StillOpen,
    /// The game's log was opened and then closed, with no process whose code the launcher could
    /// ask (under Wine the game isn't the launcher's to wait for).
    LogClosed,
    /// No relaunched game process (or, under Wine, held log) was seen before the wait ended.
    NotSeen,
}

/// The exit code and reason from what was watched. Pure so it's tested everywhere.
fn conclude(first: Option<i32>, watched: Watched) -> Exit {
    match watched {
        #[cfg(any(windows, test))]
        Watched::Exited(Some(code)) => Exit::code(code),
        #[cfg(any(windows, test))]
        Watched::Exited(None) => Exit::unknown(ExitReason::NoLauncher),
        Watched::LogClosed => Exit::unknown(ExitReason::NoLauncher),
        Watched::StillOpen => Exit::unknown(ExitReason::StillOpen),
        Watched::NotSeen => match first {
            // A clean first-exe exit with no relaunch seen isn't a clean game exit: the first exe
            // may have gone before the game started, or the game may start after the wait.
            Some(0) => Exit::unknown(ExitReason::RelaunchTimeout),
            // The first exe crashed before it could relaunch the game: its code is the game's.
            Some(code) => Exit::code(code),
            None => Exit::unknown(ExitReason::NoLauncher),
        },
    }
}

/// After the game the launcher started has exited (with `first`, its exit code), waits for the
/// game itself to end: the exe the launcher starts starts the game again through
/// `Future Soldier.exe` a moment later and exits, so the game is a new process, possibly with a
/// different pid and, on a slow launch, appearing later than the old 15 s name-only window.
///
/// On Windows a relaunch is recognised by its exe name and its process creation time: it must
/// have started after `launch` (so a game process already running isn't taken for it) and not be
/// the first exe. Once seen, that process is waited for (up to [`AT_MOST`]) and asked its exit
/// code. Under Wine the game's process isn't the launcher's to wait for, so `crosscom.log` being
/// held open is the evidence the game is running. The code when known, else why it isn't, so an
/// unknown code isn't sent as a clean exit.
#[must_use]
pub fn wait_for_game(game_dir: &Path, launch: Launch, first: Option<i32>) -> Exit {
    conclude(first, watch(game_dir, launch))
}

/// Windows ticks (100 ns since 1601-01-01) for a `SystemTime`, 0 before 1970.
#[cfg(windows)]
fn filetime(time: SystemTime) -> u64 {
    const EPOCH: u64 = 116_444_736_000_000_000;
    time.duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| EPOCH.saturating_add(u64::try_from(d.as_nanos() / 100).unwrap_or(u64::MAX)))
}

/// Every running process whose exe is the game's, with when it started.
#[cfg(windows)]
fn game_processes() -> Vec<GameProcess> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Diagnostics::ToolHelp::CreateToolhelp32Snapshot;
    use windows_sys::Win32::System::Diagnostics::ToolHelp::Process32FirstW;
    use windows_sys::Win32::System::Diagnostics::ToolHelp::Process32NextW;
    use windows_sys::Win32::System::Diagnostics::ToolHelp::PROCESSENTRY32W;
    use windows_sys::Win32::System::Diagnostics::ToolHelp::TH32CS_SNAPPROCESS;
    let mut found = Vec::new();
    // SAFETY: a snapshot of the processes, walked with a structure of the size it says, and
    // closed.
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snapshot.is_null() || snapshot as isize == -1 {
            return found;
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = u32::try_from(std::mem::size_of::<PROCESSENTRY32W>()).unwrap_or(0);
        let mut more = Process32FirstW(snapshot, &raw mut entry) != 0;
        while more {
            let len = entry.szExeFile.iter().position(|c| *c == 0).unwrap_or(entry.szExeFile.len());
            let name = String::from_utf16_lossy(&entry.szExeFile[..len]);
            if crate::progress::is_game_exe(&name) {
                found.push(GameProcess {
                    pid: entry.th32ProcessID,
                    started: process_started(entry.th32ProcessID),
                });
            }
            more = Process32NextW(snapshot, &raw mut entry) != 0;
        }
        CloseHandle(snapshot);
    }
    found
}

/// When process `pid` started, in Windows' 100 ns ticks since 1601, if it can be asked.
#[cfg(windows)]
fn process_started(pid: u32) -> Option<u64> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::GetProcessTimes;
    use windows_sys::Win32::System::Threading::OpenProcess;
    use windows_sys::Win32::System::Threading::PROCESS_QUERY_LIMITED_INFORMATION;
    // SAFETY: a handle opened only to read its times, closed after.
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            return None;
        }
        let mut created = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let mut exited = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let mut kernel = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let mut user = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let ok = GetProcessTimes(process, &raw mut created, &raw mut exited, &raw mut kernel, &raw mut user) != 0;
        CloseHandle(process);
        ok.then_some((u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime))
    }
}

/// What came of waiting for a process.
#[cfg(windows)]
enum Waited {
    /// The process ended; its exit code when Windows would give it.
    Exited(Option<i32>),
    /// It was still running when the wait ran out.
    StillRunning,
    /// It couldn't be opened: it ended in the meantime, or couldn't be watched.
    Gone,
}

/// Waits (`at_most`) for process `pid` to end and asks its exit code.
#[cfg(windows)]
fn exit_of(pid: u32, at_most: Duration) -> Waited {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
    use windows_sys::Win32::Foundation::WAIT_TIMEOUT;
    use windows_sys::Win32::System::Threading::GetExitCodeProcess;
    use windows_sys::Win32::System::Threading::OpenProcess;
    use windows_sys::Win32::System::Threading::WaitForSingleObject;
    use windows_sys::Win32::System::Threading::PROCESS_QUERY_LIMITED_INFORMATION;
    use windows_sys::Win32::System::Threading::PROCESS_SYNCHRONIZE;
    let wait = u32::try_from(at_most.as_millis()).unwrap_or(u32::MAX - 1);
    // SAFETY: a handle to the process, waited on, asked for its exit code and closed.
    unsafe {
        let process = OpenProcess(PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            return Waited::Gone;
        }
        let result = match WaitForSingleObject(process, wait) {
            WAIT_OBJECT_0 => {
                let mut code = 0u32;
                let ok = GetExitCodeProcess(process, &raw mut code) != 0;
                Waited::Exited(ok.then_some(i32::from_ne_bytes(code.to_ne_bytes())))
            }
            WAIT_TIMEOUT => Waited::StillRunning,
            _ => Waited::Gone,
        };
        CloseHandle(process);
        result
    }
}

#[cfg(windows)]
fn watch(game_dir: &Path, launch: Launch) -> Watched {
    use std::time::Instant;
    const EVERY: Duration = Duration::from_millis(250);
    let started = Instant::now();
    let launched_at = filetime(launch.at);
    let log = game_dir.join(logging::FILE_NAME);
    let mut log_seen = false;
    loop {
        let look = look(&game_processes(), launched_at, launch.pid);
        if let Some(pid) = look.fresh {
            let left = AT_MOST.saturating_sub(started.elapsed());
            if left.is_zero() {
                return Watched::StillOpen;
            }
            match exit_of(pid, left) {
                Waited::Exited(code) => return Watched::Exited(code),
                Waited::StillRunning => return Watched::StillOpen,
                // It ended between the snapshot and opening it: its code is gone.
                Waited::Gone => return Watched::Exited(None),
            }
        }
        let open = in_use(&log);
        // An older game may hold the same log: only count it when no earlier game is running.
        if open && !look.older {
            log_seen = true;
        }
        if log_seen && !open {
            return Watched::LogClosed;
        }
        if started.elapsed() >= AT_MOST {
            return Watched::StillOpen;
        }
        if !log_seen && started.elapsed() >= RELAUNCH_WAIT {
            return Watched::NotSeen;
        }
        std::thread::sleep(EVERY);
    }
}

#[cfg(not(windows))]
fn watch(game_dir: &Path, _launch: Launch) -> Watched {
    use std::time::Instant;
    const SETTLE: Duration = Duration::from_secs(5);
    const EVERY: Duration = Duration::from_secs(3);
    let log = game_dir.join(logging::FILE_NAME);
    // The second exe opens the log a moment after the first one exits.
    std::thread::sleep(SETTLE);
    // Under Wine (Steam, for a Steam copy, starts it and returns at once) the game takes longer
    // to open it: up to a minute and a half.
    let opening = Instant::now();
    while !in_use(&log) && opening.elapsed() < RELAUNCH_WAIT {
        std::thread::sleep(Duration::from_secs(1));
    }
    if !in_use(&log) {
        return Watched::NotSeen;
    }
    let started = Instant::now();
    while in_use(&log) {
        if started.elapsed() >= AT_MOST {
            return Watched::StillOpen;
        }
        std::thread::sleep(EVERY);
    }
    Watched::LogClosed
}

/// Moves the last run's `crosscom.log` in `game_dir` aside (see `runs::rotate`) unless a game
/// still has it open; the run's file name.
#[must_use]
pub fn finish_run(game_dir: &Path) -> Option<String> {
    if in_use(&game_dir.join(logging::FILE_NAME)) {
        return None;
    }
    let moved = runs::rotate(game_dir).ok()??;
    runs::prune(game_dir);
    moved.file_name().map(|n| n.to_string_lossy().into_owned())
}

/// Sends the pending runs in `game_dir` that were played on its server, as its account, to that
/// server; `exit` is the game's exit code (or why it's unknown) for the run it belongs to.
/// `launcher` is this launcher's version.
#[must_use]
pub fn send(game_dir: &Path, launcher: &str, exit: Option<(String, Exit)>) -> Outcome {
    let config = settings::client(game_dir);
    let Some(host) = config.server.as_deref().map(server::host).filter(|h| !h.is_empty()) else {
        return Outcome { off: true, ..Outcome::default() };
    };
    if !config.send_logs || config.username.is_empty() {
        return Outcome { off: true, ..Outcome::default() };
    }
    let private = runs::Private::of_this_pc(&config.username, &config.password);
    let (exit_code, exit_reason) = match exit {
        Some((run, ended)) => (ended.code.map(|code| (run.clone(), code)), ended.reason.map(|reason| (run, reason.as_str().to_owned()))),
        None => (None, None),
    };
    let meta = runs::Meta {
        account: config.username.clone(),
        client: launcher.to_owned(),
        launcher: Some(launcher.to_owned()),
        os: system::os_version(),
        exit: exit_code,
        exit_reason,
        exit_reason_default: Some(ExitReason::NoLauncher.as_str()),
        gpu: system::gpu_adapter(),
        mods: None,
        wer: system::wer_summary(),
    };
    // Only the runs played on this server, as this account: the password hidden is theirs.
    let (sent, refused) = runs::send_pending(game_dir, &host, &private, &meta, |body, headers| post(&host, headers, body));
    Outcome { sent, refused, off: false }
}

/// Posts a log to `host`: over HTTPS, or plain HTTP to a server set up by a private address
/// without HTTPS (`crosscom_client_common::http`).
fn post(host: &str, headers: &[(&'static str, String)], body: &[u8]) -> Result<(u16, Vec<u8>), String> {
    server_info::post(host, runs::PATH, headers, body, TIMEOUT).map_err(|e| e.0)
}

/// What the launcher says about an outcome.
#[must_use]
pub fn said(outcome: &Outcome) -> String {
    if outcome.off {
        return "Logs aren't sent: turned off, or no server and account set up.".into();
    }
    let sent = match outcome.sent.len() {
        0 => String::new(),
        1 => format!("Logs sent: report {}.", outcome.sent[0].id),
        n => format!("Logs of {n} games sent: report {} the latest.", outcome.sent[0].id),
    };
    let rest = match &outcome.refused {
        None if outcome.sent.is_empty() => "No logs waiting to be sent.".to_owned(),
        None => String::new(),
        Some(Refused::NotSignedIn) => "Logs wait until you've played online from this PC.".to_owned(),
        Some(why) => format!("Logs not sent: {why}. They'll go later."),
    };
    [sent, rest].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn a_file_held_open_is_in_use() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("crosscom.log");
        std::fs::write(&log, "x").unwrap();
        assert!(!in_use(&log));
        let held = std::fs::File::open(&log).unwrap();
        assert!(in_use(&log));
        drop(held);
        assert!(!in_use(&log));
    }

    #[test]
    fn a_relaunch_is_a_fresh_game_process_not_an_older_one() {
        let p = |pid, started| GameProcess { pid, started };
        let processes = [p(1, Some(900)), p(2, Some(1000)), p(3, Some(1500)), p(4, Some(1400))];
        let found = look(&processes, 1000, 2);
        assert_eq!(found.fresh, Some(4), "earliest game started since launch, not the first exe");
        assert!(found.older, "a game was already running");
        let only_new = [p(2, Some(1000)), p(3, Some(1500))];
        assert_eq!(look(&only_new, 1000, 2), Look { fresh: Some(3), older: false });
        // Started at the same tick as launch counts (clock granularity); started before doesn't.
        assert_eq!(look(&[p(3, Some(999))], 1000, 2).fresh, None);
        assert_eq!(look(&[p(3, Some(1000))], 1000, 2).fresh, Some(3));
        // A process whose start time can't be read isn't taken for the relaunch.
        let found = look(&[p(5, None), p(3, Some(1200))], 1000, 2);
        assert_eq!(found.fresh, Some(3));
        assert!(found.older, "it may be an old game holding the log");
    }

    #[test]
    fn an_unknown_exit_says_why() {
        let crash = -1_073_741_819;
        assert_eq!(conclude(Some(0), Watched::Exited(Some(0))), Exit::code(0));
        assert_eq!(conclude(Some(0), Watched::Exited(Some(crash))), Exit::code(crash));
        assert_eq!(conclude(Some(0), Watched::Exited(None)), Exit::unknown(ExitReason::NoLauncher));
        assert_eq!(conclude(Some(0), Watched::LogClosed), Exit::unknown(ExitReason::NoLauncher));
        assert_eq!(conclude(Some(0), Watched::StillOpen), Exit::unknown(ExitReason::StillOpen));
        // A clean first-exe exit without a relaunch seen isn't a clean game exit.
        let timeout = conclude(Some(0), Watched::NotSeen);
        assert_eq!(
            timeout,
            Exit {
                code: None,
                reason: Some(ExitReason::RelaunchTimeout)
            }
        );
        assert_eq!(timeout.code, None);
        // A crash code from the first exe (before it could relaunch) is still the game's code.
        assert_eq!(conclude(Some(crash), Watched::NotSeen), Exit::code(crash));
        assert_eq!(conclude(None, Watched::NotSeen), Exit::unknown(ExitReason::NoLauncher));
    }

    #[test]
    fn reasons_have_their_names() {
        assert_eq!(ExitReason::NoLauncher.as_str(), "no_launcher");
        assert_eq!(ExitReason::RelaunchTimeout.as_str(), "relaunch_timeout");
        assert_eq!(ExitReason::StillOpen.as_str(), "still_open");
    }

    #[test]
    fn says_what_happened() {
        let sent = |id: &str| Sent {
            run: "crosscom-20261115-123456.log".into(),
            id: id.into(),
        };
        let outcome = Outcome {
            sent: vec![sent("20261115-123456-ab12cd")],
            ..Outcome::default()
        };
        assert_eq!(said(&outcome), "Logs sent: report 20261115-123456-ab12cd.");
        let waiting = Outcome {
            refused: Some(Refused::NotSignedIn),
            ..Outcome::default()
        };
        assert_eq!(said(&waiting), "Logs wait until you've played online from this PC.");
        assert_eq!(said(&Outcome::default()), "No logs waiting to be sent.");
    }

    #[test]
    fn finishes_the_run_once() {
        let game = tempfile::tempdir().unwrap();
        assert_eq!(finish_run(game.path()), None);
        std::fs::write(game.path().join(logging::FILE_NAME), "1794746096.000 INFO  orbit Cross-Com 0.1.0 loaded\n").unwrap();
        assert_eq!(finish_run(game.path()).as_deref(), Some("crosscom-20261115-123456.log"));
        assert_eq!(finish_run(game.path()), None);
    }

    #[test]
    fn nothing_is_sent_when_turned_off() {
        let game = tempfile::tempdir().unwrap();
        assert!(send(game.path(), "0.1.0", None).off, "no settings");
        std::fs::write(game.path().join("crosscom.toml"), "server = \"192.0.2.1\"\nusername = \"Kozak\"\nsend_logs = false\n").unwrap();
        assert!(send(game.path(), "0.1.0", None).off);
    }
}
