//! The game's folder: finding it, and putting Cross-Com's client DLLs into it.
//!
//! The game loads `ubiorbitapi_r2_loader.dll` and `uplay_r1_loader.dll` from its folder.
//! Installing writes Cross-Com's over them, first keeping the game's own as `*.orig` (once: a
//! later install never overwrites the originals). Restoring puts the originals back.

use std::path::Path;
use std::path::PathBuf;

use crate::client::File;

/// The DLLs Cross-Com replaces.
pub const CLIENT_DLLS: [&str; 2] = ["ubiorbitapi_r2_loader.dll", "uplay_r1_loader.dll"];
/// The game's executables: DirectX 11, and DirectX 9 for older cards.
pub const EXE_DX11: &str = "Future Soldier DX11.exe";
pub const EXE_DX9: &str = "Future Soldier DX9.exe";
/// Where the game keeps its originals of the DLLs.
const ORIGINAL_SUFFIX: &str = ".orig";

/// Whether `dir` holds the game.
#[must_use]
pub fn is_game_dir(dir: &Path) -> bool {
    dir.join(EXE_DX11).is_file() || dir.join(EXE_DX9).is_file()
}

/// Folders the game is often installed in, under each of `roots` (drive roots and Program Files
/// folders): Ubisoft Connect and Steam libraries.
#[must_use]
pub fn usual_places(roots: &[PathBuf]) -> Vec<PathBuf> {
    const UNDER: [&str; 6] = [
        "Ubisoft/Ubisoft Game Launcher/games/Tom Clancy's Ghost Recon Future Soldier",
        "Ubisoft Game Launcher/games/Tom Clancy's Ghost Recon Future Soldier",
        "Steam/steamapps/common/Ghost Recon Future Soldier",
        "Steam/steamapps/common/Tom Clancy's Ghost Recon Future Soldier",
        "SteamLibrary/steamapps/common/Ghost Recon Future Soldier",
        "Games/Tom Clancy's Ghost Recon Future Soldier",
    ];
    roots.iter().flat_map(|root| UNDER.iter().map(move |u| root.join(u))).collect()
}

/// Where to look for the game on its own: the folders the Ubisoft launcher and Steam recorded,
/// and Program Files. Not folders elsewhere on the drives: on a shared PC anyone could make one
/// holding an exe the launcher would then start. Players choose any other folder themselves.
#[cfg(windows)]
#[must_use]
pub fn candidates() -> Vec<PathBuf> {
    use winreg::enums::HKEY_CURRENT_USER;
    use winreg::enums::HKEY_LOCAL_MACHINE;
    use winreg::RegKey;
    let mut found = Vec::new();
    if let Ok(installs) = RegKey::predef(HKEY_LOCAL_MACHINE).open_subkey(r"SOFTWARE\WOW6432Node\Ubisoft\Launcher\Installs") {
        for id in installs.enum_keys().flatten() {
            if let Ok(dir) = installs.open_subkey(&id).and_then(|k| k.get_value::<String, _>("InstallDir")) {
                found.push(PathBuf::from(dir));
            }
        }
    }
    let mut roots: Vec<PathBuf> = ["ProgramFiles(x86)", "ProgramFiles"].iter().filter_map(std::env::var_os).map(PathBuf::from).collect();
    if let Ok(steam) = RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey(r"Software\Valve\Steam")
        .and_then(|k| k.get_value::<String, _>("SteamPath"))
    {
        if let Some(parent) = Path::new(&steam).parent() {
            roots.push(parent.to_path_buf());
        }
    }
    found.extend(usual_places(&roots));
    found
}

/// On Linux: Steam's libraries and the usual places in Wine prefixes, under the user's home
/// ([`crate::wine::candidates`]).
#[cfg(not(windows))]
#[must_use]
pub fn candidates() -> Vec<PathBuf> {
    std::env::var_os("HOME").map(|home| crate::wine::candidates(Path::new(&home))).unwrap_or_default()
}

