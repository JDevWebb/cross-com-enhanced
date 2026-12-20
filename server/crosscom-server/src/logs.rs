//! Players' logs: `POST /api/logs`, each run's client log, sent by the launcher after a game it
//! started ends, or by the client DLL for a game started without it. They help the host see what
//! went wrong in a player's game. See docs/hosting.md, "Players' logs".
//!
//! The body is the log (`text/plain`, the client has already taken the Windows user name and the
//! password out), at most 4 MiB. Headers say what's known about it, all optional:
//! `X-Crosscom-Account`, `-Client` (version), `-Launcher` (version), `-Exe` (`DX11` or `DX9`),
//! `-Os`, `-Run` (the run's file name), `-Exit` (the game's exit code), `-Exit-Reason` (why
//! the code is unknown: `no_launcher`, `relaunch_timeout` or `still_open`), and the optional
//! diagnostics `-Gpu` (adapter and driver version), `-Mods` (loaded third-party module
//! basenames) and `-Wer` (a recent game WER summary; whitelisted fields only).
//!
//! A log is only taken from an address the account it names signed in to the game from in the
//! last 24 hours (`Online::played_from`): the client DLL sends them and doesn't hold the player's
//! password for it, so where the player plays from stands in for one. Through a proxy, only over
//! HTTPS (`online_config`), and never from a web page. Then at most 20 an hour from an address,
//! 4 at once in all and 2 from one account, each within [`deadline`].
//!
//! - `201 {"id": "20261115-123456-ab12cd"}`: kept, as that report;
//! - `403`: logs turned off (`accept_logs = false`), or not signed in from this address lately;
//! - `411` without a Content-Length, `413` too big, `429` too many, `503` too many at once.
//!
//! Each is kept as `<logs_dir>/<YYYY-MM-DD>/<id>-<account>.log` with a `.json` beside it (the
//! headers, the client's address, when it came). Days older than `logs_keep_days` and, past
//! `logs_max_mb` in all, the oldest reports of the account taking the most space are deleted as
//! new ones come (see `prune`). Logs are never served
//! back over HTTP: `crosscom-server logs list` and `logs show ID` read them.

use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::net::IpAddr;
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use serde::Deserialize;
use serde::Serialize;

use crate::accounts::Accounts;
use crate::online::Online;
use crate::rate_limit::address_key;
use crate::signup::error;
use crate::signup::Answer;

pub const PATH: &str = "/api/logs";
/// The biggest log taken (the client sends at most 2 MiB).
pub const MAX_BODY: usize = 4 * 1024 * 1024;
/// How long one upload may take in all, at most (see [`deadline`]).
pub const DEADLINE: Duration = Duration::from_secs(60);
/// How long an upload may go without sending a byte.
pub const IDLE: Duration = Duration::from_secs(10);
/// The slowest an upload is waited for, past its first few seconds: a slow line still sends a
/// log of a few hundred KiB in seconds, and a client trickling a byte at a time can't hold one
/// of the few slots for the whole of [`DEADLINE`] on a small log.
const SLOWEST: u64 = 32 * 1024;
const GRACE: Duration = Duration::from_secs(10);
/// Uploads one account may have under way at once: the launcher and the client DLL may send
/// the same run together.
const AT_ONCE_PER_ACCOUNT: usize = 2;
/// Uploads an address may make in [`WINDOW`].
const MAX_PER_ADDRESS: u32 = 20;
const WINDOW: Duration = Duration::from_secs(60 * 60);
/// Uploads read at once; each is held in memory until it's written.
const MAX_AT_ONCE: usize = 4;
/// Addresses (and runs, for repeats) remembered.
const MAX_ENTRIES: usize = 10_000;
/// What one account may send in [`ACCOUNT_WINDOW`], so one can't push everyone else's logs out
/// of the space kept (`logs_max_mb`).
const MAX_PER_ACCOUNT: u32 = 48;
const MAX_BYTES_PER_ACCOUNT: u64 = 64 * 1024 * 1024;
const ACCOUNT_WINDOW: std::time::Duration = std::time::Duration::from_secs(24 * 3600);
/// The longest header value kept.
const MAX_VALUE: usize = 128;
/// The longest diagnostic header value kept (module names, WER summary).
const MAX_LONG_VALUE: usize = 512;
/// The longest exit reason kept.
const MAX_REASON: usize = 32;
/// The longest account name in a file name.
const MAX_NAME: usize = 32;

/// The settings (`accept_logs`, `logs_dir`, `logs_max_mb`, `logs_keep_days`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    pub accept: bool,
    pub dir: PathBuf,
    pub max_bytes: u64,
    pub keep_days: u32,
}

/// What's kept beside each log.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Report {
    pub id: String,
    /// When it came (Unix time) and as UTC.
    pub received: u64,
    pub received_utc: String,
    /// The client's address (behind a trusted proxy, the one it gives).
    pub address: String,
    pub account: String,
    pub client: Option<String>,
    pub launcher: Option<String>,
    pub exe: Option<String>,
    pub os: Option<String>,
    pub run: Option<String>,
    pub exit: Option<i64>,
    /// Why `exit` is unknown, when the sender said (`no_launcher`, `relaunch_timeout`,
    /// `still_open`); old reports have none.
    #[serde(default)]
    pub exit_reason: Option<String>,
    /// The display adapter and driver version, when the sender knew them.
    #[serde(default)]
    pub gpu: Option<String>,
    /// Loaded third-party module basenames (no paths), when the in-game client sent them.
    #[serde(default)]
    pub mods: Option<String>,
    /// The newest game WER summary from the last day (whitelisted fields, no paths).
    #[serde(default)]
    pub wer: Option<String>,
    pub bytes: u64,
}

pub struct Logs {
    settings: Settings,
    accounts: Arc<Accounts>,
    online: Arc<Online>,
    /// Uploads per address (as `address_key` counts it): when its window began, and how many.
    uploads: Mutex<HashMap<IpAddr, (Instant, u32)>>,
    /// Per account: since when, how many logs and how many bytes.
    by_account: Mutex<HashMap<u32, (Instant, u32, u64)>>,
    /// Runs already taken (account, run name) and their reports: the same run sent again (by the
    /// launcher and the DLL at once) gets the same report, with missing metadata filled from the
    /// later upload. Kept in memory only: a resend after a restart can be kept as a second report.
    taken: Mutex<HashMap<(String, String), String>>,
    at_once: Arc<AtomicUsize>,
    /// Uploads under way per account.
    account_at_once: Arc<Mutex<HashMap<u32, usize>>>,
    /// Writing and pruning, one at a time.
    store: Mutex<()>,
}

/// An upload let through [`Logs::check`]; counts against [`MAX_AT_ONCE`] and its account's
/// [`AT_ONCE_PER_ACCOUNT`] until dropped.
pub struct Slot {
    at_once: Arc<AtomicUsize>,
    account_at_once: Arc<Mutex<HashMap<u32, usize>>>,
    pid: u32,
    /// The body's length.
    pub len: usize,
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.at_once.fetch_sub(1, Ordering::AcqRel);
        let mut accounts = self.account_at_once.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(n) = accounts.get_mut(&self.pid) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                accounts.remove(&self.pid);
            }
        }
    }
}

/// How long an upload of `len` bytes may take: [`GRACE`] and the time at [`SLOWEST`], at most
/// [`DEADLINE`].
#[must_use]
pub fn deadline(len: usize) -> Duration {
    (GRACE + Duration::from_secs(len as u64 / SLOWEST)).min(DEADLINE)
}

/// The value of header `name` in `head` (the request line and headers), if given.
fn header<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.lines()
        .skip(1)
        .find_map(|l| l.split_once(':').filter(|(n, _)| n.trim().eq_ignore_ascii_case(name)).map(|(_, v)| v.trim()))
}

/// A header value as kept: no control characters, at most [`MAX_VALUE`] characters.
fn text(value: &str) -> String {
    value.chars().filter(|c| !c.is_control()).take(MAX_VALUE).collect::<String>().trim().to_owned()
}

/// A longer diagnostic header value: printable, bounded at [`MAX_LONG_VALUE`], None if empty.
fn long_text(value: &str) -> Option<String> {
    let value: String = value.chars().filter(|c| !c.is_control()).take(MAX_LONG_VALUE).collect();
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_owned())
}

/// An exit reason as kept: printable, on one line, at most [`MAX_REASON`] characters. The
/// values the launcher sends are `no_launcher`, `relaunch_timeout` and `still_open`.
fn reason(value: &str) -> Option<String> {
    let value = text(value);
    let value: String = value.chars().take(MAX_REASON).collect();
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_owned())
}

/// Part of a file name: only `A-Z a-z 0-9 . _ -`, not starting with a dot, at most `max`
/// characters; `unknown` when nothing's left.
pub fn file_part(value: &str, max: usize) -> String {
    let part: String = value.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')).take(max).collect();
    let part = part.trim_start_matches('.');
    if part.is_empty() {
        "unknown".into()
    } else {
        part.to_owned()
    }
}

/// `(year, month, day, hour, minute, second)` of a Unix time, UTC.
fn utc(secs: u64) -> (i64, u32, u32, u64, u64, u64) {
    let (y, m, d) = crate::news::civil_from_days(i64::try_from(secs / 86_400).unwrap_or(0));
    let rest = secs % 86_400;
    (y, m, d, rest / 3600, rest / 60 % 60, rest % 60)
}

/// A report ID: when it came (UTC) and six random hex digits, `20261115-123456-ab12cd`.
fn new_id(now: u64) -> String {
    let (y, mo, d, h, mi, s) = utc(now);
    format!("{y:04}{mo:02}{d:02}-{h:02}{mi:02}{s:02}-{:06x}", rand::random::<u32>() & 0xff_ffff)
}

/// Whether `id` is shaped as [`new_id`] makes them (and so safe in a path).
fn valid_id(id: &str) -> bool {
    let b = id.as_bytes();
    b.len() == 22
        && b.iter().enumerate().all(|(i, c)| match i {
            8 | 15 => *c == b'-',
            16.. => c.is_ascii_hexdigit() && !c.is_ascii_uppercase(),
            _ => c.is_ascii_digit(),
        })
}

/// The day folder (`YYYY-MM-DD`) of a report ID.
fn day_of(id: &str) -> String {
    format!("{}-{}-{}", &id[..4], &id[4..6], &id[6..8])
}

fn day(secs: u64) -> String {
    let (y, m, d, ..) = utc(secs);
    format!("{y:04}-{m:02}-{d:02}")
}

fn is_day(name: &str) -> bool {
    let b = name.as_bytes();
    b.len() == 10 && b.iter().enumerate().all(|(i, c)| if i == 4 || i == 7 { *c == b'-' } else { c.is_ascii_digit() })
}

fn now_secs() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

impl Logs {
    pub fn new(settings: Settings, accounts: Arc<Accounts>, online: Arc<Online>) -> Self {
        Self {
            settings,
            accounts,
            online,
            uploads: Mutex::default(),
            by_account: Mutex::default(),
            taken: Mutex::default(),
            at_once: Arc::default(),
            account_at_once: Arc::default(),
            store: Mutex::default(),
        }
    }

    /// Whether an upload with these headers, from `client`, is taken, before its body is read:
    /// a [`Slot`] for it, or the answer refusing it.
    pub fn check(&self, client: IpAddr, head: &str) -> Result<Slot, Answer> {
        self.check_at(client, head, Instant::now())
    }

    fn check_at(&self, client: IpAddr, head: &str, now: Instant) -> Result<Slot, Answer> {
        if !self.settings.accept {
            return Err(error("403 Forbidden", "this server doesn't take logs"));
        }
        let Some(len) = header(head, "content-length").and_then(|v| v.parse::<usize>().ok()) else {
            return Err(error("411 Length Required", "say the log's length (Content-Length)"));
        };
        if len > MAX_BODY {
            return Err(error("413 Content Too Large", "the log is too big: 4 MiB at most"));
        }
        // Who it is first: only addresses a player signed in from are counted below, so others
        // can't fill the counts' tables.
        let account = header(head, "x-crosscom-account").map(text).unwrap_or_default();
        let pid = self.accounts.pid(&account).ok().flatten().filter(|pid| self.online.played_from(*pid, client));
        let Some(pid) = pid else {
            return Err(error(
                "403 Forbidden",
                "sign in to the game first; logs are taken from players who have played from this address recently",
            ));
        };
        if !self.allow(client, now) {
            return Err(error("429 Too Many Requests", "too many logs from here; try again later"));
        }
        if !self.allow_account(pid, len as u64, now) {
            return Err(error("429 Too Many Requests", "too many logs from this account today; try again tomorrow"));
        }
        {
            let mut accounts = self.account_at_once.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let under_way = accounts.entry(pid).or_default();
            if *under_way >= AT_ONCE_PER_ACCOUNT {
                return Err(error("429 Too Many Requests", "this account is already sending logs; try again later"));
            }
            if self.at_once.fetch_add(1, Ordering::AcqRel) >= MAX_AT_ONCE {
                self.at_once.fetch_sub(1, Ordering::AcqRel);
                if *under_way == 0 {
                    accounts.remove(&pid);
                }
                return Err(error("503 Service Unavailable", "busy; try again later"));
            }
            *under_way += 1;
        }
        Ok(Slot {
            at_once: Arc::clone(&self.at_once),
            account_at_once: Arc::clone(&self.account_at_once),
            pid,
            len,
        })
    }

