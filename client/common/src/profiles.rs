//! The game's own profiles, which hold its options, key bindings and campaign saves.
//!
//! The game keeps them under the player's Documents folder (wherever Windows has moved it, such
//! as OneDrive): `Documents\Ubisoft\Tom Clancy's Ghost Recon Future Soldier\profiles\`. It names
//! each profile's folder after the account it signs in with, and the first time it finds no
//! profile there it asks for a name ("Enter Name"). A profile is a folder per profile ID (a
//! number) holding `profile.dat`, the profile's name (at byte 4, up to 12 characters as the game
//! takes them, and a flag at byte 68), with its settings (`Settings.ini`, `controls.ini`,
//! `data0` to `data2`) and campaign saves (`SavedGame`) beside it, which the game makes itself.
//!
//! So that the game never asks, the client gives a new account a profile before the game looks
//! ([`ensure`]): a copy of the profile last played on this PC, given the account's name (the
//! player's options and campaign come along, from Ubisoft's own days too), or a new one named
//! after the account. The launcher shows them, backs them up and puts them back.

use std::fs;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::time::SystemTime;

/// Under the Documents folder.
pub const DIR: &str = r"Ubisoft\Tom Clancy's Ghost Recon Future Soldier\profiles";
/// [`DIR`]'s folders, one by one (for a Documents folder in a Wine prefix, seen from Linux).
pub const DIR_PARTS: [&str; 3] = ["Ubisoft", "Tom Clancy's Ghost Recon Future Soldier", "profiles"];
/// The longest name the game takes for a profile.
pub const MAX_NAME: usize = 12;
/// The file that makes a folder a profile.
pub const PROFILE_FILE: &str = "profile.dat";
/// `profile.dat`'s size, its name's place and its flag's.
const SIZE: usize = 69;
const NAME_AT: usize = 4;
const NAME_SPACE: usize = 64;
const FLAG_AT: usize = 68;

/// The game's profiles folder for this Windows user, or `None` off Windows (or without a
/// Documents folder).
#[must_use]
pub fn root() -> Option<PathBuf> {
    documents().map(|d| under(&d))
}

/// The profiles folder in the Documents folder `documents`.
#[must_use]
pub fn under(documents: &Path) -> PathBuf {
    DIR_PARTS.iter().fold(documents.to_owned(), |p, part| p.join(part))
}

#[cfg(windows)]
fn documents() -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;

    use windows_sys::Win32::UI::Shell::SHGetFolderPathW;
    /// `CSIDL_PERSONAL`: the Documents folder, as the game asks for it.
    const CSIDL_PERSONAL: i32 = 5;
    let mut buf = [0u16; 260];
    // SAFETY: a buffer of MAX_PATH wide characters, as the call takes.
    let result = unsafe { SHGetFolderPathW(std::ptr::null_mut(), CSIDL_PERSONAL, std::ptr::null_mut(), 0, buf.as_mut_ptr()) };
    if result != 0 {
        return None;
    }
    let len = buf.iter().position(|c| *c == 0).unwrap_or(buf.len());
    Some(PathBuf::from(std::ffi::OsString::from_wide(&buf[..len])))
}

#[cfg(not(windows))]
fn documents() -> Option<PathBuf> {
    None
}

/// A profile `profile.dat` names `name` (cut to [`MAX_NAME`] characters).
#[must_use]
pub fn profile_dat(name: &str) -> Vec<u8> {
    let mut data = vec![0u8; SIZE];
    let name: Vec<u8> = name.bytes().filter(|b| b.is_ascii_graphic() || *b == b' ').take(MAX_NAME).collect();
    data[NAME_AT..NAME_AT + name.len()].copy_from_slice(&name);
    data[FLAG_AT] = 1;
    data
}

/// The name in a `profile.dat`, if it reads as one.
#[must_use]
pub fn name_in(data: &[u8]) -> Option<String> {
    let field = data.get(NAME_AT..NAME_AT + NAME_SPACE)?;
    let end = field.iter().position(|b| *b == 0).unwrap_or(field.len());
    let name = std::str::from_utf8(&field[..end]).ok()?.trim();
    (!name.is_empty()).then(|| name.to_owned())
}

