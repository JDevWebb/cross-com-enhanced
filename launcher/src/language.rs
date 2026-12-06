//! The language of the game's text. The game reads it from one registry value, `langId` (a
//! DWORD), in `HKLM\SOFTWARE\Ubisoft\Tom Clancy's Ghost Recon Future Soldier`: it looks in the
//! 64-bit view first and in the 32-bit one (`WOW6432Node`) only when the first has no such key,
//! and takes English (1) when there's no value. Steam's installer writes it for the player's
//! Steam language, which is why a copy started from Steam can be in another language than one
//! started by the launcher. The text then comes from `Language\Oasis_<name>.inf` (and each DLC
//! pack's). Writing `HKLM` needs Windows' permission prompt. Voices are not touched.

use std::fs;
use std::path::Path;

const ENGLISH: &str = "English";

/// The game's language ids, with the name its text file (`Oasis_<name>.inf`) has.
const IDS: [(u32, &str); 14] = [
    (1, ENGLISH),
    (2, "Japanese"),
    (3, "German"),
    (4, "French"),
    (5, "Spanish"),
    (6, "Italian"),
    (9, "Brazil"),
    (11, "Polish"),
    (12, "Russian"),
    (13, "Dutch"),
    (15, "Swedish"),
    (16, "Norwegian"),
    (17, "Danish"),
    (19, "Czech"),
];

#[cfg_attr(not(windows), allow(dead_code))]
const KEY: &str = r"SOFTWARE\Ubisoft\Tom Clancy's Ghost Recon Future Soldier";

fn id_of(language: &str) -> Option<u32> {
    IDS.iter().find(|(_, name)| *name == language).map(|(id, _)| *id)
}

#[cfg_attr(not(windows), allow(dead_code))]
fn name_of(id: u32) -> Option<&'static str> {
    IDS.iter().find(|(i, _)| *i == id).map(|(_, name)| *name)
}

/// The languages the game has text for, as the files name them: "English" first, the rest in
/// order. Empty where the setting isn't available (anywhere but Windows) or with no game.
#[must_use]
pub fn available(game: &Path) -> Vec<String> {
    if !cfg!(windows) {
        return Vec::new();
    }
    let Ok(entries) = fs::read_dir(game.join("Language")) else { return Vec::new() };
    let mut names: Vec<String> = entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            name.strip_prefix("Oasis_")?.strip_suffix(".inf").map(str::to_owned)
        })
        .filter(|n| n != ENGLISH && id_of(n).is_some())
        .collect();
    if names.is_empty() {
        return Vec::new();
    }
    names.sort();
    names.insert(0, ENGLISH.to_owned());
    names
}

/// How the player sees a language's name.
#[must_use]
pub fn display(language: &str) -> &str {
    match language {
        "Brazil" => "Portuguese (Brazil)",
        other => other,
    }
}

/// The language the game starts in now, as the game reads it.
#[must_use]
pub fn current() -> String {
    #[cfg(windows)]
    {
        use winreg::enums::HKEY_LOCAL_MACHINE;
        use winreg::enums::KEY_READ;
        use winreg::enums::KEY_WOW64_32KEY;
        use winreg::enums::KEY_WOW64_64KEY;
        use winreg::RegKey;
        let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
        // The 64-bit key first; the 32-bit one only when that has no key at all.
        let key = hklm
            .open_subkey_with_flags(KEY, KEY_READ | KEY_WOW64_64KEY)
            .or_else(|_| hklm.open_subkey_with_flags(KEY, KEY_READ | KEY_WOW64_32KEY));
        if let Ok(key) = key {
            if let Some(name) = key.get_value::<u32, _>("langId").ok().and_then(name_of) {
                return name.to_owned();
            }
        }
    }
    ENGLISH.to_owned()
}

/// The arguments that make `reg.exe` write the language's id into the 64-bit view.
#[cfg_attr(not(windows), allow(dead_code))]
fn reg_args(id: u32) -> String {
    format!(r#"add "HKLM\{KEY}" /v langId /t REG_DWORD /d {id} /f /reg:64"#)
}

/// Puts the game's text into `language` (a name from `available`). Windows asks the player's
/// permission first.
pub fn set(language: &str) -> Result<(), String> {
    let id = id_of(language).ok_or_else(|| format!("The game has no {language} text."))?;
    set_id(id, language)
}

#[cfg(windows)]
fn set_id(id: u32, language: &str) -> Result<(), String> {
    let root = std::env::var_os("SystemRoot").map_or_else(|| std::path::PathBuf::from(r"C:\Windows"), std::path::PathBuf::from);
    let reg = root.join("System32").join("reg.exe");
    match crate::firewall::elevated(&reg, &reg_args(id)) {
        Ok(0) => {}
        Ok(code) => return Err(format!("Windows couldn't set the language (reg.exe ended with {code}).")),
        Err(e) if e == "declined" => return Err("Changing the game's language needs Windows' permission, and it wasn't given.".into()),
        Err(e) => return Err(format!("Couldn't ask Windows to set the language: {e}.")),
    }
    if current() == language {
        Ok(())
    } else {
        Err("Windows took the change, but the game's language is still another: another program may set it.".into())
    }
}

#[cfg(not(windows))]
fn set_id(_id: u32, _language: &str) -> Result<(), String> {
    Err("Changing the game's language isn't available here.".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_and_names_go_both_ways() {
        for (id, name) in IDS {
            assert_eq!(id_of(name), Some(id));
            assert_eq!(name_of(id), Some(name));
        }
        assert_eq!(id_of("Klingon"), None);
        assert_eq!(name_of(7), None);
        assert_eq!(id_of("Spanish"), Some(5));
        assert_eq!(id_of("Brazil"), Some(9));
    }

    #[test]
    fn writes_the_64_bit_value() {
        assert_eq!(
            reg_args(5),
            r#"add "HKLM\SOFTWARE\Ubisoft\Tom Clancy's Ghost Recon Future Soldier" /v langId /t REG_DWORD /d 5 /f /reg:64"#
        );
    }

    #[cfg(windows)]
    #[test]
    fn lists_what_the_game_has() {
        let game = tempfile::tempdir().unwrap();
        let dir = game.path().join("Language");
        fs::create_dir_all(&dir).unwrap();
        for name in ["English", "Spanish", "Brazil", "Chinese"] {
            fs::write(dir.join(format!("Oasis_{name}.inf")), name).unwrap();
        }
        // Chinese has no id in the game.
        assert_eq!(available(game.path()), ["English", "Brazil", "Spanish"]);
        assert!(available(tempfile::tempdir().unwrap().path()).is_empty());
    }
}