    /// Counts an upload from `client`; whether it's within the limit.
    fn allow(&self, client: IpAddr, now: Instant) -> bool {
        let mut uploads = self.uploads.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let key = address_key(client);
        if uploads.len() >= MAX_ENTRIES && !uploads.contains_key(&key) {
            uploads.retain(|_, (since, _)| now.duration_since(*since) < WINDOW);
            // Still full: the oldest goes, rather than refusing every new address.
            if uploads.len() >= MAX_ENTRIES {
                if let Some(oldest) = uploads.iter().min_by_key(|(_, (since, _))| *since).map(|(k, _)| *k) {
                    uploads.remove(&oldest);
                }
            }
        }
        let (since, count) = uploads.entry(key).or_insert((now, 0));
        if now.duration_since(*since) >= WINDOW {
            *since = now;
            *count = 0;
        }
        *count += 1;
        *count <= MAX_PER_ADDRESS
    }

    /// Counts a log of `bytes` from account `pid`; whether it's within the account's share.
    fn allow_account(&self, pid: u32, bytes: u64, now: Instant) -> bool {
        let mut accounts = self.by_account.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if accounts.len() >= MAX_ENTRIES && !accounts.contains_key(&pid) {
            accounts.retain(|_, (since, ..)| now.duration_since(*since) < ACCOUNT_WINDOW);
            if accounts.len() >= MAX_ENTRIES {
                if let Some(oldest) = accounts.iter().min_by_key(|(_, (since, ..))| *since).map(|(k, _)| *k) {
                    accounts.remove(&oldest);
                }
            }
        }
        let (since, count, total) = accounts.entry(pid).or_insert((now, 0, 0));
        if now.duration_since(*since) >= ACCOUNT_WINDOW {
            (*since, *count, *total) = (now, 0, 0);
        }
        if *count >= MAX_PER_ACCOUNT || *total + bytes > MAX_BYTES_PER_ACCOUNT {
            return false;
        }
        *count += 1;
        *total += bytes;
        true
    }

    /// Keeps a log [`Self::check`] let through: its body and headers, from `client`.
    pub fn store(&self, client: IpAddr, head: &str, body: &[u8]) -> (Answer, Option<Report>) {
        self.store_at(client, head, body, now_secs())
    }

    fn store_at(&self, client: IpAddr, head: &str, body: &[u8], now: u64) -> (Answer, Option<Report>) {
        let value = |name: &str| header(head, name).map(text).filter(|v| !v.is_empty());
        let long_value = |name: &str| header(head, name).and_then(long_text);
        let account = value("x-crosscom-account").unwrap_or_default();
        let run = value("x-crosscom-run");
        let created = |id: &str| ("201 Created", serde_json::json!({ "id": id }).to_string());
        let key = run.clone().map(|run| (account.to_lowercase(), run));
        if let Some(id) = key.as_ref().and_then(|k| self.taken.lock().ok()?.get(k).cloned()) {
            // A duplicate: the launcher and the in-game DLL can both send the same run. Keep the
            // log body already kept, but fill metadata it lacked (the later sender may know the
            // exit code/reason).
            let incoming = Report {
                id: id.clone(),
                account: account.clone(),
                client: value("x-crosscom-client"),
                launcher: value("x-crosscom-launcher"),
                exe: value("x-crosscom-exe"),
                os: value("x-crosscom-os"),
                exit: value("x-crosscom-exit").and_then(|v| v.parse().ok()),
                exit_reason: header(head, "x-crosscom-exit-reason").and_then(reason),
                gpu: value("x-crosscom-gpu"),
                mods: long_value("x-crosscom-mods"),
                wer: long_value("x-crosscom-wer"),
                ..Report::default()
            };
            let _store = self.store.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Err(e) = merge_duplicate(&self.settings.dir, &id, &incoming) {
                eprintln!("couldn't update metadata for duplicate report {id}: {e}");
            }
            return (created(&id), None);
        }
        let id = new_id(now);
        let (y, mo, d, h, mi, s) = utc(now);
        let report = Report {
            id: id.clone(),
            received: now,
            received_utc: format!("{y:04}-{mo:02}-{d:02} {h:02}:{mi:02}:{s:02} UTC"),
            address: client.to_canonical().to_string(),
            account: account.clone(),
            client: value("x-crosscom-client"),
            launcher: value("x-crosscom-launcher"),
            exe: value("x-crosscom-exe"),
            os: value("x-crosscom-os"),
            run,
            exit: value("x-crosscom-exit").and_then(|v| v.parse().ok()),
            exit_reason: header(head, "x-crosscom-exit-reason").and_then(reason),
            gpu: value("x-crosscom-gpu"),
            mods: long_value("x-crosscom-mods"),
            wer: long_value("x-crosscom-wer"),
            bytes: body.len() as u64,
        };
        let _store = self.store.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Err(e) = write(&self.settings.dir, &report, body) {
            return (error("500 Internal Server Error", &format!("couldn't keep the log: {e}")), None);
        }
        prune(&self.settings.dir, self.settings.keep_days, self.settings.max_bytes, now);
        if let Some(key) = key {
            let mut taken = self.taken.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if taken.len() >= MAX_ENTRIES {
                taken.clear();
            }
            taken.insert(key, id.clone());
        }
        (created(&id), Some(report))
    }
}

/// The file name (without extension) a report is kept under.
fn stem(report: &Report) -> String {
    format!("{}-{}", report.id, file_part(&report.account, MAX_NAME))
}

fn write(dir: &Path, report: &Report, body: &[u8]) -> std::io::Result<()> {
    let day = dir.join(day_of(&report.id));
    fs::create_dir_all(&day)?;
    let stem = stem(report);
    fs::write(day.join(format!("{stem}.log")), body)?;
    let mut json = serde_json::to_vec_pretty(report).map_err(std::io::Error::other)?;
    json.push(b'\n');
    fs::File::create(day.join(format!("{stem}.json")))?.write_all(&json)
}

/// The day folders in `dir`, oldest first.
fn days(dir: &Path) -> Vec<(String, PathBuf)> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut days: Vec<(String, PathBuf)> = entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| Some((e.file_name().into_string().ok().filter(|n| is_day(n))?, e.path())))
        .collect();
    days.sort();
    days
}

/// The files in a day folder, by name (oldest report first), with their sizes.
fn files(day: &Path) -> Vec<(String, PathBuf, u64)> {
    let Ok(entries) = fs::read_dir(day) else {
        return Vec::new();
    };
    let mut files: Vec<(String, PathBuf, u64)> = entries
        .flatten()
        .filter_map(|e| {
            let meta = e.metadata().ok().filter(fs::Metadata::is_file)?;
            Some((e.file_name().into_string().ok()?, e.path(), meta.len()))
        })
        .collect();
    files.sort();
    files
}

/// One report's files (its log and what's kept beside it), as pruning sees them.
struct Kept {
    files: Vec<PathBuf>,
    bytes: u64,
}

/// Deletes the days older than `keep_days`, then reports until the rest come to at most
/// `max_bytes`: each time the oldest of the account taking the most space, so an account that
/// sends a lot (or many accounts' worth, from one player) only pushes out its own logs, and the
/// other players' stay. With one account, or all alike, it's simply the oldest first.
fn prune(dir: &Path, keep_days: u32, max_bytes: u64, now: u64) {
    let oldest_kept = day(now.saturating_sub(u64::from(keep_days) * 86_400));
    let mut kept_days = Vec::new();
    for (name, path) in days(dir) {
        if name < oldest_kept {
            let _ = fs::remove_dir_all(&path);
        } else {
            kept_days.push(path);
        }
    }
    // Per account (as the file names say; other files count as one more), its reports oldest
    // first: report IDs start with when they came, and the days are in order.
    let mut by_account: HashMap<String, (u64, std::collections::VecDeque<Kept>)> = HashMap::new();
    let mut total = 0;
    for day in &kept_days {
        // By file name (without its extension): a report's log and JSON go together.
        let mut reports: std::collections::BTreeMap<String, (String, Kept)> = std::collections::BTreeMap::new();
        for (name, path, size) in files(day) {
            let stem = name.rsplit_once('.').map_or(name.as_str(), |(stem, _)| stem).to_owned();
            total += size;
            let account = match stem.get(..22).filter(|id| valid_id(id)) {
                Some(_) => stem.get(23..).unwrap_or_default().to_lowercase(),
                None => String::new(),
            };
            let (_, report) = reports.entry(stem).or_insert_with(|| (account, Kept { files: Vec::new(), bytes: 0 }));
            report.files.push(path);
            report.bytes += size;
        }
        for (account, report) in reports.into_values() {
            let (bytes, queue) = by_account.entry(account).or_default();
            *bytes += report.bytes;
            queue.push_back(report);
        }
    }
    while total > max_bytes {
        // The account taking the most space (on a tie, by name: the same one each time).
        let Some(account) = by_account
            .iter()
            .filter(|(_, (_, queue))| !queue.is_empty())
            .max_by(|a, b| a.1 .0.cmp(&b.1 .0).then_with(|| b.0.cmp(a.0)))
            .map(|(account, _)| account.clone())
        else {
            break;
        };
        let Some((bytes, queue)) = by_account.get_mut(&account) else {
            break;
        };
        let Some(report) = queue.pop_front() else {
            break;
        };
        for file in &report.files {
            let _ = fs::remove_file(file);
        }
        *bytes -= report.bytes;
        total -= report.bytes;
    }
    for day in kept_days {
        // Only succeeds when empty.
        let _ = fs::remove_dir(day);
    }
}

/// The reports kept in `dir`, newest first.
#[must_use]
pub fn list(dir: &Path) -> Vec<Report> {
    let mut reports: Vec<Report> = days(dir)
        .iter()
        .flat_map(|(_, day)| files(day))
        .filter(|(name, ..)| name.ends_with(".json"))
        .filter_map(|(_, path, _)| serde_json::from_slice(&fs::read(path).ok()?).ok())
        .filter(|r: &Report| valid_id(&r.id))
        .collect();
    reports.sort_by(|a, b| b.id.cmp(&a.id));
    reports
}

/// The log of report `id`, if it's kept.
#[must_use]
pub fn find(dir: &Path, id: &str) -> Option<PathBuf> {
    if !valid_id(id) {
        return None;
    }
    let prefix = format!("{id}-");
    files(&dir.join(day_of(id)))
        .into_iter()
        .find(|(name, ..)| name.starts_with(&prefix) && name.ends_with(".log"))
        .map(|(_, path, _)| path)
}

/// The report kept for `id` (the JSON beside its log), if it's kept.
#[must_use]
pub fn report(dir: &Path, id: &str) -> Option<Report> {
    let path = report_path(dir, id)?;
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

/// The JSON file of report `id`, if it's kept.
fn report_path(dir: &Path, id: &str) -> Option<PathBuf> {
    if !valid_id(id) {
        return None;
    }
    let prefix = format!("{id}-");
    files(&dir.join(day_of(id)))
        .into_iter()
        .find(|(name, ..)| name.starts_with(&prefix) && name.ends_with(".json"))
        .map(|(_, path, _)| path)
}

/// Fills metadata a kept report lacks from a duplicate of the same run. The first log body and
/// the report's identity stay; returns an error only if the kept JSON can't be read/written.
fn merge_duplicate(dir: &Path, id: &str, incoming: &Report) -> Result<(), String> {
    fn fill<T: Clone>(slot: &mut Option<T>, new: &Option<T>, changed: &mut bool) {
        if slot.is_none() {
            if let Some(value) = new {
                *slot = Some(value.clone());
                *changed = true;
            }
        }
    }
    let Some(path) = report_path(dir, id) else {
        return Ok(());
    };
    let bytes = fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut kept: Report = serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut changed = false;
    fill(&mut kept.client, &incoming.client, &mut changed);
    fill(&mut kept.launcher, &incoming.launcher, &mut changed);
    fill(&mut kept.exe, &incoming.exe, &mut changed);
    fill(&mut kept.os, &incoming.os, &mut changed);
    fill(&mut kept.exit, &incoming.exit, &mut changed);
    fill(&mut kept.exit_reason, &incoming.exit_reason, &mut changed);
    fill(&mut kept.gpu, &incoming.gpu, &mut changed);
    fill(&mut kept.mods, &incoming.mods, &mut changed);
    fill(&mut kept.wer, &incoming.wer, &mut changed);
    if !changed {
        return Ok(());
    }
    let mut json = serde_json::to_vec_pretty(&kept).map_err(|e| e.to_string())?;
    json.push(b'\n');
    fs::write(&path, &json).map_err(|e| format!("{}: {e}", path.display()))
}

/// A report's metadata, as `logs show REPORT` prints it above the log.
#[must_use]
pub fn detail(report: &Report) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "Report: {}", report.id);
    let _ = writeln!(out, "Received: {}", report.received_utc);
    let _ = writeln!(out, "Account: {}", report.account);
    let _ = writeln!(out, "Address: {}", report.address);
    let _ = writeln!(out, "Client: {}", report.client.as_deref().unwrap_or("-"));
    let _ = writeln!(out, "Launcher: {}", report.launcher.as_deref().unwrap_or("-"));
    let _ = writeln!(out, "Exe: {}", report.exe.as_deref().unwrap_or("-"));
    let _ = writeln!(out, "OS: {}", report.os.as_deref().unwrap_or("-"));
    let _ = writeln!(out, "Run: {}", report.run.as_deref().unwrap_or("-"));
    let _ = writeln!(out, "Exit: {}", report.exit.map_or_else(|| "-".to_owned(), exit_text));
    let _ = writeln!(out, "Exit reason: {}", report.exit_reason.as_deref().unwrap_or("-"));
    let _ = writeln!(out, "GPU: {}", report.gpu.as_deref().unwrap_or("-"));
    let _ = writeln!(out, "Mods: {}", report.mods.as_deref().unwrap_or("-"));
    let _ = writeln!(out, "WER: {}", report.wer.as_deref().unwrap_or("-"));
    let _ = writeln!(out, "Bytes: {}", report.bytes);
    out
}