/// A folder name the game would make for `account` (its name as it is), unless it can't be one.
fn folder_for(account: &str) -> Option<&str> {
    let ok =
        !account.is_empty() && account != "." && account != ".." && !account.chars().any(|c| matches!(c, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|') || c.is_control());
    ok.then_some(account)
}

/// A profile, as found in the profiles folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Profile {
    /// Its folder's name: the account the game played it with.
    pub account: String,
    /// The name it was given (in the game's Profiles screen).
    pub name: Option<String>,
    /// When it was last written.
    pub last_played: Option<SystemTime>,
    /// Whether it holds campaign saves.
    pub campaign: bool,
}

/// The `profile.dat` files in a profile's folder (one per profile ID).
fn profile_files(folder: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(folder) else { return Vec::new() };
    entries.flatten().map(|e| e.path().join(PROFILE_FILE)).filter(|p| p.is_file()).collect()
}

/// The newest time anything in `dir` was written, looking a few folders down.
fn newest(dir: &Path, depth: u32) -> Option<SystemTime> {
    let mut newest = fs::metadata(dir).and_then(|m| m.modified()).ok();
    if depth == 0 {
        return newest;
    }
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let time = if entry.path().is_dir() {
            newest_in(&entry.path(), depth - 1)
        } else {
            entry.metadata().and_then(|m| m.modified()).ok()
        };
        newest = newest.max(time);
    }
    newest
}

fn newest_in(dir: &Path, depth: u32) -> Option<SystemTime> {
    newest(dir, depth)
}

/// Whether a profile's folder holds campaign saves (a `SavedGame` folder with something in it).
fn has_campaign(folder: &Path) -> bool {
    fs::read_dir(folder)
        .into_iter()
        .flatten()
        .flatten()
        .any(|e| fs::read_dir(e.path().join("SavedGame")).is_ok_and(|mut d| d.next().is_some()))
}

/// The profiles in `root`, the most recently played first.
#[must_use]
pub fn list(root: &Path) -> Vec<Profile> {
    let mut found: Vec<Profile> = fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().is_dir())
        .filter_map(|e| {
            let files = profile_files(&e.path());
            let first = files.first()?;
            Some(Profile {
                account: e.file_name().to_string_lossy().into_owned(),
                name: fs::read(first).ok().as_deref().and_then(name_in),
                last_played: newest(&e.path(), 3),
                campaign: has_campaign(&e.path()),
            })
        })
        .collect();
    found.sort_by(|a, b| b.last_played.cmp(&a.last_played));
    found
}

/// What [`ensure`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ensured {
    /// The account has a profile already.
    Present,
    /// It was given a copy of the profile of `from` (the one last played on this PC).
    Copied { from: String },
    /// It was given a new profile.
    Made,
}

/// Makes sure `account` has a profile in `root` before the game looks, so it doesn't ask for a
/// name: a copy of the profile last played here, or a new one, named after the account.
///
/// # Errors
/// The account's name can't be a folder's, or the profile couldn't be written.
pub fn ensure(root: &Path, account: &str) -> io::Result<Ensured> {
    let folder = folder_for(account).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "the account's name can't be a folder's"))?;
    let target = root.join(folder);
    if !profile_files(&target).is_empty() {
        return Ok(Ensured::Present);
    }
    fs::create_dir_all(root)?;
    if let Some(from) = list(root).into_iter().find(|p| p.account != folder) {
        copy_dir(&root.join(&from.account), &target)?;
        rename(&target, account)?;
        return Ok(Ensured::Copied { from: from.account });
    }
    let id = new_id();
    fs::create_dir_all(target.join(&id))?;
    fs::write(target.join(id).join(PROFILE_FILE), profile_dat(account))?;
    Ok(Ensured::Made)
}

