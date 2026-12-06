//! The game on Linux, where it runs under Wine: in Steam's Proton, or in a Wine prefix of its own
//! (plain Wine, Lutris, Heroic, Bottles). Where to look for it, the prefix it runs in (its
//! Documents folder holds the game's profiles), and how to start it.
//!
//! A Steam copy is started through Steam (`steam -applaunch`), which runs it in Proton with its
//! own prefix (`steamapps/compatdata/<app id>/pfx`). Any other copy is started with `wine` (or
//! `$CROSSCOM_WINE`) in the prefix the game's folder is in: the folder above its `drive_c`.
//! Either way the game loads Cross-Com's client DLLs from its folder, as on Windows.

use std::path::Path;
use std::path::PathBuf;

use crate::game;

/// The Wine to start a copy outside Steam with, unless `$CROSSCOM_WINE` names another.
pub const WINE: &str = "wine";

/// How a copy of the game is started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Runner {
    /// Through Steam, by its app ID. `flatpak`: Steam is the Flatpak.
    Steam { app: String, flatpak: bool },
    /// With Wine, in `prefix` (none found: Wine's default, `~/.wine`, or `$WINEPREFIX`).
    Wine { prefix: Option<PathBuf> },
}

/// The Steam app a game folder belongs to (`<library>/steamapps/common/<folder>`): its app ID,
/// from the library's `appmanifest_<id>.acf` that names the folder.
#[must_use]
pub fn steam_app(game_dir: &Path) -> Option<String> {
    let folder = game_dir.file_name()?.to_str()?;
    let common = game_dir.parent()?;
    if common.file_name()? != "common" {
        return None;
    }
    let steamapps = common.parent()?;
    std::fs::read_dir(steamapps).ok()?.flatten().find_map(|entry| {
        let name = entry.file_name().to_string_lossy().into_owned();
        let id = name.strip_prefix("appmanifest_")?.strip_suffix(".acf")?.to_owned();
        let text = std::fs::read_to_string(entry.path()).ok()?;
        (vdf_value(&text, "installdir").as_deref() == Some(folder)).then_some(id)
    })
}

/// The first value of `key` in Valve's KeyValues text (`"key"   "value"`).
fn vdf_value(text: &str, key: &str) -> Option<String> {
    vdf_values(text, key).into_iter().next()
}

/// Every value of `key` in Valve's KeyValues text, in order.
fn vdf_values(text: &str, key: &str) -> Vec<String> {
    text.lines()
        .filter_map(|line| {
            let mut quoted = line.split('"').skip(1).step_by(2);
            (quoted.next()? == key).then(|| quoted.next().map(|v| v.replace("\\\\", "\\")))?
        })
        .collect()
}

/// The Wine prefix `game_dir` runs in: Proton's for a Steam copy, or the folder above the
/// `drive_c` it's in.
#[must_use]
pub fn prefix_of(game_dir: &Path) -> Option<PathBuf> {
    if let Some(app) = steam_app(game_dir) {
        let steamapps = game_dir.parent()?.parent()?;
        let pfx = steamapps.join("compatdata").join(app).join("pfx");
        return pfx.join("drive_c").is_dir().then_some(pfx);
    }
    game_dir
        .ancestors()
        .find(|a| a.file_name().is_some_and(|n| n == "drive_c"))
        .and_then(Path::parent)
        .map(Path::to_path_buf)
}

/// The Windows user's Documents folder in `prefix`: the user's whose Documents has the game's
/// profiles, else the Linux user's own (as Wine names it), else Proton's `steamuser`.
#[must_use]
pub fn documents(prefix: &Path) -> Option<PathBuf> {
    let users = prefix.join("drive_c").join("users");
    let all: Vec<PathBuf> = std::fs::read_dir(&users)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_name() != "Public")
        .map(|e| e.path().join("Documents"))
        .filter(|d| d.is_dir())
        .collect();
    let named = |name: Option<String>| name.map(|n| users.join(n).join("Documents")).filter(|d| all.contains(d));
    all.iter()
        .find(|d| crosscom_client_common::profiles::under(d).is_dir())
        .cloned()
        .or_else(|| named(std::env::var("USER").ok()))
        .or_else(|| named(Some("steamuser".into())))
        .or_else(|| all.first().cloned())
}

