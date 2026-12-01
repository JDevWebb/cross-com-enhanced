//! The launcher's own log, `launcher.log` in its folder (next to `launcher.toml`): what it does
//! that can go wrong out of sight (a progress import's steps, a game started), and any panic, so
//! a launcher that stops leaves a line saying where. The game's logs are the client's own.
//!
//! One file, kept under [`MAX_SIZE`]: past it, it's moved to `launcher.old.log` (replacing the
//! one there) and a new one is begun. Nothing in it is sent anywhere; it's for the player to
//! look at, or to send when asked. No passwords or tokens go in it.

use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::OnceLock;

/// The log's name, in the launcher's folder.
pub const FILE: &str = "launcher.log";
/// The one before it.
const OLD_FILE: &str = "launcher.old.log";
/// How big the log gets before it's begun again.
const MAX_SIZE: u64 = 512 * 1024;

static PATH: OnceLock<PathBuf> = OnceLock::new();
/// Writes one line at a time (lines from several threads don't interleave).
static WRITING: Mutex<()> = Mutex::new(());

/// Begins the log in `dir` (the launcher's folder), and has panics written to it as well as
/// to the console. Once, as the launcher starts.
pub fn start(dir: &Path) {
    let _ = std::fs::create_dir_all(dir);
    let path = dir.join(FILE);
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > MAX_SIZE) {
        let _ = std::fs::rename(&path, dir.join(OLD_FILE));
    }
    if PATH.set(path).is_err() {
        return;
    }
    let before = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current();
        note(&format!("PANIC in thread {}: {info}", thread.name().unwrap_or("unnamed")));
        before(info);
    }));
    note(&format!(
        "Cross-Com launcher {} started ({} {})",
        env!("CROSSCOM_RELEASE"),
        std::env::consts::OS,
        std::env::consts::ARCH
    ));
}

/// Writes `line` to the log, with the time (UTC, to the second). Never fails: a log that can't
/// be written is skipped.
pub fn note(line: &str) {
    let Some(path) = PATH.get() else { return };
    let _one = WRITING.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let at = crate::ui::when(secs);
    let seconds = secs % 60;
    // `when` gives minutes: the seconds go before " UTC".
    let at = at.strip_suffix(" UTC").map_or_else(|| at.clone(), |t| format!("{t}:{seconds:02} UTC"));
    if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(file, "{at}  {}", line.replace('\n', " / "));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_go_into_the_file_with_the_time() {
        let dir = std::env::temp_dir().join(format!("crosscom-journal-test-{}", std::process::id()));
        start(&dir);
        note("a line\nover two");
        let text = std::fs::read_to_string(dir.join(FILE)).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(text.contains("Cross-Com launcher"), "{text}");
        let last = text.lines().last().unwrap();
        assert!(last.ends_with("a line / over two"), "{last}");
        assert!(last.contains(" UTC  "), "{last}");
    }
}