/// Puts the profile of `from` in place of `account`'s (its own moved to `backups` first, in a
/// folder named after it and the time), named after the account.
///
/// # Errors
/// Either can't be a folder's name, or copying failed.
pub fn use_for(root: &Path, from: &str, account: &str, backups: &Path) -> io::Result<()> {
    let (Some(from), Some(folder)) = (folder_for(from), folder_for(account)) else {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a profile's name"));
    };
    if from == folder {
        return Ok(());
    }
    let target = root.join(folder);
    if target.exists() {
        fs::create_dir_all(backups)?;
        let kept = unused(&backups.join(format!("{folder} before {}", stamp())));
        copy_dir(&target, &kept)?;
        fs::remove_dir_all(&target)?;
    }
    copy_dir(&root.join(from), &target)?;
    rename(&target, account)
}

/// What a folder chosen to import holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Import {
    /// A profiles folder (every account's): the game's own, or the one in a Cross-Com backup or
    /// in a copy of the game's Documents folder.
    All(PathBuf),
    /// One account's profiles (a folder of profile IDs), going in as `account`.
    Account { from: PathBuf, account: String },
    /// One profile (a folder with `profile.dat` in it), going in as `account`, in a folder
    /// named `id`.
    Profile { from: PathBuf, account: String, id: String },
}

/// What `dir` holds that [`import`] can bring in, if anything.
#[must_use]
pub fn what_is(dir: &Path) -> Option<Import> {
    let name = |p: &Path| p.file_name().map(|n| n.to_string_lossy().into_owned());
    if dir.join(PROFILE_FILE).is_file() {
        // The game's IDs are numbers: a folder renamed gets a new one.
        let id = name(dir).filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())).unwrap_or_else(new_id);
        let from_name = fs::read(dir.join(PROFILE_FILE)).ok().as_deref().and_then(name_in);
        let account = dir
            .parent()
            .and_then(name)
            .filter(|a| folder_for(a).is_some())
            .or(from_name.filter(|a| folder_for(a).is_some()))
            .unwrap_or_else(|| "Imported".into());
        return Some(Import::Profile {
            from: dir.to_owned(),
            account,
            id,
        });
    }
    if !profile_files(dir).is_empty() {
        let account = name(dir).filter(|a| folder_for(a).is_some()).unwrap_or_else(|| "Imported".into());
        return Some(Import::Account { from: dir.to_owned(), account });
    }
    [dir.join("profiles"), dir.to_owned()].into_iter().find(|d| !list(d).is_empty()).map(Import::All)
}

/// Whether `dir` is `root`, in it, or holds it: nothing [`import`] can bring in.
#[must_use]
pub fn overlaps(root: &Path, dir: &Path) -> bool {
    let inside = |a: &Path, b: &Path| fs::canonicalize(a).ok().zip(fs::canonicalize(b).ok()).is_some_and(|(a, b)| a.starts_with(&b));
    inside(dir, root) || inside(root, dir)
}

/// Brings `what` into `root`: every account's profiles over what's there, or one account's in
/// place of its own. Keeping what it replaces is for the caller. The account it went in as.
///
/// # Errors
/// What's chosen is in `root` already, or copying failed.
pub fn import(root: &Path, what: &Import) -> io::Result<Option<String>> {
    let from = match what {
        Import::All(from) | Import::Account { from, .. } | Import::Profile { from, .. } => from,
    };
    fs::create_dir_all(root)?;
    if overlaps(root, from) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "it's the game's own profiles folder, or in it"));
    }
    match what {
        Import::All(from) => {
            copy_dir(from, root)?;
            Ok(None)
        }
        Import::Account { from, account } | Import::Profile { from, account, .. } => {
            let target = root.join(account);
            if target.exists() {
                fs::remove_dir_all(&target)?;
            }
            let to = match what {
                Import::Profile { id, .. } => target.join(id),
                _ => target,
            };
            copy_dir(from, &to)?;
            Ok(Some(account.clone()))
        }
    }
}