/// How to start the copy in `game_dir`.
#[must_use]
pub fn runner(game_dir: &Path) -> Runner {
    match steam_app(game_dir) {
        Some(app) => Runner::Steam {
            flatpak: game_dir.components().any(|c| c.as_os_str() == "com.valvesoftware.Steam"),
            app,
        },
        None => Runner::Wine { prefix: prefix_of(game_dir) },
    }
}

/// The command that starts `exe` (in `game_dir`).
#[must_use]
pub fn command(game_dir: &Path, exe: &Path) -> std::process::Command {
    match runner(game_dir) {
        Runner::Steam { app, flatpak } => {
            let mut command = if flatpak {
                let mut c = std::process::Command::new("flatpak");
                c.args(["run", "com.valvesoftware.Steam"]);
                c
            } else {
                std::process::Command::new("steam")
            };
            command.arg("-applaunch").arg(app);
            command
        }
        Runner::Wine { prefix } => {
            let wine = std::env::var_os("CROSSCOM_WINE").filter(|w| !w.is_empty()).unwrap_or_else(|| WINE.into());
            let mut command = std::process::Command::new(wine);
            command.arg(exe).current_dir(game_dir);
            if let Some(prefix) = prefix {
                command.env("WINEPREFIX", prefix);
            }
            command
        }
    }
}

/// Wine, set to the prefix `game_dir` runs in, to run something in it (a `reg` command): the
/// same `wine` as starts the game. `None` when no prefix is found for the folder.
#[must_use]
pub fn in_prefix(game_dir: &Path) -> Option<std::process::Command> {
    let prefix = prefix_of(game_dir)?;
    let wine = std::env::var_os("CROSSCOM_WINE").filter(|w| !w.is_empty()).unwrap_or_else(|| WINE.into());
    let mut command = std::process::Command::new(wine);
    command.env("WINEPREFIX", prefix);
    Some(command)
}

/// Steam's own folders under `home`: native, the Flatpak's and the Snap's.
fn steam_roots(home: &Path) -> Vec<PathBuf> {
    [
        ".local/share/Steam",
        ".steam/steam",
        ".steam/root",
        ".var/app/com.valvesoftware.Steam/.local/share/Steam",
        "snap/steam/common/.local/share/Steam",
    ]
    .iter()
    .map(|p| home.join(p))
    .filter(|p| p.join("steamapps").is_dir())
    .collect()
}

/// Every Steam library: each root, and the libraries its `libraryfolders.vdf` lists.
fn steam_libraries(home: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for root in steam_roots(home) {
        let listed = std::fs::read_to_string(root.join("steamapps").join("libraryfolders.vdf")).unwrap_or_default();
        found.push(root);
        found.extend(vdf_values(&listed, "path").into_iter().map(PathBuf::from));
    }
    let mut unique: Vec<PathBuf> = Vec::new();
    for library in found {
        let same = std::fs::canonicalize(&library).unwrap_or_else(|_| library.clone());
        if !unique.iter().any(|u| std::fs::canonicalize(u).unwrap_or_else(|_| u.clone()) == same) {
            unique.push(library);
        }
    }
    unique
}

/// Wine prefixes under `home`: Wine's own, Lutris's and Heroic's games, Bottles' bottles.
fn prefixes(home: &Path) -> Vec<PathBuf> {
    let mut found = vec![home.join(".wine")];
    for parent in [
        "Games",
        "Games/Heroic/Prefixes",
        "Games/Heroic/Prefixes/default",
        ".local/share/bottles/bottles",
        ".var/app/com.usebottles.bottles/data/bottles/bottles",
        ".var/app/net.lutris.Lutris/data/lutris/prefixes",
    ] {
        found.extend(std::fs::read_dir(home.join(parent)).into_iter().flatten().flatten().map(|e| e.path()));
    }
    found.retain(|p| p.join("drive_c").is_dir());
    found
}