/// The first of `candidates` that holds the game.
#[must_use]
pub fn find(candidates: &[PathBuf]) -> Option<PathBuf> {
    candidates.iter().find(|d| is_game_dir(d)).cloned()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Installed {
    /// The game's own DLLs.
    No,
    /// Cross-Com's, as shipped with this launcher.
    Yes,
    /// Cross-Com's, but different from this launcher's (an older or newer version).
    Other,
}

/// Whether Cross-Com's client is in `game`, compared with `client` (the DLLs to install).
#[must_use]
pub fn installed(game: &Path, client: &[File]) -> Installed {
    let backed_up = CLIENT_DLLS.iter().all(|d| original(game, d).is_file());
    if !backed_up {
        return Installed::No;
    }
    let same = client.iter().all(|(name, bytes)| std::fs::read(game.join(name)).is_ok_and(|b| b == *bytes));
    if same {
        Installed::Yes
    } else {
        Installed::Other
    }
}

/// The game's own DLLs, as its release ships them: their SHA-256.
const GAMES_OWN: [(&str, &str); 2] = [
    ("ubiorbitapi_r2_loader.dll", "bb6ca200ffb7c895746505c5aadbb374e4340b81f7d21be11f4df2bd94cddb15"),
    ("uplay_r1_loader.dll", "75c37f0fdc4870bbe7ee1f594baebd7c61331f0854b9bea3bf035ccad54799d8"),
];

fn sha256(bytes: &[u8]) -> String {
    ring::digest::digest(&ring::digest::SHA256, bytes).as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

/// Whether the game was set up for another online service before Cross-Com: the DLLs it had
/// before Cross-Com's (kept as `.orig`), or has now when Cross-Com's aren't in, are neither the
/// game's own nor Cross-Com's (`client`, or any version's: they say so).
#[must_use]
pub fn other_service(game: &Path, client: &[File]) -> bool {
    CLIENT_DLLS.iter().any(|dll| {
        let kept = original(game, dll);
        let Ok(bytes) = std::fs::read(if kept.is_file() { kept } else { game.join(dll) }) else {
            return false;
        };
        let own = GAMES_OWN.iter().any(|(name, hash)| name == dll && *hash == sha256(&bytes));
        let ours = client.iter().any(|(_, b)| *b == bytes.as_slice()) || memchr::memmem::find(&bytes, b"Cross-Com").is_some();
        !own && !ours
    })
}

/// Puts the other online service's DLLs (see [`other_service`]) back in place of Cross-Com's, so
/// the game plays there for now; Play puts Cross-Com's back (keeping these again). Whether it did.
pub fn use_other_service(game: &Path, client: &[File]) -> Result<bool, String> {
    if !other_service(game, client) || !CLIENT_DLLS.iter().all(|d| original(game, d).is_file()) {
        return Ok(false);
    }
    restore(game).map(|()| true)
}

fn original(game: &Path, dll: &str) -> PathBuf {
    game.join(format!("{dll}{ORIGINAL_SUFFIX}"))
}

/// Writes Cross-Com's DLLs into `game`, keeping the game's own first.
pub fn install(game: &Path, client: &[File]) -> Result<(), String> {
    if !is_game_dir(game) {
        return Err(format!("{} isn't the game's folder", game.display()));
    }
    for (dll, bytes) in client {
        let (current, kept) = (game.join(dll), original(game, dll));
        if current.is_file() && !kept.exists() {
            std::fs::copy(&current, &kept).map_err(|e| format!("couldn't keep the game's {dll}: {e}"))?;
        }
        replace(&current, bytes).map_err(|e| format!("couldn't install {dll}: {e} (is the game running?)"))?;
    }
    Ok(())
}

/// Puts `bytes` at `path` as a new file (written beside it, then moved over it) rather than
/// rewriting the file there: a game running under Wine has its DLLs mapped and dies when they're
/// rewritten under it, while a new file leaves it its own. (On Windows the move is refused while
/// the game has them open, as the write was.)
fn replace(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut new = path.as_os_str().to_owned();
    new.push(".new");
    let new = PathBuf::from(new);
    std::fs::write(&new, bytes)
        .and_then(|()| match std::fs::metadata(path) {
            Ok(was) => std::fs::set_permissions(&new, was.permissions()),
            Err(_) => Ok(()),
        })
        .and_then(|()| std::fs::rename(&new, path))
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&new);
        })
}