/// Gives every profile in `folder` the name `account`.
fn rename(folder: &Path, account: &str) -> io::Result<()> {
    for file in profile_files(folder) {
        let mut data = fs::read(&file)?;
        if data.len() < SIZE {
            data = profile_dat(account);
        } else {
            data[NAME_AT..NAME_AT + NAME_SPACE].fill(0);
            let fresh = profile_dat(account);
            data[NAME_AT..NAME_AT + MAX_NAME].copy_from_slice(&fresh[NAME_AT..NAME_AT + MAX_NAME]);
        }
        fs::write(file, data)?;
    }
    Ok(())
}

/// The deepest a copied folder goes below where the copy starts: a game profile is two levels
/// deep, a backup of every profile four.
const MAX_COPY_DEPTH: usize = 12;
/// The most files one copy takes: every profile on a PC is a few dozen.
const MAX_COPY_FILES: usize = 20_000;

/// Copies the folder `from` to `to`, everything in it.
///
/// Links (symbolic links, junctions) are skipped, not followed: a link back up the tree (a
/// Documents folder linked into itself, a synced folder's placeholders) would otherwise copy
/// forever. It goes folder by folder, not by recursion; folders more than [`MAX_COPY_DEPTH`]
/// levels down are left out (no profile is that deep: only a copy of such a loop, made by an
/// older client, is), and it stops past [`MAX_COPY_FILES`] files.
///
/// # Errors
/// Reading or writing failed, or the folder holds more files than any profiles folder.
pub fn copy_dir(from: &Path, to: &Path) -> io::Result<()> {
    let mut pending = vec![(from.to_path_buf(), to.to_path_buf(), 0usize)];
    let mut files = 0usize;
    while let Some((from, to, depth)) = pending.pop() {
        fs::create_dir_all(&to)?;
        for entry in fs::read_dir(&from)? {
            let entry = entry?;
            // The entry's own type, links not followed (a junction is a link on Windows).
            let kind = entry.file_type()?;
            if kind.is_symlink() {
                continue;
            }
            let target = to.join(entry.file_name());
            if kind.is_dir() {
                if depth < MAX_COPY_DEPTH {
                    pending.push((entry.path(), target, depth + 1));
                }
            } else {
                files += 1;
                if files > MAX_COPY_FILES {
                    return Err(io::Error::other(format!("{} holds more than {MAX_COPY_FILES} files", from.display())));
                }
                fs::copy(entry.path(), target)?;
            }
        }
    }
    Ok(())
}

/// `path`, or, when something's there already (a copy made the same minute), `path (2)`,
/// `path (3)`...: a copy never goes over another.
#[must_use]
pub fn unused(path: &Path) -> PathBuf {
    let mut n = 2;
    let mut free = path.to_owned();
    while free.exists() {
        free = PathBuf::from(format!("{} ({n})", path.display()));
        n += 1;
    }
    free
}

/// A new profile ID: a seven-digit number, as the game's are.
fn new_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos() ^ (d.as_secs() as u32));
    (1_000_000 + nanos % 9_000_000).to_string()
}

/// The time now (UTC, as it says), for a folder's name: `2026-11-27 1130 UTC`.
#[must_use]
pub fn stamp() -> String {
    let secs = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let days = (secs / 86_400) as i64;
    // Days to a civil date (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    let (hour, minute) = ((secs % 86_400) / 3600, (secs % 3600) / 60);
    format!("{year:04}-{month:02}-{day:02} {hour:02}{minute:02} UTC")
}

#[cfg(test)]
mod tests {