/// `crosscom-server logs list`: the reports, newest first, one a line.
#[must_use]
pub fn listing(reports: &[Report]) -> String {
    let mut out = format!(
        "{:<22}  {:<23}  {:<16}  {:>9}  {:<4}  {:<8}  {}\n",
        "REPORT", "RECEIVED", "ACCOUNT", "BYTES", "EXE", "CLIENT", "EXIT"
    );
    for r in reports {
        // Values are kept printable (`text`); `{:?}`-free so they read as they are.
        out.push_str(&format!(
            "{:<22}  {:<23}  {:<16}  {:>9}  {:<4}  {:<8}  {}\n",
            r.id,
            r.received_utc,
            r.account,
            r.bytes,
            r.exe.as_deref().unwrap_or("-"),
            r.client.as_deref().unwrap_or("-"),
            exit_column(r.exit, r.exit_reason.as_deref())
        ));
    }
    out
}

/// An exit code as people know it, or `- (reason)` when it's unknown for a recorded reason.
fn exit_column(exit: Option<i64>, reason: Option<&str>) -> String {
    exit.map_or_else(|| reason.map_or_else(|| "-".to_owned(), |why| format!("- ({why})")), exit_text)
}

/// A game's exit code as people know it: a Windows crash's in hex (0xC0000005, with what it
/// means when it's a common one), others as they are.
fn exit_text(code: i64) -> String {
    let Ok(crash) = u32::try_from(code).or_else(|_| i32::try_from(code).map(|c| c.cast_unsigned())) else {
        return code.to_string();
    };
    if crash < 0xC000_0000 {
        return code.to_string();
    }
    let what = match crash {
        0xC000_0005 => " (crash: access violation)",
        0xC000_001D => " (crash: illegal instruction)",
        0xC000_00FD => " (crash: stack overflow)",
        0xC000_0374 => " (crash: heap corruption)",
        0xC000_0409 => " (crash: stack buffer overrun)",
        _ => " (crash)",
    };
    format!("0x{crash:08X}{what}")
}

use std::collections::BTreeMap;
use std::collections::HashSet;
use std::fmt::Write as _;

/// How many signatures `logs stats` shows in full, and in its list of new ones.
const STATS_TOP: usize = 20;
/// What a signature shows for a stack frame or last action its log doesn't have.
const STATS_NONE: &str = "-";

/// Today's date in UTC as `YYYY-MM-DD`: `logs stats`'s reference day.
#[must_use]
pub fn today() -> String {
    day(now_secs())
}

/// Days since 1970-01-01 of a real `YYYY-MM-DD` day, if it is one.
fn stats_day_number(day: &str) -> Option<i64> {
    if !is_day(day) {
        return None;
    }
    let year: i64 = day[..4].parse().ok()?;
    let month: u32 = day[5..7].parse().ok()?;
    let date: u32 = day[8..10].parse().ok()?;
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = i64::from(month);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + i64::from(date) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    // Reject days that aren't on the calendar (2026-02-31 and the like).
    (crate::news::civil_from_days(days) == (year, month, date)).then_some(days)
}

/// A day since 1970-01-01 as `YYYY-MM-DD`.
fn stats_day_text(number: i64) -> String {
    let (y, m, d) = crate::news::civil_from_days(number);
    format!("{y:04}-{m:02}-{d:02}")
}

/// The UTC day a report belongs to: its ID starts with when it came (the JSON's `received_utc`
/// or `received` stand in for a hand-made report with no valid ID).
fn report_day(report: &Report) -> Option<String> {
    if valid_id(&report.id) {
        return Some(day_of(&report.id));
    }
    if let Some(day) = report.received_utc.get(..10).filter(|d| is_day(d)) {
        return Some(day.to_owned());
    }
    (report.received != 0).then(|| day(report.received))
}

/// The message of a client log line (`1794746096.000 ERROR orbit ...`): the timestamp, level
/// and target/source are stripped. A line without that prefix is its own message.
fn log_message(line: &str) -> &str {
    let line = line.trim_end_matches('\r');
    let trimmed = line.trim();
    let Some((when, rest)) = take_token(trimmed) else {
        return "";
    };
    let stamp = when.split_once('.').map_or(when, |(seconds, _)| seconds);
    if stamp.is_empty() || !stamp.bytes().all(|b| b.is_ascii_digit()) {
        return trimmed;
    }
    if let Some((_, millis)) = when.split_once('.') {
        if millis.is_empty() || !millis.bytes().all(|b| b.is_ascii_digit()) {
            return trimmed;
        }
    }
    let Some((level, rest)) = take_token(rest) else {
        return trimmed;
    };
    if !matches!(level, "ERROR" | "WARN" | "INFO" | "DEBUG" | "TRACE") {
        return trimmed;
    }
    let Some((_target, message)) = take_token(rest) else {
        return trimmed;
    };
    message.trim()
}

/// `text`'s first whitespace-delimited token and what follows, skimming whitespace around both.
fn take_token(text: &str) -> Option<(&str, &str)> {
    let text = text.trim_start();
    if text.is_empty() {
        return None;
    }
    let end = text.find(char::is_whitespace).unwrap_or(text.len());
    Some((&text[..end], text[end..].trim_start()))
}

/// The first frame of a `Stack: ...` message (the top of the stack), as `module+offset`; a bare
/// address becomes `<address>`, since it moves with ASLR from run to run.
fn first_stack_frame(message: &str) -> Option<String> {
    let list = message.strip_prefix("Stack:")?.trim();
    let first = list.split(',').next()?.trim();
    // Stack frames are written like `[esp+0x0] module+offset`; the slot isn't part of the frame.
    let first = match first.strip_prefix('[') {
        Some(rest) => rest.split_once(']').map_or(rest, |(_, frame)| frame.trim()),
        None => first,
    };
    let first = first.trim();
    if first.is_empty() {
        return None;
    }
    // crash.rs logs `0x<absolute> (<module>+0x<offset>)`: keep the module-relative part, which
    // doesn't move with ASLR.
    if let Some(open) = first.rfind('(') {
        if let Some(inner) = first[open + 1..].strip_suffix(')') {
            let inner = inner.trim();
            if inner.contains('+') {
                return Some(inner.to_owned());
            }
        }
    }
    if first.starts_with("0x") || first.starts_with("0X") {
        return Some("<address>".to_owned());
    }
    Some(first.to_owned())
}

fn is_word_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

fn boundary_before(bytes: &[u8], i: usize) -> bool {
    i == 0 || !is_word_byte(bytes[i - 1])
}

fn boundary_after(bytes: &[u8], end: usize) -> bool {
    end >= bytes.len() || !is_word_byte(bytes[end])
}

/// `text` with whole-word occurrences of the report's own account name (3+ ASCII characters)
/// replaced by `<account>`: the same action signed in as two players is one signature. Matching
/// is case-insensitive, and an account name inside another word (`Kozak2`) isn't touched.
fn replace_account(text: &str, account: &str) -> String {
    let account = account.trim();
    if account.chars().count() < 3 || !account.is_ascii() {
        return text.to_owned();
    }
    let needle = account.to_ascii_lowercase();
    let lower = text.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    let mut from = 0;
    while let Some(relative) = lower[from..].find(&needle) {
        let start = from + relative;
        let end = start + needle.len();
        if boundary_before(bytes, start) && boundary_after(bytes, end) {
            out.push_str(&text[last..start]);
            out.push_str("<account>");
            last = end;
            from = end;
        } else {
            from = start + 1;
        }
    }
    if last == 0 {
        return text.to_owned();
    }
    out.push_str(&text[last..]);
    out
}