/// Where to look for the game, under the user's home `home`: Steam's libraries, and the usual
/// places in each Wine prefix.
#[must_use]
pub fn candidates(home: &Path) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = steam_libraries(home)
        .into_iter()
        .flat_map(|library| ["Ghost Recon Future Soldier", "Tom Clancy's Ghost Recon Future Soldier"].map(|n| library.join("steamapps").join("common").join(n)))
        .collect();
    for prefix in prefixes(home) {
        let c = prefix.join("drive_c");
        found.extend(game::usual_places(&[c.join("Program Files (x86)"), c.join("Program Files"), c.clone()]));
    }
    found
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    fn game(dir: &Path) {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join(game::EXE_DX11), b"MZ").unwrap();
    }

    #[test]
    fn a_steam_copy_runs_through_steam_in_its_proton_prefix() {
        let home = tempfile::tempdir().unwrap();
        let steam = home.path().join(".local/share/Steam");
        let other = home.path().join("disk2/SteamLibrary");
        fs::create_dir_all(steam.join("steamapps")).unwrap();
        fs::write(
            steam.join("steamapps/libraryfolders.vdf"),
            format!(
                "\"libraryfolders\"\n{{\n\t\"0\"\n\t{{\n\t\t\"path\"\t\t\"{}\"\n\t}}\n\t\"1\"\n\t{{\n\t\t\"path\"\t\t\"{}\"\n\t}}\n}}\n",
                steam.display(),
                other.display()
            ),
        )
        .unwrap();
        let dir = other.join("steamapps/common/Ghost Recon Future Soldier");
        game(&dir);
        fs::write(
            other.join("steamapps/appmanifest_212630.acf"),
            "\"AppState\"\n{\n\t\"appid\"\t\t\"212630\"\n\t\"installdir\"\t\t\"Ghost Recon Future Soldier\"\n}\n",
        )
        .unwrap();
        fs::write(other.join("steamapps/appmanifest_10.acf"), "\"AppState\"\n{\n\t\"installdir\"\t\t\"Something Else\"\n}\n").unwrap();
        let pfx = other.join("steamapps/compatdata/212630/pfx");
        fs::create_dir_all(pfx.join("drive_c/users/steamuser/Documents")).unwrap();

        assert_eq!(game::find(&candidates(home.path())), Some(dir.clone()));
        assert_eq!(steam_app(&dir).as_deref(), Some("212630"));
        assert_eq!(
            runner(&dir),
            Runner::Steam {
                app: "212630".into(),
                flatpak: false
            }
        );
        assert_eq!(prefix_of(&dir), Some(pfx.clone()));
        assert_eq!(documents(&pfx), Some(pfx.join("drive_c/users/steamuser/Documents")));
        let command = command(&dir, &dir.join(game::EXE_DX11));
        assert_eq!(command.get_program(), "steam");
        assert_eq!(command.get_args().collect::<Vec<_>>(), ["-applaunch", "212630"]);
    }

    #[test]
    fn a_copy_in_a_wine_prefix_runs_with_wine_there() {
        let home = tempfile::tempdir().unwrap();
        let prefix = home.path().join("Games/ghost-recon-future-soldier");
        let dir = prefix.join("drive_c/Program Files (x86)/Ubisoft/Ubisoft Game Launcher/games/Tom Clancy's Ghost Recon Future Soldier");
        game(&dir);
        let docs = prefix.join("drive_c/users/someone/Documents");
        fs::create_dir_all(crosscom_client_common::profiles::under(&docs)).unwrap();
        fs::create_dir_all(prefix.join("drive_c/users/steamuser/Documents")).unwrap();

        assert_eq!(game::find(&candidates(home.path())), Some(dir.clone()));
        assert_eq!(steam_app(&dir), None);
        assert_eq!(runner(&dir), Runner::Wine { prefix: Some(prefix.clone()) });
        // The user whose Documents has the game's profiles, whoever's name it is.
        assert_eq!(documents(&prefix), Some(docs));
        let command = command(&dir, &dir.join(game::EXE_DX11));
        assert!(command.get_envs().any(|(k, v)| k == "WINEPREFIX" && v == Some(prefix.as_os_str())));
        assert_eq!(command.get_current_dir(), Some(dir.as_path()));
    }

    #[test]
    fn a_folder_outside_any_prefix_has_none() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join("games/grfs");
        game(&dir);
        assert_eq!(prefix_of(&dir), None);
        assert_eq!(runner(&dir), Runner::Wine { prefix: None });
        assert!(candidates(home.path()).is_empty());
    }
}