    #[test]
    fn a_copy_skips_links_and_stops_at_its_limits() {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("profiles");
        fs::create_dir_all(from.join("Kozak").join("5505194")).unwrap();
        fs::write(from.join("Kozak").join("5505194").join("profile.dat"), b"p").unwrap();
        // A link back up the tree: followed, it would copy forever.
        #[cfg(unix)]
        std::os::unix::fs::symlink(&from, from.join("Kozak").join("loop")).unwrap();
        let to = dir.path().join("copy");
        copy_dir(&from, &to).unwrap();
        assert_eq!(fs::read(to.join("Kozak").join("5505194").join("profile.dat")).unwrap(), b"p");
        assert!(!to.join("Kozak").join("loop").exists(), "the link isn't followed");

        let deep = dir.path().join("deep");
        let mut at = deep.clone();
        for n in 0..=MAX_COPY_DEPTH {
            at = at.join(n.to_string());
        }
        fs::create_dir_all(&at).unwrap();
        fs::write(deep.join("top.dat"), b"t").unwrap();
        fs::write(at.join("bottom.dat"), b"b").unwrap();
        let copy = dir.path().join("deep copy");
        copy_dir(&deep, &copy).unwrap();
        assert!(copy.join("top.dat").is_file(), "the rest is copied");
        let mut copied_bottom = copy.clone();
        for n in 0..=MAX_COPY_DEPTH {
            copied_bottom = copied_bottom.join(n.to_string());
        }
        assert!(!copied_bottom.join("bottom.dat").exists(), "deeper than a profiles folder: left out");
    }

    use super::*;

    /// As the game writes it (the Surface's own, its name aside).
    #[test]
    fn profile_dat_as_the_game_has_it() {
        let data = profile_dat("SurfaceTester");
        assert_eq!(data.len(), 69);
        assert_eq!(&data[..4], &[0, 0, 0, 0]);
        assert_eq!(&data[4..16], b"SurfaceTeste", "the game's 12 characters");
        assert!(data[16..68].iter().all(|b| *b == 0));
        assert_eq!(data[68], 1);
        assert_eq!(name_in(&data).as_deref(), Some("SurfaceTeste"));
        assert_eq!(name_in(&[0u8; 69]), None);
        assert_eq!(name_in(b"short"), None);
    }

    fn profile(root: &Path, account: &str, name: &str, campaign: bool) {
        let id = root.join(account).join("5505194");
        fs::create_dir_all(id.join("SavedGame")).unwrap();
        fs::write(id.join(PROFILE_FILE), profile_dat(name)).unwrap();
        fs::write(id.join("Settings.ini"), "[GRFS_GameOptions]\r\nSubtitles=1\r\n").unwrap();
        if campaign {
            fs::write(id.join("SavedGame").join("save0"), b"campaign").unwrap();
        }
    }

