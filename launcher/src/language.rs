//! The language of the game's text. The game reads `Language\Oasis_English.inf` (and the same
//! file in each DLC pack's `Language` folder), whatever Cross-Com's DLLs are, and every
//! language's file sits beside it. Choosing a language puts that language's file where the
//! English one is, after setting the English one aside as `Oasis_English.inf.orig`; choosing
//! English puts it back. Voices are not touched.

use std::fs;
use std::path::Path;
use std::path::PathBuf;

const ENGLISH: &str = "English";
const KEPT: &str = "Oasis_English.inf.orig";

/// The folders holding a set of `Oasis_*.inf` files: the game's own, then each DLC pack's.
fn folders(game: &Path) -> Vec<PathBuf> {
    let mut all = vec![game.join("Language")];
    if let Ok(entries) = fs::read_dir(game.join("DLC")) {
        let mut packs: Vec<PathBuf> = entries.flatten().map(|e| e.path().join("Language")).collect();
        packs.sort();
        all.extend(packs);
    }
    all.retain(|d| d.join("Oasis_English.inf").is_file());
    all
}

fn file_of(language: &str) -> String {
    format!("Oasis_{language}.inf")
}

/// The languages the game has, as the files name them ("English" first, the rest in order).
pub fn available(game: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(game.join("Language")) else { return Vec::new() };
    let mut names: Vec<String> = entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            name.strip_prefix("Oasis_")?.strip_suffix(".inf").map(str::to_owned)
        })
        .filter(|n| n != ENGLISH)
        .collect();
    if names.is_empty() || !game.join("Language").join(file_of(ENGLISH)).is_file() {
        return Vec::new();
    }
    names.sort();
    names.insert(0, ENGLISH.to_owned());
    names
}

/// How the player sees a language's name.
pub fn display(language: &str) -> &str {
    match language {
        "Brazil" => "Portuguese (Brazil)",
        other => other,
    }
}

/// The language the game's text is in now: the one whose file the English file matches, while
/// the English one is set aside.
pub fn current(game: &Path) -> String {
    let dir = game.join("Language");
    if !dir.join(KEPT).is_file() {
        return ENGLISH.to_owned();
    }
    let Ok(now) = fs::read(dir.join(file_of(ENGLISH))) else { return ENGLISH.to_owned() };
    for name in available(game) {
        if name != ENGLISH && fs::read(dir.join(file_of(&name))).is_ok_and(|b| b == now) {
            return name;
        }
    }
    ENGLISH.to_owned()
}

/// Puts the game's text into `language` (a name from `available`).
pub fn set(game: &Path, language: &str) -> Result<(), String> {
    if !available(game).iter().any(|n| n == language) {
        return Err(format!("The game has no {language} text."));
    }
    for dir in folders(game) {
        let english = dir.join(file_of(ENGLISH));
        let kept = dir.join(KEPT);
        let busy = |e: std::io::Error| format!("Couldn't change the game's text ({e}). Close the game and try again.");
        if language == ENGLISH {
            if kept.is_file() {
                fs::rename(&kept, &english).map_err(busy)?;
            }
            continue;
        }
        let source = dir.join(file_of(language));
        if !source.is_file() {
            // A pack without that language stays as it is, in English.
            if kept.is_file() {
                fs::rename(&kept, &english).map_err(busy)?;
            }
            continue;
        }
        if !kept.is_file() {
            fs::copy(&english, &kept).map_err(busy)?;
        }
        let part = dir.join("Oasis_English.inf.new");
        fs::copy(&source, &part).map_err(busy)?;
        fs::rename(&part, &english).map_err(busy)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn game() -> tempfile::TempDir {
        let game = tempfile::tempdir().unwrap();
        for (dir, extra) in [("Language", true), ("DLC/dlc1/Language", true), ("DLC/dlc2/Language", false)] {
            let d = game.path().join(dir);
            fs::create_dir_all(&d).unwrap();
            fs::write(d.join("Oasis_English.inf"), format!("english {dir}")).unwrap();
            if extra {
                fs::write(d.join("Oasis_Spanish.inf"), format!("spanish {dir}")).unwrap();
                fs::write(d.join("Oasis_Brazil.inf"), format!("brazil {dir}")).unwrap();
            }
        }
        game
    }

    fn text(game: &Path, dir: &str) -> String {
        fs::read_to_string(game.join(dir).join("Oasis_English.inf")).unwrap()
    }

    #[test]
    fn lists_what_the_game_has() {
        let g = game();
        assert_eq!(available(g.path()), ["English", "Brazil", "Spanish"]);
        assert_eq!(current(g.path()), "English");
        assert!(available(tempfile::tempdir().unwrap().path()).is_empty());
    }

    #[test]
    fn switches_the_game_and_its_packs_and_back() {
        let g = game();
        set(g.path(), "Spanish").unwrap();
        assert_eq!(current(g.path()), "Spanish");
        assert_eq!(text(g.path(), "Language"), "spanish Language");
        assert_eq!(text(g.path(), "DLC/dlc1/Language"), "spanish DLC/dlc1/Language");
        // A pack with no Spanish stays in English.
        assert_eq!(text(g.path(), "DLC/dlc2/Language"), "english DLC/dlc2/Language");
        // Spanish to Brazil keeps the English original, not Spanish.
        set(g.path(), "Brazil").unwrap();
        assert_eq!(current(g.path()), "Brazil");
        set(g.path(), "English").unwrap();
        assert_eq!(current(g.path()), "English");
        assert_eq!(text(g.path(), "Language"), "english Language");
        assert_eq!(text(g.path(), "DLC/dlc1/Language"), "english DLC/dlc1/Language");
        assert!(!g.path().join("Language").join(KEPT).exists());
    }

    #[test]
    fn refuses_what_the_game_lacks() {
        let g = game();
        assert!(set(g.path(), "Klingon").is_err());
        assert_eq!(text(g.path(), "Language"), "english Language");
    }
}
