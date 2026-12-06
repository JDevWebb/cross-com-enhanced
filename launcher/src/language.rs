//! The language of the game's text. The game reads it from one registry value, `langId` (a
//! DWORD), in `HKLM\SOFTWARE\Ubisoft\Tom Clancy's Ghost Recon Future Soldier`: it looks in the
//! 64-bit view first and in the 32-bit one (`WOW6432Node`) only when the first has no such key,
//! and takes English (1) when there's no value. Steam's installer writes it for the player's
//! Steam language, which is why a copy started from Steam can be in another language than one
//! started by the launcher. The text then comes from `Language\Oasis_<name>.inf` (and each DLC
//! pack's). Writing `HKLM` needs Windows' permission prompt. On Linux the game runs under Wine, and
//! the same key is in its prefix's registry: `wine reg add` writes it, no permission needed, and
//! `system.reg` is where it's read. Voices are not touched.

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
/// order. Empty with no game, or on Linux with no Wine prefix found for it.
#[must_use]
pub fn available(game: &Path) -> Vec<String> {
    if !cfg!(windows) && crate::wine::prefix_of(game).is_none() {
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

/// The language the game in `game` starts in now, as the game reads it.
#[must_use]
pub fn current(game: &Path) -> String {
    #[cfg(not(windows))]
    {
        let text = crate::wine::prefix_of(game).and_then(|p| fs::read_to_string(p.join("system.reg")).ok());
        if let Some(name) = text.as_deref().and_then(registry_language).and_then(name_of) {
            return name.to_owned();
        }
    }
    #[cfg(windows)]
    {
        let _ = game;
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

/// The `langId` in a Wine prefix's `system.reg`, read as the game does: from the 64-bit key's
/// section, and from the `Wow6432Node` one only when there's no 64-bit section.
#[cfg_attr(windows, allow(dead_code))]
fn registry_language(system_reg: &str) -> Option<u32> {
    let wanted = KEY.replace('\\', "\\\\").to_lowercase();
    let wow = wanted.replacen("software\\\\", "software\\\\wow6432node\\\\", 1);
    let mut found: [Option<Option<u32>>; 2] = [None, None];
    let mut at = None;
    for line in system_reg.lines() {
        if let Some(rest) = line.strip_prefix('[') {
            let name = rest.split(']').next().unwrap_or_default().to_lowercase();
            at = if name == wanted {
                found[0] = Some(None);
                Some(0)
            } else if name == wow {
                found[1] = Some(None);
                Some(1)
            } else {
                None
            };
        } else if let Some(i) = at {
            let lower = line.to_lowercase();
            if let Some(value) = lower.strip_prefix("\"langid\"=dword:") {
                found[i] = Some(u32::from_str_radix(value.trim(), 16).ok());
            }
        }
    }
    found[0].or(found[1]).flatten()
}

/// The arguments that make `reg.exe` write the language's id into the 64-bit view.
#[cfg_attr(not(windows), allow(dead_code))]
fn reg_args(id: u32) -> String {
    format!(r#"add "HKLM\{KEY}" /v langId /t REG_DWORD /d {id} /f /reg:64"#)
}

/// Puts the game's text into `language` (a name from `available`). Windows asks the player's
/// permission first.
pub fn set(game: &Path, language: &str) -> Result<(), String> {
    let id = id_of(language).ok_or_else(|| format!("The game has no {language} text."))?;
    set_id(game, id, language)
}

#[cfg(windows)]
fn set_id(game: &Path, id: u32, language: &str) -> Result<(), String> {
    let root = std::env::var_os("SystemRoot").map_or_else(|| std::path::PathBuf::from(r"C:\Windows"), std::path::PathBuf::from);
    let reg = root.join("System32").join("reg.exe");
    match crate::firewall::elevated(&reg, &reg_args(id)) {
        Ok(0) => {}
        Ok(code) => return Err(format!("Windows couldn't set the language (reg.exe ended with {code}).")),
        Err(e) if e == "declined" => return Err("Changing the game's language needs Windows' permission, and it wasn't given.".into()),
        Err(e) => return Err(format!("Couldn't ask Windows to set the language: {e}.")),
    }
    if current(game) == language {
        Ok(())
    } else {
        Err("Windows took the change, but the game's language is still another: another program may set it.".into())
    }
}

#[cfg(not(windows))]
fn set_id(game: &Path, id: u32, language: &str) -> Result<(), String> {
    let mut wine = crate::wine::in_prefix(game).ok_or("Couldn't find the game's Wine prefix.")?;
    let done = wine
        .args(["reg", "add", &format!(r"HKLM\{KEY}"), "/v", "langId", "/t", "REG_DWORD", "/d", &id.to_string(), "/f"])
        .output()
        .map_err(|e| format!("Couldn't run Wine to set the language: {e}."))?;
    if !done.status.success() {
        return Err(format!("Wine couldn't set the language ({}).", done.status));
    }
    // Wine writes system.reg when its server ends, up to ten seconds on.
    for _ in 0..80 {
        if current(game) == language {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    Err("Wine took the change, but hasn't saved it yet: close the game and look again.".into())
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

    #[test]
    fn reads_the_language_from_a_wine_registry_file() {
        let section = |wow: bool, value: &str| {
            let sub = if wow { r"Software\\Wow6432Node\\Ubisoft" } else { r"Software\\Ubisoft" };
            format!("[{sub}\\\\Tom Clancy's Ghost Recon Future Soldier] 1700000000\n#time=1\n{value}\n\n")
        };
        let other = "[Software\\\\Other] 1\n\"langId\"=dword:00000009\n\n";
        assert_eq!(registry_language(&format!("{other}{}", section(false, "\"langId\"=dword:00000005"))), Some(5));
        assert_eq!(registry_language(&section(true, "\"langid\"=dword:0000000d")), Some(13));
        // The 64-bit key without a value: English, whatever the 32-bit one says.
        assert_eq!(
            registry_language(&(section(false, "\"SKU_Name\"=\"PC_Retail_WW\"") + &section(true, "\"langId\"=dword:00000005"))),
            None
        );
        assert_eq!(registry_language(other), None);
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