    #[test]
    fn a_new_account_gets_a_new_profile_named_after_it() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("profiles");
        assert_eq!(ensure(&root, "Kozak").unwrap(), Ensured::Made);
        let found = list(&root);
        assert_eq!((found.len(), found[0].account.as_str(), found[0].name.as_deref()), (1, "Kozak", Some("Kozak")));
        assert_eq!(ensure(&root, "Kozak").unwrap(), Ensured::Present, "once");
    }

    #[test]
    fn a_new_account_gets_the_profile_last_played_renamed() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("profiles");
        profile(&root, "UbisoftName", "oldname", true);
        assert_eq!(ensure(&root, "Kozak").unwrap(), Ensured::Copied { from: "UbisoftName".into() });
        let kozak = root.join("Kozak").join("5505194");
        assert_eq!(name_in(&fs::read(kozak.join(PROFILE_FILE)).unwrap()).as_deref(), Some("Kozak"));
        assert!(
            kozak.join("Settings.ini").is_file() && kozak.join("SavedGame").join("save0").is_file(),
            "options and campaign come along"
        );
        assert!(root.join("UbisoftName").join("5505194").join(PROFILE_FILE).is_file(), "the old one stays");
        let found = list(&root);
        assert!(found.iter().all(|p| p.campaign));
    }

    #[test]
    fn an_empty_folder_the_game_made_isnt_a_profile() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("profiles");
        fs::create_dir_all(root.join("Kozak")).unwrap();
        assert_eq!(ensure(&root, "Kozak").unwrap(), Ensured::Made);
    }

    #[test]
    fn using_another_profile_keeps_the_one_it_replaces() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("profiles");
        let backups = dir.path().join("backups");
        profile(&root, "Kozak", "Kozak", false);
        profile(&root, "UbisoftName", "oldname", true);
        use_for(&root, "UbisoftName", "Kozak", &backups).unwrap();
        assert!(has_campaign(&root.join("Kozak")));
        let kept: Vec<_> = fs::read_dir(&backups).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        assert!(kept.len() == 1 && kept[0].starts_with("Kozak before "), "{kept:?}");
    }

    #[test]
    fn names_that_cant_be_folders_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        for bad in ["", "..", "a/b", "a\\b", "c:x"] {
            assert!(ensure(dir.path(), bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn imports_what_a_folder_holds() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("game").join("profiles");
        profile(&root, "Kozak", "Kozak", false);
        // Elsewhere: a backup (a profiles folder in it), and a copy of another PC's profiles.
        let other = dir.path().join("other");
        profile(&other.join("Backup").join("profiles"), "Friend", "friend", true);
        profile(&other.join("pc").join("profiles"), "OldPc", "oldpc", true);
        assert_eq!(what_is(&other.join("Backup")), Some(Import::All(other.join("Backup").join("profiles"))));
        assert_eq!(what_is(&other.join("pc").join("profiles")), Some(Import::All(other.join("pc").join("profiles"))));
        let account = other.join("pc").join("profiles").join("OldPc");
        assert_eq!(
            what_is(&account),
            Some(Import::Account {
                from: account.clone(),
                account: "OldPc".into()
            })
        );
        let one = account.join("5505194");
        assert_eq!(
            what_is(&one),
            Some(Import::Profile {
                from: one.clone(),
                account: "OldPc".into(),
                id: "5505194".into()
            })
        );
        assert_eq!(what_is(&other), None, "two levels up is too far");
        assert_eq!(what_is(dir.path().join("nothing").as_path()), None);

        assert_eq!(import(&root, &what_is(&other.join("Backup")).unwrap()).unwrap(), None);
        assert_eq!(import(&root, &what_is(&one).unwrap()).unwrap().as_deref(), Some("OldPc"));
        let mut accounts: Vec<_> = list(&root).into_iter().map(|p| p.account).collect();
        accounts.sort();
        assert_eq!(accounts, ["Friend", "Kozak", "OldPc"]);
        assert!(has_campaign(&root.join("OldPc")));

        // One account's, in place of what it had: no profile of the old one left beside it.
        let renamed = dir.path().join("Kozak");
        copy_dir(&account.join("5505194"), &renamed.join("my profile")).unwrap();
        match what_is(&renamed.join("my profile")).unwrap() {
            Import::Profile { account, id, .. } => assert!(account == "Kozak" && id.len() == 7 && id != "my profile"),
            other => panic!("{other:?}"),
        }
        import(&root, &what_is(&renamed).unwrap()).unwrap();
        assert_eq!(profile_files(&root.join("Kozak")).len(), 1);
        assert!(has_campaign(&root.join("Kozak")));

        for own in [root.clone(), root.join("Kozak"), root.parent().unwrap().to_owned()] {
            assert!(import(&root, &Import::All(own)).is_err(), "not onto itself");
        }
    }

    #[test]
    fn copies_made_the_same_minute_dont_go_over_each_other() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("profiles");
        let backups = dir.path().join("backups");
        profile(&root, "Kozak", "Kozak", false);
        profile(&root, "A", "a", false);
        profile(&root, "B", "b", false);
        use_for(&root, "A", "Kozak", &backups).unwrap();
        use_for(&root, "B", "Kozak", &backups).unwrap();
        assert_eq!(fs::read_dir(&backups).unwrap().count(), 2);
        assert!(unused(&backups.join("new")).ends_with("new"));
    }

    #[test]
    fn stamps_the_time() {
        assert_eq!(stamp().len(), "2026-11-27 1130 UTC".len());
        assert!(stamp().ends_with(" UTC"));
    }
}