/// Puts the game's own DLLs back.
pub fn restore(game: &Path) -> Result<(), String> {
    for dll in CLIENT_DLLS {
        let kept = original(game, dll);
        if kept.is_file() {
            // Moved, not copied over: see [`replace`].
            std::fs::rename(&kept, game.join(dll)).map_err(|e| format!("couldn't restore {dll}: {e} (is the game running?)"))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn game() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(EXE_DX11), b"exe").unwrap();
        for dll in CLIENT_DLLS {
            std::fs::write(dir.path().join(dll), b"ubisoft").unwrap();
        }
        dir
    }

    fn client(contents: &'static [u8]) -> [File; 2] {
        [(CLIENT_DLLS[0], contents), (CLIENT_DLLS[1], contents)]
    }

    #[test]
    fn knows_another_services_dlls_from_the_games_own_and_ours() {
        let game = game();
        let ours: Vec<File> = vec![(CLIENT_DLLS[0], b"ours"), (CLIENT_DLLS[1], b"ours")];
        assert!(other_service(game.path(), &ours), "unknown DLLs");
        assert_eq!(use_other_service(game.path(), &ours), Ok(false), "nothing kept to put back");
        install(game.path(), &ours).unwrap();
        assert!(other_service(game.path(), &ours), "kept as the originals");
        assert_eq!(use_other_service(game.path(), &ours), Ok(true));
        assert_eq!(std::fs::read(game.path().join(CLIENT_DLLS[0])).unwrap(), b"ubisoft");
        assert_eq!(installed(game.path(), &ours), Installed::No, "Play installs Cross-Com's again");

        // An older Cross-Com client, by its name in it.
        std::fs::write(game.path().join(CLIENT_DLLS[0]), b"..Cross-Com..").unwrap();
        std::fs::write(game.path().join(CLIENT_DLLS[1]), b"..Cross-Com..").unwrap();
        assert!(!other_service(game.path(), &ours));
    }

    #[test]
    fn installs_keeping_the_originals_once_and_restores_them() {
        let game = game();
        let ours = client(b"cross-com 1");
        assert_eq!(installed(game.path(), &ours), Installed::No);
        install(game.path(), &ours).unwrap();
        assert_eq!(installed(game.path(), &ours), Installed::Yes);
        assert_eq!(std::fs::read(game.path().join(CLIENT_DLLS[0])).unwrap(), b"cross-com 1");

        // An update: the originals stay the game's.
        let newer = client(b"cross-com 2");
        assert_eq!(installed(game.path(), &newer), Installed::Other);
        install(game.path(), &newer).unwrap();
        assert_eq!(std::fs::read(original(game.path(), CLIENT_DLLS[1])).unwrap(), b"ubisoft");

        restore(game.path()).unwrap();
        assert_eq!(std::fs::read(game.path().join(CLIENT_DLLS[0])).unwrap(), b"ubisoft");
        assert_eq!(installed(game.path(), &newer), Installed::No);
    }

    /// A running game (under Wine) keeps the DLLs it has open: they're new files, not rewritten.
    #[cfg(unix)]
    #[test]
    fn a_running_game_keeps_the_dlls_it_has() {
        use std::io::Read;
        let game = game();
        let dll = game.path().join(CLIENT_DLLS[0]);
        let had = |mut open: std::fs::File| {
            let mut had = Vec::new();
            open.read_to_end(&mut had).unwrap();
            had
        };
        let open = std::fs::File::open(&dll).unwrap();
        install(game.path(), &client(b"cross-com 1")).unwrap();
        assert_eq!(had(open), b"ubisoft");
        let open = std::fs::File::open(&dll).unwrap();
        restore(game.path()).unwrap();
        assert_eq!(had(open), b"cross-com 1");
        let names: Vec<_> = std::fs::read_dir(game.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert!(!names.iter().any(|n| n.to_string_lossy().ends_with(".new")), "{names:?}");
    }

    #[test]
    fn refuses_what_isnt_the_game() {
        let not_game = tempfile::tempdir().unwrap();
        assert!(install(not_game.path(), &client(b"x")).is_err());
    }

    #[test]
    fn finds_the_game_in_the_usual_places() {
        let root = tempfile::tempdir().unwrap();
        let places = usual_places(&[root.path().to_path_buf()]);
        assert!(find(&places).is_none());
        let dir = root.path().join("Steam/steamapps/common/Ghost Recon Future Soldier");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(EXE_DX9), b"exe").unwrap();
        assert_eq!(find(&places), Some(dir));
    }
}