/// How a last action is grouped: one line, control characters and repeated whitespace
/// collapsed, the report's account name replaced by `<account>`, and the changing parts of a
/// message replaced by placeholders:
/// - IPv4 addresses (with an optional port) and bracketed IPv6 addresses: `<ip>`;
/// - `YYYY-MM-DD` dates and `HH:MM:SS[.fff]` or epoch times: `<date>` and `<time>`;
/// - `0x` hex values (addresses, register values, protocol IDs): `<hex>`;
/// - report/run IDs (`YYYYMMDD-HHMMSS[-xxxxxx]`), compact date-times and UUIDs: `<id>`;
/// - standalone decimal numbers (`1280x720` and digits inside words such as `Dx11` stay):
///   `<num>`.
///
/// Resolutions (`1280x720`), short numbers, other words and punctuation stay as they are.
fn normalise_action(message: &str, account: &str) -> String {
    let flat = message.chars().map(|c| if c.is_control() { ' ' } else { c }).collect::<String>();
    let flat = flat.split_whitespace().collect::<Vec<_>>().join(" ");
    let named = replace_account(&flat, account);
    let bytes = named.as_bytes();
    let mut out = String::with_capacity(named.len());
    let mut i = 0;
    while i < bytes.len() {
        if let Some((end, placeholder)) = volatile_at(&named, i) {
            out.push_str(placeholder);
            i = end;
        } else {
            let ch = named[i..].chars().next().unwrap_or('\u{fffd}');
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

/// What changing part of an action starts at byte `i`, as the end of it and its placeholder.
fn volatile_at(text: &str, i: usize) -> Option<(usize, &'static str)> {
    let bytes = text.as_bytes();
    let byte = *bytes.get(i)?;
    if byte == b'[' {
        return bracketed_ipv6_end(bytes, i).map(|end| (end, "<ip>"));
    }
    if byte.is_ascii_digit() {
        if let Some(end) = ipv4_end(bytes, i) {
            return Some((end, "<ip>"));
        }
        if let Some(end) = id_end(bytes, i) {
            return Some((end, "<id>"));
        }
        if iso_date_at(bytes, i) {
            return Some((i + 10, "<date>"));
        }
        if let Some(end) = clock_end(bytes, i) {
            return Some((end, "<time>"));
        }
        if let Some(end) = epoch_end(bytes, i) {
            return Some((end, "<time>"));
        }
    }
    if byte.is_ascii_hexdigit() {
        if let Some(end) = uuid_end(bytes, i) {
            return Some((end, "<id>"));
        }
    }
    if byte == b'0' && bytes.get(i + 1).is_some_and(|next| *next == b'x' || *next == b'X') {
        if let Some(end) = hex_end(bytes, i) {
            return Some((end, "<hex>"));
        }
    }
    if byte.is_ascii_digit() {
        if let Some(end) = decimal_end(bytes, i) {
            return Some((end, "<num>"));
        }
    }
    None
}

/// A dotted-quad IPv4 address (each octet 0–255) and an optional `:port`, at byte `i`.
fn ipv4_end(bytes: &[u8], i: usize) -> Option<usize> {
    if i > 0 && (is_word_byte(bytes[i - 1]) || bytes[i - 1] == b'.' || bytes[i - 1] == b':') {
        return None;
    }
    let mut j = i;
    for octet in 0..4 {
        let start = j;
        let mut value: u32 = 0;
        while j < bytes.len() && bytes[j].is_ascii_digit() && j - start < 3 {
            value = value * 10 + u32::from(bytes[j] - b'0');
            j += 1;
        }
        if j == start || value > 255 || (j < bytes.len() && bytes[j].is_ascii_digit()) {
            return None;
        }
        if octet < 3 {
            if bytes.get(j) != Some(&b'.') {
                return None;
            }
            j += 1;
        }
    }
    let mut end = j;
    if bytes.get(end) == Some(&b':') {
        let start = end + 1;
        let mut p = start;
        while p < bytes.len() && bytes[p].is_ascii_digit() && p - start < 5 {
            p += 1;
        }
        if p > start && !(p < bytes.len() && bytes[p].is_ascii_digit()) {
            end = p;
        }
    }
    if end < bytes.len() && (bytes[end] == b'.' || bytes[end].is_ascii_alphanumeric()) {
        return None;
    }
    Some(end)
}

/// A bracketed IPv6 address (`[2001:db8::1]:3074`), at byte `i`.
fn bracketed_ipv6_end(bytes: &[u8], i: usize) -> Option<usize> {
    if bytes.get(i) != Some(&b'[') {
        return None;
    }
    let close = bytes.iter().skip(i + 1).take(64).position(|b| *b == b']')? + i + 1;
    let inner = &bytes[i + 1..close];
    let colons = inner.iter().filter(|b| **b == b':').count();
    let shape = inner.iter().all(|b| b.is_ascii_alphanumeric() || matches!(*b, b':' | b'.' | b'%' | b'-' | b'_'));
    if colons < 2 || !shape {
        return None;
    }
    let mut end = close + 1;
    if bytes.get(end) == Some(&b':') {
        let start = end + 1;
        let mut p = start;
        while p < bytes.len() && bytes[p].is_ascii_digit() && p - start < 5 {
            p += 1;
        }
        if p > start && !(p < bytes.len() && bytes[p].is_ascii_digit()) {
            end = p;
        }
    }
    Some(end)
}

fn fixed_digits(bytes: &[u8], start: usize, count: usize) -> Option<usize> {
    let end = start.checked_add(count)?;
    let digits = bytes.get(start..end)?;
    if digits.iter().all(|b| b.is_ascii_digit()) && !(end < bytes.len() && bytes[end].is_ascii_digit()) {
        Some(end)
    } else {
        None
    }
}

fn fixed_hex(bytes: &[u8], start: usize, count: usize) -> Option<usize> {
    let end = start.checked_add(count)?;
    let digits = bytes.get(start..end)?;
    digits.iter().all(|b| b.is_ascii_hexdigit()).then_some(end)
}

/// A report ID (`20261215-123456-ab12cd`), run ID (`20261215-123456`) or UUID, at byte `i`.
fn id_end(bytes: &[u8], i: usize) -> Option<usize> {
    if !boundary_before(bytes, i) {
        return None;
    }
    let end8 = fixed_digits(bytes, i, 8)?;
    if bytes.get(end8) != Some(&b'-') {
        return None;
    }
    let middle = fixed_digits(bytes, end8 + 1, 6)?;
    if bytes.get(middle) == Some(&b'-') {
        if let Some(end) = fixed_hex(bytes, middle + 1, 6) {
            if boundary_after(bytes, end) {
                return Some(end);
            }
        }
    }
    boundary_after(bytes, middle).then_some(middle)
}

/// A UUID (`xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx`), at byte `i`.
fn uuid_end(bytes: &[u8], i: usize) -> Option<usize> {
    if !boundary_before(bytes, i) {
        return None;
    }
    let mut pos = i;
    for (n, len) in [8usize, 4, 4, 4, 12].into_iter().enumerate() {
        if n > 0 {
            if bytes.get(pos) != Some(&b'-') {
                return None;
            }
            pos += 1;
        }
        let end = pos.checked_add(len)?;
        let part = bytes.get(pos..end)?;
        if !part.iter().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        pos = end;
    }
    boundary_after(bytes, pos).then_some(pos)
}

/// A real calendar date `YYYY-MM-DD`, at byte `i` (the ten bytes are all ASCII).
fn iso_date_at(bytes: &[u8], i: usize) -> bool {
    if !boundary_before(bytes, i) || i + 10 > bytes.len() {
        return false;
    }
    let b = &bytes[i..i + 10];
    let shape =
        b[..4].iter().all(|c| c.is_ascii_digit()) && b[4] == b'-' && b[5..7].iter().all(|c| c.is_ascii_digit()) && b[7] == b'-' && b[8..10].iter().all(|c| c.is_ascii_digit());
    shape && std::str::from_utf8(b).ok().and_then(stats_day_number).is_some()
}

fn digits_value(bytes: &[u8]) -> u32 {
    bytes.iter().fold(0u32, |n, b| n * 10 + u32::from(b - b'0'))
}

/// A clock time `HH:MM:SS` (optionally `.fff`), at byte `i`.
fn clock_end(bytes: &[u8], i: usize) -> Option<usize> {
    if !boundary_before(bytes, i) {
        return None;
    }
    let mut j = i;
    while j < bytes.len() && bytes[j].is_ascii_digit() && j - i < 2 {
        j += 1;
    }
    if j == i {
        return None;
    }
    let hours = digits_value(&bytes[i..j]);
    if bytes.get(j) != Some(&b':') {
        return None;
    }
    let minutes_at = j + 1;
    let minutes_end = fixed_digits(bytes, minutes_at, 2)?;
    let minutes = digits_value(&bytes[minutes_at..minutes_end]);
    if bytes.get(minutes_end) != Some(&b':') {
        return None;
    }
    let seconds_at = minutes_end + 1;
    let seconds_end = fixed_digits(bytes, seconds_at, 2)?;
    let seconds = digits_value(&bytes[seconds_at..seconds_end]);
    if hours > 23 || minutes > 59 || seconds > 60 {
        return None;
    }
    let mut end = seconds_end;
    if bytes.get(end) == Some(&b'.') {
        let mut p = end + 1;
        while p < bytes.len() && bytes[p].is_ascii_digit() {
            p += 1;
        }
        if p > end + 1 {
            end = p;
        }
    }
    if end < bytes.len() && bytes[end].is_ascii_alphanumeric() {
        return None;
    }
    Some(end)
}

/// A Unix timestamp (nine or more digits, optionally with fractional seconds), at byte `i`.
fn epoch_end(bytes: &[u8], i: usize) -> Option<usize> {
    if !boundary_before(bytes, i) {
        return None;
    }
    let mut j = i;
    while j < bytes.len() && bytes[j].is_ascii_digit() {
        j += 1;
    }
    if j - i < 9 {
        return None;
    }
    if bytes.get(j) == Some(&b'.') {
        let mut p = j + 1;
        while p < bytes.len() && bytes[p].is_ascii_digit() {
            p += 1;
        }
        if p > j + 1 {
            j = p;
        }
    }
    if j < bytes.len() && is_word_byte(bytes[j]) {
        return None;
    }
    Some(j)
}

/// An `0x` hex value (an address, register value or protocol ID), at byte `i`.
fn hex_end(bytes: &[u8], i: usize) -> Option<usize> {
    if !boundary_before(bytes, i) || bytes.get(i) != Some(&b'0') {
        return None;
    }
    if !bytes.get(i + 1).is_some_and(|next| *next == b'x' || *next == b'X') {
        return None;
    }
    let mut j = i + 2;
    while j < bytes.len() && bytes[j].is_ascii_hexdigit() {
        j += 1;
    }
    if j == i + 2 || (j < bytes.len() && is_word_byte(bytes[j])) {
        return None;
    }
    Some(j)
}

/// A standalone decimal number (a count, duration, request ID or frame number), at byte `i`.
/// A number touching a letter (`1280x720`, `Dx11`, `F1`) isn't one.
fn decimal_end(bytes: &[u8], i: usize) -> Option<usize> {
    if !boundary_before(bytes, i) {
        return None;
    }
    let mut j = i;
    while j < bytes.len() && bytes[j].is_ascii_digit() {
        j += 1;
    }
    boundary_after(bytes, j).then_some(j)
}

/// One report's log, as a signature sees it.
#[derive(Default)]
struct LogFacts {
    top_frame: Option<String>,
    last_action: Option<String>,
    missing: bool,
}

/// Reads the report's log beside it. A log that isn't there or can't be read leaves its frames
/// and action unknown; the report still counts.
fn read_facts(dir: &Path, report: &Report) -> LogFacts {
    let Some(path) = find(dir, &report.id) else {
        return LogFacts {
            missing: true,
            ..LogFacts::default()
        };
    };
    let Ok(bytes) = fs::read(&path) else {
        return LogFacts {
            missing: true,
            ..LogFacts::default()
        };
    };
    let text = String::from_utf8_lossy(&bytes);
    let mut facts = LogFacts::default();
    for line in text.lines() {
        let message = log_message(line);
        if message.is_empty() {
            continue;
        }
        if message.starts_with("--- Cross-Com launcher log ") || message.starts_with("--- PunkBuster's ") {
            // Appended diagnostics/other logs aren't game lines: everything after them belongs
            // to the appended section, not the run's own last action or stack.
            break;
        }
        if message.starts_with("Stack:") {
            // The last stack logged is the one the run ended on.
            facts.top_frame = first_stack_frame(message);
            continue;
        }
        if message.starts_with("Access violation") {
            // The crash report itself isn't an action; the line before it is the last action.
            continue;
        }
        if message.starts_with("Logs of the run ") || message.starts_with("Logs not sent") {
            // Log-upload bookkeeping, not something the game did.
            continue;
        }
        let action = normalise_action(message, &report.account);
        if !action.is_empty() {
            facts.last_action = Some(action);
        }
    }
    facts
}

/// The five grouping fields of a crash signature.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct Signature {
    exit: Option<i64>,
    exit_reason: Option<String>,
    top_frame: String,
    last_action: String,
    client: String,
    exe: String,
}

impl Signature {
    fn of(report: &Report, facts: &LogFacts) -> Self {
        let field = |value: Option<&str>| value.map(str::trim).filter(|v| !v.is_empty()).unwrap_or("unknown").to_owned();
        let exit_reason = report.exit_reason.as_deref().map(str::trim).filter(|v| !v.is_empty()).map(str::to_owned);
        Self {
            exit: report.exit,
            exit_reason,
            top_frame: facts.top_frame.clone().unwrap_or_else(|| STATS_NONE.to_owned()),
            last_action: facts.last_action.clone().unwrap_or_else(|| STATS_NONE.to_owned()),
            client: field(report.client.as_deref()),
            exe: field(report.exe.as_deref()),
        }
    }

    fn exit_label(&self) -> String {
        match self.exit {
            Some(code) => exit_text(code),
            None => match self.exit_reason.as_deref() {
                Some(why) => format!("unknown ({why})"),
                None => "unknown".to_owned(),
            },
        }
    }
}

#[derive(Default)]
struct AccountStats {
    display: String,
    count: usize,
    days: BTreeMap<String, usize>,
}

#[derive(Default)]
struct Group {
    count: usize,
    accounts: BTreeMap<String, AccountStats>,
    days: BTreeMap<String, usize>,
}

impl Group {
    /// The most frequent account in the signature, by count, then by name if there's a tie.
    fn top_account(&self) -> Option<(&str, &AccountStats)> {
        self.accounts
            .iter()
            .max_by(|(a_name, a), (b_name, b)| a.count.cmp(&b.count).then_with(|| b_name.cmp(a_name)))
            .map(|(_, account)| (account.display.as_str(), account))
    }
}

/// One report inside the window.
struct WindowReport {
    day: String,
    signature: Signature,
    account: String,
}

fn report_count(count: usize) -> String {
    if count == 1 {
        "1 report".to_owned()
    } else {
        format!("{count} reports")
    }
}

/// Writes comma-separated `items` after `label`, wrapping at about 100 columns with `indent`
/// continuing the line.
fn write_items(out: &mut String, label: &str, indent: &str, items: &[String]) {
    let _ = write!(out, "{label}");
    let mut column = label.chars().count();
    for (i, item) in items.iter().enumerate() {
        let extra = item.chars().count() + usize::from(i > 0) * 2;
        if i > 0 && column + extra > 100 {
            let _ = writeln!(out);
            let _ = write!(out, "{indent}");
            column = indent.chars().count();
        } else if i > 0 {
            let _ = write!(out, ", ");
            column += 2;
        }
        let _ = write!(out, "{item}");
        column += item.chars().count();
    }
    let _ = writeln!(out);
}

/// What `logs stats` lists and how many signatures it shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StatsOptions {
    /// Also list clean (`exit: 0`) signatures.
    pub all: bool,
    /// Most signatures to list in each table; 0 means no limit.
    pub top: usize,
}

impl Default for StatsOptions {
    fn default() -> Self {
        Self { all: false, top: STATS_TOP }
    }
}

/// `crosscom-server logs stats [--days N] [--top N] [--all]`: players' logs over the last
/// `days` UTC days up to `now_day` (inclusive), grouped into crash signatures by `(exit,
/// exit reason, top stack frame, last action, client, exe)`. Clean-exit groups are summarized
/// unless `options.all`; unknown exits are labelled with their reason when the report has one.
///
/// A report's day is its ID's UTC date prefix. A signature is NEW when its first report is on
/// the newest day that has reports in the window and no report supplied for it is older (even
/// outside the window); older reports are used only for that check, never counted.
#[must_use]
pub fn stats(reports: &[Report], dir: &Path, days: u32, now_day: &str, options: StatsOptions) -> String {
    let now_day = now_day.trim();
    let Some(anchor) = stats_day_number(now_day) else {
        return format!("logs stats: {now_day:?} isn't a UTC day (YYYY-MM-DD)\n");
    };
    if days == 0 {
        return "logs stats: at least 1 day is needed\n".into();
    }
    let cutoff = anchor - (i64::from(days) - 1);
    let cutoff_text = stats_day_text(cutoff);
    let span = if days == 1 { "1 day".to_owned() } else { format!("{days} days") };
    let mut out = String::new();
    let _ = writeln!(out, "Player logs: crash signatures over the last {span} ({cutoff_text} to {now_day} UTC)");

    let mut window: Vec<WindowReport> = Vec::new();
    let mut missing_logs = 0usize;
    for report in reports {
        let Some(day) = report_day(report) else {
            continue;
        };
        let Some(number) = stats_day_number(&day) else {
            continue;
        };
        if number < cutoff || number > anchor {
            continue;
        }
        let facts = read_facts(dir, report);
        missing_logs += usize::from(facts.missing);
        window.push(WindowReport {
            day,
            signature: Signature::of(report, &facts),
            account: report.account.trim().to_owned(),
        });
    }

    let unknown_exit = window.iter().filter(|entry| entry.signature.exit.is_none()).count();
    let _ = writeln!(out, "Reports considered: {}", window.len());
    let _ = writeln!(out, "Unknown exit (no exit code recorded): {unknown_exit} of {}", report_count(window.len()));
    let _ = writeln!(out, "Logs missing or unreadable: {missing_logs}");
    if window.is_empty() {
        let _ = writeln!(out, "No reports in this window.");
        return out;
    }

    let mut groups: BTreeMap<Signature, Group> = BTreeMap::new();
    let mut by_day: BTreeMap<String, usize> = BTreeMap::new();
    let mut by_version: BTreeMap<String, usize> = BTreeMap::new();
    for entry in &window {
        *by_day.entry(entry.day.clone()).or_default() += 1;
        *by_version.entry(entry.signature.client.clone()).or_default() += 1;
        let group = groups.entry(entry.signature.clone()).or_default();
        group.count += 1;
        *group.days.entry(entry.day.clone()).or_default() += 1;
        let key = entry.account.to_lowercase();
        let account = group.accounts.entry(key).or_insert_with(|| AccountStats {
            display: if entry.account.is_empty() { "(unknown)".to_owned() } else { entry.account.clone() },
            ..AccountStats::default()
        });
        account.count += 1;
        *account.days.entry(entry.day.clone()).or_default() += 1;
    }
    let newest_day = by_day.keys().next_back().cloned().unwrap_or_default();

    // A signature that appeared before the window isn't new, even if it came back on the newest
    // day; only older reports are read for this, and they aren't counted anywhere else.
    let window_signatures: HashSet<Signature> = groups.keys().cloned().collect();
    let mut seen_before: HashSet<Signature> = HashSet::new();
    for report in reports {
        let Some(day) = report_day(report) else {
            continue;
        };
        let Some(number) = stats_day_number(&day) else {
            continue;
        };
        if number >= cutoff {
            continue;
        }
        let facts = read_facts(dir, report);
        let signature = Signature::of(report, &facts);
        if window_signatures.contains(&signature) {
            seen_before.insert(signature);
        }
    }
    let is_new = |signature: &Signature, group: &Group| group.days.keys().next().is_some_and(|first| first == &newest_day) && !seen_before.contains(signature);

    let _ = writeln!(out);
    let _ = writeln!(out, "By day (UTC):");
    for (day, count) in &by_day {
        let _ = writeln!(out, "  {day}  {count:>5}");
    }
    let _ = writeln!(out);
    let _ = writeln!(out, "By client version:");
    let mut versions: Vec<(&String, &usize)> = by_version.iter().collect();
    versions.sort_by(|(a_version, a_count), (b_version, b_count)| b_count.cmp(a_count).then_with(|| a_version.cmp(b_version)));
    for (version, count) in versions {
        let _ = writeln!(out, "  {version:<16} {count:>5}");
    }

    let mut rows: Vec<(&Signature, &Group)> = groups.iter().collect();
    rows.sort_by(|(a_signature, a), (b_signature, b)| b.count.cmp(&a.count).then_with(|| a_signature.cmp(b_signature)));
    let clean_reports: usize = rows.iter().filter(|(signature, _)| signature.exit == Some(0)).map(|(_, group)| group.count).sum();
    let clean_groups = rows.iter().filter(|(signature, _)| signature.exit == Some(0)).count();
    if !options.all {
        rows.retain(|(signature, _)| signature.exit != Some(0));
    }
    let top = if options.top == 0 { rows.len() } else { options.top };
    let _ = writeln!(out);
    if !options.all && clean_groups > 0 {
        let _ = writeln!(
            out,
            "Clean exits (exit 0): {} in {clean_groups} signature(s) not listed (pass --all to show them)",
            report_count(clean_reports)
        );
    }
    if rows.is_empty() {
        let _ = writeln!(out, "No crash or unknown-exit signatures in this window.");
    } else if rows.len() > top {
        let hidden_reports: usize = rows.iter().skip(top).map(|(_, group)| group.count).sum();
        let _ = writeln!(
            out,
            "Signatures (exit, top stack frame, last action, client, exe), largest {top} of {} ({} not shown have {}):",
            rows.len(),
            rows.len() - top,
            report_count(hidden_reports)
        );
    } else {
        let _ = writeln!(out, "Signatures (exit, top stack frame, last action, client, exe), largest first:");
    }
    for (index, (signature, group)) in rows.iter().take(top).enumerate() {
        let marker = if is_new(signature, group) { "NEW  " } else { "" };
        let top = group.top_account();
        let top_name = top.map_or("(unknown)", |(name, _)| name);
        let top_count = top.map_or(0, |(_, account)| account.count);
        let without_top = group.count - top_count;
        let _ = writeln!(
            out,
            "\n  #{}  {marker}{}  (top account {top_name}: {top_count}; without it: {without_top})",
            index + 1,
            report_count(group.count)
        );
        let _ = writeln!(out, "      exit:     {}", signature.exit_label());
        let _ = writeln!(out, "      stack:    {}", signature.top_frame);
        let _ = writeln!(out, "      last:     {}", signature.last_action);
        let _ = writeln!(out, "      client:   {}", signature.client);
        let _ = writeln!(out, "      exe:      {}", signature.exe);
        let day_items: Vec<String> = group
            .days
            .iter()
            .map(|(day, count)| {
                let top_that_day = top.and_then(|(_, account)| account.days.get(day)).copied().unwrap_or(0);
                format!("{day} {count} (without top {})", count - top_that_day)
            })
            .collect();
        write_items(&mut out, "      by day:   ", "                ", &day_items);
        let _ = writeln!(out, "      by version: {} {} (without top {without_top})", signature.client, report_count(group.count));
    }
    if rows.len() > top {
        let hidden_reports: usize = rows.iter().skip(top).map(|(_, group)| group.count).sum();
        let _ = writeln!(out, "\n  ... and {} more signatures ({}) not shown", rows.len() - top, report_count(hidden_reports));
    }

    let new_rows: Vec<(&Signature, &Group)> = rows.iter().filter(|(signature, group)| is_new(signature, group)).copied().collect();
    let _ = writeln!(out);
    if new_rows.is_empty() {
        let _ = writeln!(out, "New signatures: none first appeared on {newest_day} (the newest day with reports)");
    } else {
        let _ = writeln!(
            out,
            "New signatures: {} first appeared on {newest_day}, the newest day with reports (with no earlier reports):",
            new_rows.len()
        );
        for (signature, group) in new_rows.iter().take(top) {
            let _ = writeln!(
                out,
                "  NEW  {}  exit: {} | stack: {} | last: {} | client: {} | exe: {}",
                report_count(group.count),
                signature.exit_label(),
                signature.top_frame,
                signature.last_action,
                signature.client,
                signature.exe
            );
        }
        if new_rows.len() > top {
            let _ = writeln!(out, "  ... and {} more new signatures", new_rows.len() - top);
        }
    }
    out
}

#[cfg(test)]
mod stats_tests {
    use super::*;

    fn id(day: &str, n: u32) -> String {
        format!("{}-120000-{n:06x}", day.replace('-', ""))
    }

    /// Writes a report and its log as `store` does; returns the report as kept.
    #[allow(clippy::too_many_arguments)]
    fn pair(dir: &Path, day: &str, n: u32, account: &str, client: Option<&str>, exe: Option<&str>, exit: Option<i64>, log: &str) -> Report {
        let report = Report {
            id: id(day, n),
            received_utc: format!("{day} 12:00:00 UTC"),
            account: account.to_owned(),
            client: client.map(str::to_owned),
            exe: exe.map(str::to_owned),
            exit,
            ..Report::default()
        };
        write(dir, &report, log.as_bytes()).unwrap();
        report
    }

    /// The output block of the signature whose printed lines contain `needle`.
    fn sig_block<'a>(output: &'a str, needle: &str) -> &'a str {
        output
            .split("\n  #")
            .skip(1)
            .find(|block| block.contains(needle))
            .unwrap_or_else(|| panic!("no signature block with {needle:?}:\n{output}"))
    }

    fn header<'a>(output: &'a str, needle: &str) -> &'a str {
        sig_block(output, needle).lines().next().unwrap_or("")
    }

    fn has_row(output: &str, fields: &[&str]) -> bool {
        output.lines().any(|line| line.split_whitespace().collect::<Vec<_>>().as_slice() == fields)
    }

    const CRASH: i64 = -1_073_741_819;

    #[test]
    fn groups_by_signature_and_normalises_last_actions_and_stack_frames() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        // The same drawing action on two accounts (and different log timestamps) is one
        // signature.
        let drawing = |action: &str, frame: &str| {
            format!(
                "1794746080.500 INFO  orbit {action}\n\
                 1794746096.000 ERROR orbit Access violation reading 0x00000006 at 0x68f285 (a crash unless the game handles it): eax=00000000\n\
                 1794746096.010 ERROR orbit Stack: [esp+0x0] {frame}, [esp+0x4] Other.dll+0x1234\n"
            )
        };
        pair(
            d,
            "2026-12-17",
            1,
            "Kozak",
            Some("0.2.0"),
            Some("DX11"),
            Some(CRASH),
            &drawing("Overlay drawing at 1280x720", "Future Soldier DX11.exe+0x28f285"),
        );
        pair(
            d,
            "2026-12-17",
            2,
            "Pepper",
            Some("0.2.0"),
            Some("DX11"),
            Some(CRASH),
            &drawing("Overlay drawing at 1280x720", "Future Soldier DX11.exe+0x28f285"),
        );
        // Different addresses, times, IDs and account names normalise to one action; the
        // module+offset frame normalises out the absolute address beside it.
        pair(
            d,
            "2026-12-17",
            3,
            "Kozak",
            Some("0.2.0"),
            Some("DX11"),
            Some(CRASH),
            &drawing(
                "Peer 203.0.113.7:3074: signed in as Kozak from 0x7ffd1234 at 2026-12-15 12:34:56 (run 20261215-120000-abcdef)",
                "0x6b2f1234 (Future Soldier DX11.exe+0x28f324)",
            ),
        );
        pair(
            d,
            "2026-12-17",
            4,
            "Pepper",
            Some("0.2.0"),
            Some("DX11"),
            Some(CRASH),
            &drawing(
                "Peer 198.51.100.9:4000: signed in as Pepper from 0x7ffe5678 at 2026-12-16 01:02:03 (run 20261216-010203-123456)",
                "0x6c000000 (Future Soldier DX11.exe+0x28f324)",
            ),
        );
        // No exit code; the last Stack line is used and the crash report lines aren't the last
        // action. The toast's account name is normalised.
        let toast = "1794746080.000 INFO  orbit Overlay toast: Cross-Com: signed in as Kozak\n\
                     1794746090.000 ERROR orbit Stack: [esp+0x0] Old.dll+0x1, [esp+0x4] Other.dll+0x2\n\
                     1794746096.000 ERROR orbit Access violation reading 0x00000006 at 0x68f285 (a crash unless the game handles it): eax=00000000\n\
                     1794746096.010 ERROR orbit Stack: [esp+0x0] 0x0048f285 (Audio.dll+0x99), [esp+0x4] Other.dll+0x1234\n";
        pair(d, "2026-12-17", 5, "Kozak", Some("0.2.0"), Some("DX9"), None, toast);
        // A bare address at the top of the stack moves with ASLR: both runs are one signature.
        pair(
            d,
            "2026-12-17",
            6,
            "Kozak",
            Some("0.1.12"),
            Some("DX11"),
            Some(CRASH),
            &drawing("Overlay drawing at 1280x720", "0x6b2f1234"),
        );
        pair(
            d,
            "2026-12-17",
            7,
            "Kozak",
            Some("0.1.12"),
            Some("DX11"),
            Some(CRASH),
            &drawing("Overlay drawing at 1280x720", "0x6c000001"),
        );

        let reports = list(d);
        assert_eq!(reports.len(), 7);
        let out = stats(&reports, d, 30, "2026-12-17", StatsOptions::default());
        assert!(out.contains("Reports considered: 7"), "{out}");
        assert!(out.contains("Unknown exit (no exit code recorded): 1 of 7 reports"), "{out}");
        assert!(out.contains("Logs missing or unreadable: 0"), "{out}");

        let frame = header(&out, "stack:    Future Soldier DX11.exe+0x28f285");
        assert!(frame.contains("2 reports"), "{frame}");
        let block = sig_block(&out, "stack:    Future Soldier DX11.exe+0x28f285");
        assert!(block.contains("last:     Overlay drawing at 1280x720"), "{block}");
        assert!(block.contains("exit:     0xC0000005 (crash: access violation)"), "{block}");
        assert!(block.contains("top account Kozak: 1; without it: 1"), "{block}");

        let normalised = "last:     Peer <ip>: signed in as <account> from <hex> at <date> <time> (run <id>)";
        let block = sig_block(&out, normalised);
        assert!(block.contains("stack:    Future Soldier DX11.exe+0x28f324"), "{block}");
        assert!(block.contains("2 reports"), "{block}");
        assert!(!out.contains("203.0.113.7"), "address normalised:\n{out}");
        assert!(!out.contains("0x7ffd1234"), "hex normalised:\n{out}");
        assert!(!out.contains("20261215-120000-abcdef"), "id normalised:\n{out}");

        let block = sig_block(&out, "stack:    Audio.dll+0x99");
        assert!(block.contains("last:     Overlay toast: Cross-Com: signed in as <account>"), "{block}");
        assert!(block.contains("exit:     unknown"), "{block}");
        assert!(!block.contains("Old.dll"), "only the last Stack line counts:\n{block}");

        let block = sig_block(&out, "stack:    <address>");
        assert!(block.contains("2 reports"), "{block}");
        assert!(block.contains("client:   0.1.12"), "{block}");
    }

    #[test]
    fn window_unknowns_and_bad_or_missing_files() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        let drawing = "1794746096.000 INFO  orbit Overlay drawing at 1280x720\n";
        pair(d, "2026-12-17", 1, "Kozak", Some("0.2.0"), Some("DX11"), Some(3), drawing);
        pair(d, "2026-12-15", 2, "Kozak", Some("0.2.0"), Some("DX11"), Some(3), drawing);
        pair(
            d,
            "2026-12-14",
            3,
            "Kozak",
            Some("0.2.0"),
            Some("DX11"),
            Some(7),
            "1794745000.000 INFO  orbit Old signature only\n",
        );
        pair(
            d,
            "2026-12-18",
            4,
            "Kozak",
            Some("0.2.0"),
            Some("DX11"),
            Some(7),
            "1794747000.000 INFO  orbit Future signature only\n",
        );
        // A report whose JSON is there but whose log is gone, without exit, client or exe.
        let gone = pair(d, "2026-12-16", 5, "Pepper", None, None, None, "");
        fs::remove_file(d.join("2026-12-16").join(format!("{}.log", stem(&gone)))).unwrap();
        // Bad or orphan files in the day folders: skipped, not a crash.
        let day_dir = d.join("2026-12-17");
        fs::write(day_dir.join("not-a-report.json"), b"{not json").unwrap();
        fs::write(day_dir.join(format!("{}-Kozak.json", id("2026-12-17", 99))), b"{\"id\": \"broken\"}").unwrap();
        fs::write(day_dir.join("orphan.log"), b"no report beside me").unwrap();
        fs::create_dir(d.join("not-a-day")).unwrap();

        let reports = list(d);
        assert_eq!(reports.len(), 5, "{reports:?}");
        let out = stats(&reports, d, 3, "2026-12-17", StatsOptions::default());
        assert!(out.contains("Reports considered: 3"), "{out}");
        assert!(out.contains("Unknown exit (no exit code recorded): 1 of 3 reports"), "{out}");
        assert!(out.contains("Logs missing or unreadable: 1"), "{out}");
        assert!(!out.contains("Old signature only"), "outside the days:\n{out}");
        assert!(!out.contains("Future signature only"), "after now_day:\n{out}");
        let block = sig_block(&out, "last:     -");
        assert!(block.contains("last:     -"), "{block}");
        assert!(block.contains("stack:    -"), "{block}");
        assert!(block.contains("exit:     unknown"), "{block}");
        assert!(block.contains("client:   unknown"), "{block}");
        assert!(block.contains("exe:      unknown"), "{block}");
        assert!(has_row(&out, &["2026-12-15", "1"]), "{out}");
        assert!(has_row(&out, &["2026-12-16", "1"]), "{out}");
        assert!(has_row(&out, &["2026-12-17", "1"]), "{out}");
        assert!(!has_row(&out, &["2026-12-14", "1"]), "{out}");
        assert!(!has_row(&out, &["2026-12-18", "1"]), "{out}");

        let empty = stats(&[], d, 3, "2026-12-17", StatsOptions::default());
        assert!(empty.contains("Reports considered: 0"), "{empty}");
        assert!(empty.contains("No reports in this window."), "{empty}");
        assert!(stats(&reports, d, 0, "2026-12-17", StatsOptions::default()).contains("at least 1 day"));
        assert!(stats(&reports, d, 3, "not-a-day", StatsOptions::default()).contains("isn't a UTC day"));
    }

    #[test]
    fn counts_days_versions_and_without_the_top_account() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        let drawing = "1794746096.000 INFO  orbit Overlay drawing at 1280x720\n";
        let add = |day: &str, n: u32, account: &str, client: &str| {
            // Big has 5 of the 7 reports of the first signature: 3 on the 16th, 2 on the 17th.
            // Small and Other have one each on the 17th. Client 0.1.12 is a separate signature.
            pair(d, day, n, account, Some(client), Some("DX11"), Some(CRASH), drawing)
        };
        for (n, account) in [(1, "Big"), (2, "Big"), (3, "Big")] {
            add("2026-12-16", n, account, "0.2.0");
        }
        for (n, account) in [(4, "Big"), (5, "Big"), (6, "Small"), (7, "Other")] {
            add("2026-12-17", n, account, "0.2.0");
        }
        add("2026-12-16", 8, "Small", "0.1.12");
        add("2026-12-17", 9, "Small", "0.1.12");
        // One day before the two-day window: the same signature, but not counted.
        add("2026-12-15", 10, "Old", "0.2.0");

        let reports = list(d);
        assert_eq!(reports.len(), 10);
        let out = stats(&reports, d, 2, "2026-12-17", StatsOptions::default());
        assert!(out.contains("Reports considered: 9"), "{out}");
        assert!(out.contains("2026-12-16 to 2026-12-17 UTC"), "{out}");
        let block = sig_block(&out, "client:   0.2.0");
        let header = block.lines().next().unwrap();
        assert!(header.contains("7 reports"), "{header}");
        assert!(header.contains("top account Big: 5; without it: 2"), "{header}");
        assert!(!header.contains("NEW"), "{header}");
        assert!(block.contains("2026-12-16 3 (without top 0)"), "{block}");
        assert!(block.contains("2026-12-17 4 (without top 2)"), "{block}");
        assert!(block.contains("by version: 0.2.0 7 reports (without top 2)"), "{block}");
        let other = sig_block(&out, "client:   0.1.12");
        let header = other.lines().next().unwrap();
        assert!(header.contains("2 reports"), "{header}");
        assert!(header.contains("top account Small: 2; without it: 0"), "{header}");
        assert!(has_row(&out, &["0.2.0", "7"]), "{out}");
        assert!(has_row(&out, &["0.1.12", "2"]), "{out}");
        assert!(has_row(&out, &["2026-12-16", "4"]), "{out}");
        assert!(has_row(&out, &["2026-12-17", "5"]), "{out}");
        assert!(!has_row(&out, &["2026-12-15", "1"]), "the day outside the window isn't counted:\n{out}");
        assert!(out.contains("Unknown exit (no exit code recorded): 0 of 9 reports"), "{out}");
    }

    #[test]
    fn flags_only_signatures_first_seen_on_the_newest_day_with_reports() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        let add = |day: &str, n: u32, action: &str| {
            let log = format!("1794746096.000 INFO  orbit {action}\n");
            pair(d, day, n, "Kozak", Some("0.2.0"), Some("DX11"), Some(CRASH), &log)
        };
        add("2026-12-13", 1, "A action");
        add("2026-12-17", 2, "A action");
        add("2026-12-16", 3, "B action");
        add("2026-12-17", 4, "B action");
        add("2026-12-17", 5, "C action");
        add("2026-12-17", 6, "C action");
        add("2026-12-01", 7, "D action");
        add("2026-12-17", 8, "D action");
        add("2026-12-16", 9, "E action");

        let reports = list(d);
        let out = stats(&reports, d, 5, "2026-12-17", StatsOptions::default());
        assert!(out.contains("Reports considered: 8"), "{out}");
        let c = sig_block(&out, "last:     C action");
        assert!(c.lines().next().unwrap().contains("NEW"), "{c}");
        assert!(c.lines().next().unwrap().contains("2 reports"), "{c}");
        for action in ["A action", "B action", "D action", "E action"] {
            let block = sig_block(&out, &format!("last:     {action}"));
            assert!(!block.lines().next().unwrap().contains("NEW"), "{action} isn't new:\n{block}");
        }
        let new_list = out.split("New signatures:").nth(1).expect("a new-signatures list");
        assert!(new_list.contains("1 first appeared on 2026-12-17"), "{new_list}");
        assert!(new_list.contains("NEW  2 reports"), "{new_list}");
        assert!(new_list.contains("last: C action"), "{new_list}");
        for action in ["A action", "B action", "D action", "E action"] {
            assert!(!new_list.contains(action), "{action} isn't in the new list:\n{new_list}");
        }

        // No reports on the reference day: the newest day with reports is still the one whose
        // first-seen signatures are new.
        let stale = stats(&reports, d, 5, "2026-12-20", StatsOptions::default());
        assert!(stale.contains("newest day with reports") && stale.contains("2026-12-17"));
    }

    #[test]
    fn clean_exits_are_summarised_unless_all_and_top_limits_both_lists() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        let add = |day: &str, n: u32, exit: Option<i64>, reason: Option<&str>, log: &str| {
            let report = Report {
                id: id(day, n),
                received_utc: format!("{day} 12:00:00 UTC"),
                account: "Kozak".into(),
                client: Some("0.2.1".into()),
                exe: Some("DX11".into()),
                exit,
                exit_reason: reason.map(str::to_owned),
                ..Report::default()
            };
            write(d, &report, log.as_bytes()).unwrap();
        };
        for n in 1..=5 {
            add("2026-12-17", n, Some(0), None, "1794746096.000 INFO  orbit Out of lobbies and matches\n");
        }
        for n in 6..=8 {
            add("2026-12-17", n, Some(CRASH), None, "1794746096.000 INFO  orbit Overlay drawing at 1280x720\n");
        }
        for n in 9..=10 {
            add("2026-12-17", n, None, Some("no_launcher"), "1794746096.000 INFO  orbit Peer signed in\n");
        }
        add("2026-12-17", 11, None, None, "1794746096.000 INFO  orbit Peer signed in\n");

        let reports = list(d);
        let default = stats(&reports, d, 30, "2026-12-17", StatsOptions::default());
        assert!(
            default.contains("Clean exits (exit 0): 5 reports in 1 signature(s) not listed (pass --all to show them)"),
            "{default}"
        );
        assert!(!default.contains("Out of lobbies and matches"), "clean exit hidden:\n{default}");
        let block = sig_block(&default, "last:     Overlay drawing at 1280x720");
        assert!(block.contains("exit:     0xC0000005 (crash: access violation)"), "{block}");
        assert_eq!(default.matches("\n  #").count(), 3, "crash + two unknown signatures:\n{default}");
        let blocks: Vec<&str> = default.split("\n  #").skip(1).collect();
        assert!(blocks.iter().any(|b| b.contains("exit:     unknown (no_launcher)")), "{default}");
        assert!(blocks.iter().any(|b| b.lines().any(|line| line.trim() == "exit:     unknown")), "{default}");

        let all = stats(&reports, d, 30, "2026-12-17", StatsOptions { all: true, top: 0 });
        assert!(all.contains("Out of lobbies and matches"), "clean exit shown with --all:\n{all}");
        assert!(!all.contains("Clean exits (exit 0)"), "--all lists them instead of summarizing:\n{all}");
        assert_eq!(all.matches("\n  #").count(), 4, "{all}");

        let top = stats(&reports, d, 30, "2026-12-17", StatsOptions { all: false, top: 1 });
        assert!(top.contains("largest 1 of 3 (2 not shown have 3 reports)"), "{top}");
        assert_eq!(top.matches("\n  #").count(), 1, "only one signature block is listed:\n{top}");
        assert!(!top.contains("\n  #2  "), "{top}");
    }

    #[test]
    fn log_upload_bookkeeping_is_not_the_last_action() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        let log = "1794746096.000 INFO  orbit Overlay drawing at 1280x720\n\
                   1794746097.000 INFO  orbit Logs of the run of 2026-12-17 23:51:59 UTC sent: report 20261217-235159-abcdef\n\
                   1794746098.000 INFO  orbit Logs not sent: the server takes them once this game has signed in; they'll go next time\n";
        pair(d, "2026-12-17", 1, "Kozak", Some("0.2.1"), Some("DX11"), Some(CRASH), log);
        let out = stats(&list(d), d, 30, "2026-12-17", StatsOptions::default());
        let block = sig_block(&out, "stack:    -");
        assert!(block.contains("last:     Overlay drawing at 1280x720"), "{block}");
        assert!(!out.contains("Logs of the run"), "{out}");
    }

    #[test]
    fn appended_sections_are_not_game_actions() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        let log = "1794746096.000 INFO  orbit Overlay drawing at 1280x720\n\
                   1794746097.000 INFO  orbit Cross-Com loaded\n\
                   --- Cross-Com launcher log (launcher.log; attached when sent; redacted) ---\n\
                   2026-12-21 00:00:00 UTC  Play: the game ended (exit code -1)\n\
                   2026-12-21 00:00:10 UTC  Import: C:\\Users\\<user>\\notes\n\
                   --- PunkBuster's client log ---\n\
                   Some PunkBuster line\n";
        pair(d, "2026-12-17", 1, "Kozak", Some("0.2.2"), Some("DX11"), Some(-1_073_741_819), log);
        let out = stats(&list(d), d, 30, "2026-12-17", StatsOptions::default());
        let block = sig_block(&out, "exit:     0xC0000005");
        assert!(block.contains("last:     Cross-Com loaded"), "{block}");
        assert!(!out.contains("Play: the game ended") && !out.contains("PunkBuster line"), "{out}");
    }

    #[test]
    fn a_clean_only_window_has_no_crash_signatures_unless_all() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        pair(
            d,
            "2026-12-17",
            1,
            "Kozak",
            Some("0.2.1"),
            Some("DX11"),
            Some(0),
            "1794746096.000 INFO  orbit Out of lobbies and matches\n",
        );
        let reports = list(d);
        let out = stats(&reports, d, 30, "2026-12-17", StatsOptions::default());
        assert!(out.contains("No crash or unknown-exit signatures in this window."), "{out}");
        assert!(!out.contains("\n  #"), "{out}");
        let all = stats(&reports, d, 30, "2026-12-17", StatsOptions { all: true, top: 0 });
        assert!(all.contains("last:     Out of lobbies and matches"), "{all}");
    }

    #[test]
    fn normalisation_and_log_line_parsing() {
        assert_eq!(normalise_action("Overlay drawing at 1280x720", "Kozak"), "Overlay drawing at 1280x720");
        assert_eq!(
            normalise_action("Messages the game sent to its peers, after 120 s: 97 in all, 7301 B: 0x22: 53 / 5743 B", "Kozak"),
            "Messages the game sent to its peers, after <num> s: <num> in all, <num> B: <hex>: <num> / <num> B"
        );
        assert_eq!(normalise_action("Overlay ready (Dx11); F1 opens it", "Kozak"), "Overlay ready (Dx11); F1 opens it");
        assert_eq!(
            normalise_action(
                "Peer 203.0.113.7:3074: signed in as Kozak from 0x7ffd1234 at 2026-12-15 12:34:56 (run 20261215-120000-abcdef)",
                "Kozak"
            ),
            "Peer <ip>: signed in as <account> from <hex> at <date> <time> (run <id>)"
        );
        assert_eq!(
            normalise_action("Peer 203.0.113.7:3074: signed in as Kozak", "Pepper"),
            "Peer <ip>: signed in as Kozak",
            "only the report's own account is replaced"
        );
        assert_eq!(normalise_action("IPv6 [2001:db8::1]:3074 and [fe80::1%eth0]", "Kozak"), "IPv6 <ip> and <ip>");
        assert_eq!(
            normalise_action("Took 1794746096.123 s; id 2f8a1c9e-3b4d-4e5f-8a6b-7c8d9e0f1a2b; frame 12345", "Kozak"),
            "Took <time> s; id <id>; frame <num>"
        );
        assert_eq!(normalise_action("Three  numbers\tand\nlines", "Kozak"), "Three numbers and lines");
        assert_eq!(replace_account("Kozak2 and Kozak", "Kozak"), "Kozak2 and <account>");
        assert_eq!(replace_account("Koz", "Kozak"), "Koz");

        assert_eq!(log_message("1794746096.000 INFO  orbit Overlay drawing at 1280x720\r"), "Overlay drawing at 1280x720");
        assert_eq!(log_message("1794746096.000 ERROR orbit Stack: [esp+0x0] Foo.dll+0x1"), "Stack: [esp+0x0] Foo.dll+0x1");
        assert_eq!(log_message("not a timestamped line\n"), "not a timestamped line");
        assert_eq!(log_message(""), "");

        assert_eq!(
            first_stack_frame("Stack: [esp+0x0] Future Soldier DX11.exe+0x28f285, [esp+0x4] Other.dll+0x1"),
            Some("Future Soldier DX11.exe+0x28f285".into())
        );
        assert_eq!(
            first_stack_frame("Stack: [esp+0x0] 0x0048f285 (Future Soldier DX11.exe+0x28f285)"),
            Some("Future Soldier DX11.exe+0x28f285".into())
        );
        assert_eq!(first_stack_frame("Stack: [esp+0x0] 0x0048f285"), Some("<address>".into()));
        assert_eq!(first_stack_frame("Stack: "), None);
        assert_eq!(first_stack_frame("not a stack"), None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KOZAK: &str = "198.51.100.7";

    fn logs(dir: &Path, accept: bool) -> (Logs, Arc<Online>) {
        let accounts = Arc::new(Accounts::open(Path::new(":memory:")).unwrap());
        let pid = accounts.add("Kozak", "hunter2").unwrap();
        accounts.add("Pepper", "salt").unwrap();
        let online = Arc::new(Online::default());
        online.signed_in(pid, KOZAK.parse().unwrap());
        let settings = Settings {
            accept,
            dir: dir.to_owned(),
            max_bytes: 2048 * 1024 * 1024,
            keep_days: 30,
        };
        (Logs::new(settings, accounts, Arc::clone(&online)), online)
    }

    fn head(account: &str, len: usize) -> String {
        format!("POST /api/logs HTTP/1.1\r\nX-Crosscom-Account: {account}\r\nX-Crosscom-Run: crosscom-20261115-120000.log\r\nContent-Length: {len}")
    }

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn strangers_arent_counted_and_an_account_has_a_daily_share() {
        let dir = tempfile::tempdir().unwrap();
        let (logs, _) = logs(dir.path(), true);
        let now = Instant::now();
        for i in 0..100u32 {
            let stranger = IpAddr::from([203, 0, 113, (i % 250) as u8]);
            assert!(logs.check_at(stranger, &head("Kozak", 10), now).is_err());
        }
        assert!(logs.uploads.lock().unwrap().is_empty(), "refused addresses aren't counted");
        let pid = logs.accounts.pid("Kozak").unwrap().unwrap();
        for _ in 0..MAX_PER_ACCOUNT {
            assert!(logs.allow_account(pid, 10, now));
        }
        assert!(!logs.allow_account(pid, 10, now), "the count");
        assert!(logs.allow_account(pid, 10, now + ACCOUNT_WINDOW), "a new day");
        assert!(!logs.allow_account(pid, MAX_BYTES_PER_ACCOUNT, now + ACCOUNT_WINDOW), "the bytes");
    }

    #[test]
    fn only_from_where_the_account_played() {
        let dir = tempfile::tempdir().unwrap();
        let (logs, online) = logs(dir.path(), true);
        assert!(logs.check(ip(KOZAK), &head("Kozak", 10)).is_ok());
        assert!(logs.check(ip(KOZAK), &head("kozak", 10)).is_ok(), "names in any case");
        let refused = |client: &str, account: &str| logs.check(ip(client), &head(account, 10)).err().map(|(status, json)| (status, json.contains("sign in")));
        assert_eq!(refused("198.51.100.8", "Kozak"), Some(("403 Forbidden", true)), "another address");
        assert_eq!(refused(KOZAK, "Pepper"), Some(("403 Forbidden", true)), "an account that didn't play from there");
        assert_eq!(refused(KOZAK, "Nobody"), Some(("403 Forbidden", true)), "no such account");
        assert_eq!(refused(KOZAK, ""), Some(("403 Forbidden", true)), "no account");

        let accounts = Arc::new(Accounts::open(Path::new(":memory:")).unwrap());
        let old = accounts.add("Old", "x").unwrap();
        online.signed_in_ago(old, ip("198.51.100.9"), crate::online::RECENT + Duration::from_secs(1));
        let logs = Logs::new(logs.settings.clone(), accounts, Arc::clone(&online));
        assert_eq!(logs.check(ip("198.51.100.9"), &head("Old", 10)).err().map(|a| a.0), Some("403 Forbidden"), "over a day ago");

        // The telemetry account, signing in from the same address, counts for nothing.
        let accounts = Arc::new(Accounts::open(Path::new(":memory:")).unwrap());
        let online = Arc::new(Online::default());
        online.signed_in(crate::ticket::TRACKING_PID, ip(KOZAK));
        let logs = Logs::new(logs.settings.clone(), accounts, online);
        assert_eq!(logs.check(ip(KOZAK), &head("Tracking", 10)).err().map(|a| a.0), Some("403 Forbidden"));
    }

    #[test]
    fn ipv6_by_the_64() {
        let dir = tempfile::tempdir().unwrap();
        let (logs, online) = logs(dir.path(), true);
        online.signed_in(logs.accounts.pid("Pepper").unwrap().unwrap(), ip("2001:db8:1:2::5"));
        assert!(logs.check(ip("2001:db8:1:2:aaaa::1"), &head("Pepper", 1)).is_ok());
        assert!(logs.check(ip("2001:db8:1:3::5"), &head("Pepper", 1)).is_err());
    }

    #[test]
    fn limits_size_rate_and_uploads_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let (logs, _) = logs(dir.path(), true);
        let status = |r: Result<Slot, Answer>| r.err().map(|a| a.0);
        assert_eq!(status(logs.check(ip(KOZAK), &head("Kozak", MAX_BODY + 1))), Some("413 Content Too Large"));
        assert_eq!(
            status(logs.check(ip(KOZAK), "POST /api/logs HTTP/1.1\r\nX-Crosscom-Account: Kozak")),
            Some("411 Length Required")
        );
        // One account's uploads at once, then everyone's.
        let held: Vec<Slot> = (0..AT_ONCE_PER_ACCOUNT).map(|_| logs.check(ip(KOZAK), &head("Kozak", 1)).ok().unwrap()).collect();
        assert_eq!(status(logs.check(ip(KOZAK), &head("Kozak", 1))), Some("429 Too Many Requests"));
        let others: Vec<Slot> = (0..MAX_AT_ONCE - AT_ONCE_PER_ACCOUNT)
            .map(|i| {
                let name = format!("Housemate{i}");
                let pid = logs.accounts.add(&name, "x").unwrap();
                logs.online.signed_in(pid, ip(KOZAK));
                logs.check(ip(KOZAK), &head(&name, 1)).ok().unwrap()
            })
            .collect();
        logs.online.signed_in(logs.accounts.pid("Pepper").unwrap().unwrap(), ip(KOZAK));
        assert_eq!(status(logs.check(ip(KOZAK), &head("Pepper", 1))), Some("503 Service Unavailable"));
        drop(held);
        drop(others);
        assert!(logs.account_at_once.lock().unwrap().is_empty(), "given back");
        let now = Instant::now();
        for _ in 0..MAX_PER_ADDRESS - MAX_AT_ONCE as u32 - 2 {
            assert!(logs.check_at(ip(KOZAK), &head("Kozak", 1), now).is_ok());
        }
        assert_eq!(status(logs.check_at(ip(KOZAK), &head("Kozak", 1), now)), Some("429 Too Many Requests"));
        assert!(logs.check_at(ip(KOZAK), &head("Kozak", 1), now + WINDOW).is_ok(), "an hour later");

        let (off, _) = self::logs(dir.path(), false);
        let (status, json) = off.check(ip(KOZAK), &head("Kozak", 1)).err().unwrap();
        assert_eq!(status, "403 Forbidden");
        assert!(json.contains("doesn't take logs"));
    }

    #[test]
    fn keeps_each_log_with_what_it_said() {
        let dir = tempfile::tempdir().unwrap();
        let (logs, _) = logs(dir.path(), true);
        let head = "POST /api/logs HTTP/1.1\r\nX-Crosscom-Account: ../../etc/Kozak\r\nX-Crosscom-Exe: DX11\r\nX-Crosscom-Os: Windows 11 Pro\u{1b}[31m\r\n\
                    X-Crosscom-Run: crosscom-20261115-120000.log\r\nX-Crosscom-Exit: -1073741819\r\nContent-Length: 8";
        let now = 1_794_746_096;
        let ((status, json), report) = logs.store_at(ip(KOZAK), head, b"the log\n", now);
        assert_eq!(status, "201 Created");
        let id = serde_json::from_str::<serde_json::Value>(&json).unwrap()["id"].as_str().unwrap().to_owned();
        assert!(valid_id(&id) && id.starts_with("20261115-123456-"), "{id}");
        let report = report.unwrap();
        assert_eq!(report.os.as_deref(), Some("Windows 11 Pro[31m"), "no control characters");
        assert_eq!(report.exit, Some(-1_073_741_819));
        assert_eq!(exit_text(-1_073_741_819), "0xC0000005 (crash: access violation)");
        assert_eq!(exit_text(0xC000_0409), "0xC0000409 (crash: stack buffer overrun)");
        assert_eq!(exit_text(0), "0");
        assert_eq!(exit_text(1), "1");
        let log = dir.path().join("2026-11-15").join(format!("{id}-etcKozak.log"));
        assert_eq!(fs::read(&log).unwrap(), b"the log\n", "no way out of its folder");
        assert!(log.with_extension("json").is_file());
        assert_eq!(find(dir.path(), &id), Some(log));
        assert_eq!(list(dir.path())[0].address, KOZAK);
        let kept = super::report(dir.path(), &id).unwrap();
        assert_eq!(kept, report);
        let shown = detail(&kept);
        assert!(
            shown.contains(&format!("Report: {id}"))
                && shown.contains(&format!("Account: {}", report.account))
                && shown.contains("Exe: DX11")
                && shown.contains("Exit: 0xC0000005 (crash: access violation)"),
            "{shown}"
        );
        assert_eq!(super::report(dir.path(), "../../etc/passwd"), None);

        // The same run again (the launcher and the DLL at once): the same report.
        let ((_, again), report) = logs.store_at(ip(KOZAK), head, b"the log\n", now + 5);
        assert_eq!(again, json);
        assert!(report.is_none());
        assert_eq!(list(dir.path()).len(), 1);

        assert_eq!(find(dir.path(), "../../etc/passwd"), None);
        assert_eq!(find(dir.path(), "20261115-123456-zzzzzz"), None);
    }

    #[test]
    fn an_unknown_exit_shows_why_and_old_reports_still_read() {
        let dir = tempfile::tempdir().unwrap();
        let (logs, _) = logs(dir.path(), true);
        let head = "POST /api/logs HTTP/1.1\r\nX-Crosscom-Account: Kozak\r\nX-Crosscom-Run: crosscom-20261115-120000.log\r\n\
                    X-Crosscom-Exit-Reason:  still_open\u{1b}[31m  \r\nContent-Length: 8";
        let (_, report) = logs.store_at(ip(KOZAK), head, b"the log\n", 1_794_746_096);
        let report = report.unwrap();
        assert_eq!(report.exit, None);
        assert_eq!(report.exit_reason.as_deref(), Some("still_open[31m"), "no control characters");
        let shown = listing(std::slice::from_ref(&report));
        assert!(shown.contains("- (still_open[31m)"), "{shown}");
        let shown = detail(&report);
        assert!(shown.contains("Exit: -") && shown.contains("Exit reason: still_open[31m"), "{shown}");
        // Bounded, and no reason means the old "-".
        assert_eq!(reason(&"a".repeat(200)).as_deref().map(str::len), Some(MAX_REASON));
        assert_eq!(exit_column(None, None), "-");
        assert_eq!(exit_column(Some(0), None), "0");
        assert_eq!(exit_column(None, Some("relaunch_timeout")), "- (relaunch_timeout)");
        // Reports written before `exit_reason` existed read with none.
        let old: Report = serde_json::from_str(r#"{"id":"20261115-123456-ab12cd","account":"Kozak","exit":null}"#).unwrap();
        assert_eq!(old.exit, None);
        assert_eq!(old.exit_reason, None);
        assert!(old.gpu.is_none() && old.mods.is_none() && old.wer.is_none());
    }

    #[test]
    fn a_duplicate_upload_fills_missing_exit_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let (logs, _) = logs(dir.path(), true);
        let now = 1_794_746_096;
        let base = "POST /api/logs HTTP/1.1\r\nX-Crosscom-Account: Kozak\r\nX-Crosscom-Run: crosscom-20261115-120001.log\r\nContent-Length: 10";
        let ((_, first), report) = logs.store_at(ip(KOZAK), base, b"first log\n", now);
        let id = serde_json::from_str::<serde_json::Value>(&first).unwrap()["id"].as_str().unwrap().to_owned();
        let report = report.unwrap();
        assert!(report.exit.is_none());
        // The launcher's later upload knows the exit code and launcher version.
        let later = "POST /api/logs HTTP/1.1\r\nX-Crosscom-Account: Kozak\r\nX-Crosscom-Run: crosscom-20261115-120001.log\r\n\
             X-Crosscom-Launcher: 0.2.2\r\nX-Crosscom-Exit: -1073741819\r\n\
             X-Crosscom-Gpu: NVIDIA GeForce RTX 3080 (driver 31.0.15.3623)\r\n\
             X-Crosscom-Mods: GRFS_PvpBots.asi, dxgi.dll\r\n\
             X-Crosscom-Wer: APPCRASH Future Soldier DX11.exe 1.0.0.0; exception c0000005 at 0x28f285\r\nContent-Length: 9";
        let ((_, again), report) = logs.store_at(ip(KOZAK), later, b"second\nlog", now + 5);
        assert_eq!(again, first);
        assert!(report.is_none());
        let kept = super::report(dir.path(), &id).unwrap();
        assert_eq!(kept.exit, Some(-1_073_741_819));
        assert_eq!(kept.launcher.as_deref(), Some("0.2.2"));
        assert_eq!(kept.gpu.as_deref(), Some("NVIDIA GeForce RTX 3080 (driver 31.0.15.3623)"));
        assert_eq!(kept.mods.as_deref(), Some("GRFS_PvpBots.asi, dxgi.dll"));
        assert_eq!(kept.wer.as_deref(), Some("APPCRASH Future Soldier DX11.exe 1.0.0.0; exception c0000005 at 0x28f285"));
        let log = find(dir.path(), &id).unwrap();
        assert_eq!(fs::read(&log).unwrap(), b"first log\n", "the first body stays");
        assert_eq!(list(dir.path()).len(), 1);
        // A later upload never replaces an exit code that's already known.
        let zero = later.replace("-1073741819", "0");
        logs.store_at(ip(KOZAK), &zero, b"third log\n", now + 9);
        assert_eq!(super::report(dir.path(), &id).unwrap().exit, Some(-1_073_741_819));
        // An upload that only explains the unknown exit fills exit_reason.
        let base2 = base.replace("120001", "120002");
        let ((_, second), _) = logs.store_at(ip(KOZAK), &base2, b"second run\n", now + 10);
        let id2 = serde_json::from_str::<serde_json::Value>(&second).unwrap()["id"].as_str().unwrap().to_owned();
        let reason_only = "POST /api/logs HTTP/1.1\r\nX-Crosscom-Account: Kozak\r\nX-Crosscom-Run: crosscom-20261115-120002.log\r\n\
                           X-Crosscom-Exit-Reason: no_launcher\r\nContent-Length: 9";
        logs.store_at(ip(KOZAK), reason_only, b"duplicate", now + 15);
        let kept = super::report(dir.path(), &id2).unwrap();
        assert_eq!(kept.exit, None);
        assert_eq!(kept.exit_reason.as_deref(), Some("no_launcher"));
    }

    #[test]
    fn diagnostic_metadata_is_cleaned_and_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let (logs, _) = logs(dir.path(), true);
        let long = "x".repeat(700);
        let head = format!(
            "POST /api/logs HTTP/1.1\r\nX-Crosscom-Account: Kozak\r\nX-Crosscom-Run: crosscom-20261115-120003.log\r\n\
             X-Crosscom-Gpu: NVIDIA RTX 3080\u{1b}[31m\r\nX-Crosscom-Mods:  GRFS_PvpBots.asi, {long}\u{1b}[0m \r\n\
             X-Crosscom-Wer: APPCRASH Future Soldier DX11.exe\r\nContent-Length: 1"
        );
        let (_, report) = logs.store_at(ip(KOZAK), &head, b"x", 1_794_746_096);
        let report = report.unwrap();
        assert_eq!(report.gpu.as_deref(), Some("NVIDIA RTX 3080[31m"));
        let mods = report.mods.as_deref().unwrap();
        assert_eq!(mods.chars().count(), MAX_LONG_VALUE);
        assert!(mods.starts_with("GRFS_PvpBots.asi, "), "{mods}");
        assert_eq!(report.wer.as_deref(), Some("APPCRASH Future Soldier DX11.exe"));
        let shown = detail(&report);
        assert!(
            shown.contains("GPU: NVIDIA RTX 3080[31m") && shown.contains("Mods: GRFS_PvpBots.asi, ") && shown.contains("WER: APPCRASH Future Soldier DX11.exe"),
            "{shown}"
        );
    }

    #[test]
    fn file_names_are_safe() {
        assert_eq!(file_part("Kozak", 32), "Kozak");
        assert_eq!(file_part("..", 32), "unknown");
        assert_eq!(file_part("../..\\x/y", 32), "xy");
        assert_eq!(file_part("", 32), "unknown");
        assert_eq!(file_part(&"a".repeat(100), 32).len(), 32);
        assert_eq!(file_part("Zoë Q", 32), "ZoQ");
        assert!(valid_id("20261115-123456-ab12cd"));
        assert!(!valid_id("20261115-123456-AB12CD"));
        assert!(!valid_id("2026111/-123456-ab12cd"));
        assert_eq!(new_id(1_794_746_096).len(), 22);
        assert!(valid_id(&new_id(0)));
    }

    #[test]
    fn prunes_old_days_then_the_oldest_past_the_cap() {
        let dir = tempfile::tempdir().unwrap();
        let day_secs = 86_400;
        let now = 1_794_746_096;
        let report = |at: u64, n: u8| Report {
            id: format!("{}-{n:06x}", &new_id(at)[..15]),
            account: "Kozak".into(),
            ..Report::default()
        };
        write(dir.path(), &report(now - 40 * day_secs, 1), &[b'x'; 100]).unwrap();
        for n in 0..5 {
            write(dir.path(), &report(now - day_secs, n), &[b'x'; 100]).unwrap();
        }
        write(dir.path(), &report(now, 9), &[b'x'; 100]).unwrap();
        fs::create_dir(dir.path().join("not-a-day")).unwrap();
        prune(dir.path(), 30, 10_000, now);
        assert_eq!(list(dir.path()).len(), 6, "the day 40 days ago went");
        assert!(dir.path().join("not-a-day").is_dir(), "only day folders are touched");
        // Each report is 100 bytes and its JSON; a cap that holds about three.
        let json = fs::metadata(dir.path().join(day(now)).join(format!("{}.json", stem(&report(now, 9))))).unwrap().len();
        prune(dir.path(), 30, 3 * (100 + json), now);
        let left: Vec<String> = list(dir.path()).into_iter().map(|r| r.id).collect();
        assert_eq!(left.len(), 3, "{left:?}");
        assert!(left[0].ends_with("09"), "the newest stays");
    }

    /// One account filling the space pushes out its own logs, not other players' older ones.
    #[test]
    fn past_the_cap_the_biggest_accounts_logs_go_first() {
        let dir = tempfile::tempdir().unwrap();
        let now = 1_794_746_096;
        let report = |at: u64, n: u8, account: &str| Report {
            id: format!("{}-{n:06x}", &new_id(at)[..15]),
            account: account.into(),
            ..Report::default()
        };
        // Pepper's, two days old; then a flood of Kozak's.
        write(dir.path(), &report(now - 2 * 86_400, 1, "Pepper"), &[b'x'; 100]).unwrap();
        for n in 0..20 {
            write(dir.path(), &report(now, 0x10 + n, "Kozak"), &[b'x'; 100]).unwrap();
        }
        let json = fs::metadata(dir.path().join(day(now)).join(format!("{}.json", stem(&report(now, 0x10, "Kozak")))))
            .unwrap()
            .len();
        prune(dir.path(), 30, 5 * (100 + json + 2), now);
        let left = list(dir.path());
        assert!(left.iter().any(|r| r.account == "Pepper"), "the other player's log stays");
        let kozak: Vec<&Report> = left.iter().filter(|r| r.account == "Kozak").collect();
        assert!((3..=4).contains(&kozak.len()), "{}", kozak.len());
        assert!(kozak[0].id.ends_with("000023"), "Kozak's newest stay: {}", kozak[0].id);
        // Every file of a report goes with it.
        let files = files(&dir.path().join(day(now)));
        assert_eq!(files.len(), 2 * kozak.len());
    }

    #[test]
    fn a_slow_upload_holds_its_slot_only_so_long() {
        assert_eq!(deadline(0), GRACE);
        assert_eq!(deadline(320 * 1024), GRACE + Duration::from_secs(10));
        assert_eq!(deadline(MAX_BODY), DEADLINE);
        assert!(IDLE <= GRACE);
    }
}
