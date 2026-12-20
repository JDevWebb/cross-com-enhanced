//! The Windows the client runs on, for the logs: its edition, release and build, Wine's version
//! under Wine, the display driver, recent WER crash summaries and loaded third-party modules.

use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;

/// `Windows 11 Pro 23H2 (build 22631)`, with ` under Wine 9.0` under Wine. `None` off Windows.
#[cfg(windows)]
#[must_use]
pub fn os_version() -> Option<String> {
    const KEY: &str = "SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion";
    let product = registry_string(KEY, "ProductName");
    let release = registry_string(KEY, "DisplayVersion").or_else(|| registry_string(KEY, "ReleaseId"));
    let build = registry_string(KEY, "CurrentBuildNumber").or_else(|| registry_string(KEY, "CurrentBuild"));
    let mut text = describe(product.as_deref(), release.as_deref(), build.as_deref())?;
    if let Some(wine) = wine_version() {
        text.push_str(&format!(" under Wine {wine}"));
    }
    Some(text)
}

#[cfg(not(windows))]
#[must_use]
pub fn os_version() -> Option<String> {
    None
}

/// The version from the registry's values. Windows 11 still calls itself Windows 10 there; its
/// builds start at 22000.
#[cfg_attr(not(windows), allow(dead_code))]
fn describe(product: Option<&str>, release: Option<&str>, build: Option<&str>) -> Option<String> {
    let mut product = product?.trim().to_owned();
    if build.and_then(|b| b.trim().parse::<u32>().ok()).is_some_and(|b| b >= 22_000) {
        product = product.replacen("Windows 10", "Windows 11", 1);
    }
    let mut text = product;
    if let Some(release) = release.map(str::trim).filter(|r| !r.is_empty()) {
        text.push_str(&format!(" {release}"));
    }
    if let Some(build) = build.map(str::trim).filter(|b| !b.is_empty()) {
        text.push_str(&format!(" (build {build})"));
    }
    Some(text)
}

#[cfg(windows)]
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// A string value under `HKEY_LOCAL_MACHINE`, from the registry's 64-bit view. The game is a
/// 32-bit program, so its plain reads go to the 32-bit view (`WOW6432Node`), whose `ProductName`
/// Windows 10 leaves at its install image's ("Windows 10 Enterprise" on a Pro machine). 32-bit
/// Windows has only the one view, and a plain read is the fallback for anything refusing the flag.
#[cfg(windows)]
fn registry_string(key: &str, value: &str) -> Option<String> {
    use windows_sys::Win32::System::Registry::RRF_SUBKEY_WOW6464KEY;

    let (key, value) = (wide(key), wide(value));
    registry_read(&key, &value, RRF_SUBKEY_WOW6464KEY).or_else(|| registry_read(&key, &value, 0))
}

/// One `RegGetValueW` of a string, with `view` added to its flags.
#[cfg(windows)]
fn registry_read(key: &[u16], value: &[u16], view: u32) -> Option<String> {
    use windows_sys::Win32::System::Registry::RegGetValueW;
    use windows_sys::Win32::System::Registry::HKEY_LOCAL_MACHINE;
    use windows_sys::Win32::System::Registry::RRF_RT_REG_SZ;

    let mut buf = [0u16; 256];
    let mut size = u32::try_from(std::mem::size_of_val(&buf)).ok()?;
    // SAFETY: NUL-terminated names, and the buffer with its size in bytes; the call writes at most that.
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            key.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_SZ | view,
            std::ptr::null_mut(),
            buf.as_mut_ptr().cast(),
            &mut size,
        )
    };
    if status != 0 {
        return None;
    }
    let len = (size as usize / 2).min(buf.len());
    let text = String::from_utf16_lossy(&buf[..len]);
    Some(text.trim_end_matches('\0').to_owned()).filter(|t| !t.is_empty())
}

/// Wine's version, when running under Wine (its `ntdll` has `wine_get_version`).
#[cfg(windows)]
fn wine_version() -> Option<String> {
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::System::LibraryLoader::GetProcAddress;

    let ntdll = wide("ntdll.dll");
    // SAFETY: a NUL-terminated name; ntdll is always loaded and never freed.
    let module = unsafe { GetModuleHandleW(ntdll.as_ptr()) };
    if module.is_null() {
        return None;
    }
    // SAFETY: a NUL-terminated name.
    let proc = unsafe { GetProcAddress(module, c"wine_get_version".as_ptr().cast()) }?;
    // SAFETY: Wine's `const char *wine_get_version(void)`, a static string.
    let get: unsafe extern "C" fn() -> *const std::ffi::c_char = unsafe { std::mem::transmute(proc) };
    let version = unsafe { get() };
    if version.is_null() {
        return None;
    }
    // SAFETY: a NUL-terminated static string.
    Some(unsafe { std::ffi::CStr::from_ptr(version) }.to_string_lossy().into_owned())
}

/// The display adapter and driver version (`NVIDIA GeForce RTX 3080 (driver 31.0.15.3623)`).
/// Windows only; `None` off Windows or when the display class has no `DriverDesc`/`DriverVersion`.
#[cfg(windows)]
#[must_use]
pub fn gpu_adapter() -> Option<String> {
    const CLASS: &str = "SYSTEM\\CurrentControlSet\\Control\\Class\\{4d36e968-e325-11ce-bfc1-08002be10318}";
    for n in 0..8 {
        let key = format!("{CLASS}\\{n:04}");
        let (Some(desc), Some(version)) = (registry_read_subkey(&key, "DriverDesc"), registry_read_subkey(&key, "DriverVersion")) else {
            continue;
        };
        if let Some(text) = gpu_text(&desc, &version) {
            return Some(text);
        }
    }
    None
}

#[cfg(not(windows))]
#[must_use]
pub fn gpu_adapter() -> Option<String> {
    None
}

/// One display adapter entry as people read it: name then driver version, bounded and one line.
#[cfg_attr(not(windows), allow(dead_code))]
fn gpu_text(desc: &str, version: &str) -> Option<String> {
    let clean = |s: &str| s.chars().filter(|c| !c.is_control()).collect::<String>().trim().to_owned();
    let desc = clean(desc);
    let version = clean(version);
    if desc.is_empty() {
        return None;
    }
    let text = if version.is_empty() { desc } else { format!("{desc} (driver {version})") };
    Some(text.chars().take(120).collect())
}

#[cfg(windows)]
fn registry_read_subkey(key: &str, value: &str) -> Option<String> {
    let key = wide(key);
    let value = wide(value);
    registry_read(&key, &value, 0)
}

/// The newest game WER report from the last day, as a short summary of its whitelisted fields.
#[cfg(windows)]
#[must_use]
pub fn wer_summary() -> Option<String> {
    let local = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty())?;
    let base = PathBuf::from(local).join("Microsoft").join("Windows").join("WER");
    newest_wer_in(&[base.join("ReportArchive"), base.join("ReportQueue")], now_secs())
}

#[cfg(not(windows))]
#[must_use]
pub fn wer_summary() -> Option<String> {
    None
}

/// The WER report of the game under `dirs`, from the last day: only `Report.wer` files up to
/// 256 KiB, newest first. The summary never includes complete paths.
#[must_use]
#[cfg_attr(not(windows), allow(dead_code))]
fn newest_wer_in(dirs: &[PathBuf], now: u64) -> Option<String> {
    const MAX_REPORT: u64 = 256 * 1024;
    const MAX_AGE: u64 = 24 * 3600;
    let mut best: Option<(u64, String)> = None;
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(dir) else { continue };
        for entry in entries.flatten() {
            let path = entry.path().join("Report.wer");
            let Ok(meta) = std::fs::metadata(&path) else { continue };
            if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_REPORT {
                continue;
            }
            let Some(modified) = meta.modified().ok().and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs()) else {
                continue;
            };
            if now.saturating_sub(modified) > MAX_AGE {
                continue;
            }
            let Ok(bytes) = std::fs::read(&path) else { continue };
            if let Some(summary) = wer_text(&decode_report(&bytes)) {
                if best.as_ref().is_none_or(|(at, _)| modified > *at) {
                    best = Some((modified, summary));
                }
            }
        }
    }
    best.map(|(_, summary)| summary)
}

/// `Report.wer` is usually UTF-16 LE with a BOM, sometimes UTF-8; decode either without failing.
#[cfg_attr(not(windows), allow(dead_code))]
fn decode_report(bytes: &[u8]) -> String {
    if let Some(rest) = bytes.strip_prefix(&[0xff, 0xfe]) {
        let units: Vec<u16> = rest.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        return String::from_utf16_lossy(&units);
    }
    if let Some(rest) = bytes.strip_prefix(&[0xfe, 0xff]) {
        let units: Vec<u16> = rest.chunks_exact(2).map(|c| u16::from_be_bytes([c[0], c[1]])).collect();
        return String::from_utf16_lossy(&units);
    }
    String::from_utf8_lossy(bytes).into_owned()
}

/// A bounded, printable field for the WER summary: letters, digits and a few safe punctuation
/// marks only. No paths, control characters or arbitrary prose leave the PC.
#[cfg_attr(not(windows), allow(dead_code))]
fn wer_value(value: &str, max: usize) -> String {
    value
        .trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, ' ' | '.' | '_' | '-' | '+' | '(' | ')'))
        .take(max)
        .collect::<String>()
        .trim()
        .to_owned()
}

/// A `Report.wer`'s summary if it is about the game: event type, application name and version,
/// fault module name and version, exception code and offset, all from the `Sig` fields only.
/// `None` for another program, a non-WER report or one with no game application name.
#[must_use]
#[cfg_attr(not(windows), allow(dead_code))]
fn wer_text(text: &str) -> Option<String> {
    const WANTED: [&str; 6] = [
        "application name",
        "application version",
        "fault module name",
        "fault module version",
        "exception code",
        "exception offset",
    ];
    let mut event = String::new();
    let mut names: HashMap<String, String> = HashMap::new();
    let mut values: HashMap<String, String> = HashMap::new();
    for line in text.lines() {
        let Some((key, value)) = line.trim_end_matches('\r').split_once('=') else { continue };
        let key = key.trim();
        let value = value.trim();
        if key.eq_ignore_ascii_case("EventType") {
            event = wer_value(value, 24);
            continue;
        }
        let Some(rest) = key.strip_prefix("Sig[").and_then(|k| k.split_once("].")) else {
            continue;
        };
        let (slot, field) = rest;
        if field.eq_ignore_ascii_case("Name") {
            names.insert(slot.to_owned(), value.to_ascii_lowercase());
        } else if field.eq_ignore_ascii_case("Value") {
            if let Some(name) = names.get(slot) {
                if WANTED.contains(&name.as_str()) {
                    values.insert(name.clone(), value.to_owned());
                }
            }
        }
    }
    if event.is_empty() {
        return None;
    }
    let get = |name: &str| values.get(name).map(String::as_str);
    let base = |value: &str| value.rsplit(['\\', '/']).next().unwrap_or(value).trim().to_owned();
    let app = wer_value(&base(get("application name")?), 80);
    if !app.to_ascii_lowercase().starts_with("future soldier") {
        return None;
    }
    let mut parts = vec![format!("{event} {app}")];
    if let Some(version) = get("application version").map(|v| wer_value(&base(v), 40)).filter(|v| !v.is_empty()) {
        parts[0].push(' ');
        parts[0].push_str(&version);
    }
    if let Some(module) = get("fault module name").map(|v| wer_value(&base(v), 80)).filter(|v| !v.is_empty()) {
        let mut item = format!("module {module}");
        if let Some(version) = get("fault module version").map(|v| wer_value(&base(v), 40)).filter(|v| !v.is_empty()) {
            item.push(' ');
            item.push_str(&version);
        }
        parts.push(item);
    }
    if let Some(code) = get("exception code").map(|v| wer_value(v, 40)).filter(|v| !v.is_empty()) {
        let mut item = format!("exception {code}");
        if let Some(offset) = get("exception offset").map(|v| wer_value(v, 40)).filter(|v| !v.is_empty()) {
            item.push_str(" at ");
            item.push_str(&offset);
        }
        parts.push(item);
    }
    Some(parts.join("; ").chars().take(240).collect())
}

#[cfg_attr(not(windows), allow(dead_code))]
fn now_secs() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Basenames (no paths) of the current game process's loaded non-Windows/non-game modules, plus
/// any loaded `.asi` modules wherever they live. Windows only; `None` off Windows or if the
/// module snapshot fails. Sorted, de-duplicated, separated by `, ` and bounded for a header.
#[cfg(windows)]
#[must_use]
pub fn loaded_mods(game_dir: &Path) -> Option<String> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Diagnostics::ToolHelp::CreateToolhelp32Snapshot;
    use windows_sys::Win32::System::Diagnostics::ToolHelp::Module32FirstW;
    use windows_sys::Win32::System::Diagnostics::ToolHelp::Module32NextW;
    use windows_sys::Win32::System::Diagnostics::ToolHelp::MODULEENTRY32W;
    use windows_sys::Win32::System::Diagnostics::ToolHelp::TH32CS_SNAPMODULE;

    let windir = std::env::var_os("WINDIR").or_else(|| std::env::var_os("SystemRoot")).map(PathBuf::from);
    // SAFETY: a snapshot of this process's modules, walked with a structure of the size it says,
    // and the handle is closed before returning.
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPMODULE, std::process::id());
        if snapshot.is_null() || snapshot as isize == -1 {
            return None;
        }
        let mut entry: MODULEENTRY32W = std::mem::zeroed();
        entry.dwSize = u32::try_from(std::mem::size_of::<MODULEENTRY32W>()).unwrap_or(0);
        let mut modules = Vec::new();
        let mut more = Module32FirstW(snapshot, &raw mut entry) != 0;
        while more {
            modules.push((wide_text(&entry.szModule), wide_text(&entry.szExePath)));
            more = Module32NextW(snapshot, &raw mut entry) != 0;
        }
        CloseHandle(snapshot);
        pick_mods(&modules, game_dir, windir.as_deref())
    }
}

#[cfg(not(windows))]
#[must_use]
pub fn loaded_mods(_game_dir: &Path) -> Option<String> {
    None
}

/// Keeps module basenames that are useful for spotting third-party code: every loaded `.asi`,
/// and every `.dll` outside the game and Windows folders. Names only; no paths.
#[must_use]
#[cfg_attr(not(windows), allow(dead_code))]
fn pick_mods(modules: &[(String, String)], game_dir: &Path, windir: Option<&Path>) -> Option<String> {
    fn norm(path: &str) -> String {
        path.replace('/', "\\").trim_end_matches('\\').to_ascii_lowercase()
    }
    fn under(path: &str, dir: &str) -> bool {
        !dir.is_empty() && (path == dir || path.strip_prefix(dir).is_some_and(|rest| rest.starts_with('\\')))
    }
    let game = norm(&game_dir.to_string_lossy());
    let windows = windir.map(|dir| norm(&dir.to_string_lossy()));
    let mut names: Vec<String> = Vec::new();
    for (name, path) in modules {
        let base = name.rsplit(['\\', '/']).next().unwrap_or(name).trim();
        if base.is_empty() || base.chars().any(|c| c.is_control() || matches!(c, '\\' | '/' | ',' | ';')) {
            continue;
        }
        let lower = base.to_ascii_lowercase();
        let asi = lower.ends_with(".asi");
        if !asi && !lower.ends_with(".dll") {
            continue;
        }
        let full = norm(path);
        let in_game = under(&full, &game);
        let in_windows = windows.as_deref().is_some_and(|w| under(&full, w));
        if asi || (!in_game && !in_windows) {
            names.push(base.to_owned());
        }
    }
    names.sort_by_key(|n| n.to_ascii_lowercase());
    names.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
    if names.is_empty() {
        return None;
    }
    let mut out = names.join(", ");
    if out.chars().count() > 480 {
        out = format!("{}...", out.chars().take(477).collect::<String>());
    }
    Some(out)
}

#[cfg(windows)]
fn wide_text(buf: &[u16]) -> String {
    let len = buf.iter().position(|c| *c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_11_is_known_by_its_build() {
        assert_eq!(
            describe(Some("Windows 10 Pro"), Some("23H2"), Some("22631")).as_deref(),
            Some("Windows 11 Pro 23H2 (build 22631)")
        );
        assert_eq!(
            describe(Some("Windows 10 Home"), Some("22H2"), Some("19045")).as_deref(),
            Some("Windows 10 Home 22H2 (build 19045)")
        );
        assert_eq!(describe(Some("Windows 7 Ultimate"), None, Some("7601")).as_deref(), Some("Windows 7 Ultimate (build 7601)"));
        assert_eq!(describe(None, None, None), None);
    }

    #[test]
    fn gpu_text_names_the_adapter_and_driver_once() {
        assert_eq!(
            gpu_text("NVIDIA GeForce RTX 3080", "31.0.15.3623").as_deref(),
            Some("NVIDIA GeForce RTX 3080 (driver 31.0.15.3623)")
        );
        assert_eq!(gpu_text(" AMD Radeon RX 6800\n", "").as_deref(), Some("AMD Radeon RX 6800"));
        assert_eq!(gpu_text(" \u{1b} ", "31.0.15.3623"), None);
    }

    #[test]
    fn a_wer_report_summary_keeps_only_whitelisted_game_fields_and_no_paths() {
        let text = "Version=1\r\nEventType=APPCRASH\r\n\
                    Sig[0].Name=Application Name\r\nSig[0].Value=C:\\Users\\Jo\\Games\\Future Soldier DX11.exe\r\n\
                    Sig[1].Name=Application Version\r\nSig[1].Value=1.0.0.0\r\n\
                    Sig[2].Name=Fault Module Name\r\nSig[2].Value=C:\\Users\\Jo\\Games\\uplay_r1_loader.dll\r\n\
                    Sig[3].Name=Fault Module Version\r\nSig[3].Value=0.2.1.0\r\n\
                    Sig[4].Name=Exception Code\r\nSig[4].Value=c0000005\r\n\
                    Sig[5].Name=Exception Offset\r\nSig[5].Value=0x28f285\r\n\
                    AppPath=C:\\Users\\Jo\\Games\\Future Soldier DX11.exe\r\n";
        let summary = wer_text(text).unwrap();
        assert_eq!(
            summary,
            "APPCRASH Future Soldier DX11.exe 1.0.0.0; module uplay_r1_loader.dll 0.2.1.0; exception c0000005 at 0x28f285"
        );
        assert!(!summary.contains("Users") && !summary.contains('\\') && !summary.contains('/'));
        assert_eq!(wer_text(&text.replace("Future Soldier DX11.exe", "Notepad.exe")), None);
        assert_eq!(wer_text("Version=1\r\nEventType=APPCRASH\r\n"), None);
        // UTF-16 reports decode to the same text.
        let mut utf16 = vec![0xff, 0xfe];
        for unit in text.encode_utf16() {
            utf16.extend_from_slice(&unit.to_le_bytes());
        }
        assert_eq!(wer_text(&decode_report(&utf16)).as_deref(), Some(summary.as_str()));
    }

    #[test]
    fn only_mod_and_external_dll_basenames_are_kept() {
        let modules = vec![
            ("Future Soldier DX11.exe".into(), "C:\\GAMES\\GRFS\\Future Soldier DX11.exe".into()),
            ("uplay_r1_loader.dll".into(), "C:\\GAMES\\GRFS\\uplay_r1_loader.dll".into()),
            ("dinput8.dll".into(), "C:\\GAMES\\GRFS\\dinput8.dll".into()),
            ("GRFS_PvpBots.asi".into(), "C:\\GAMES\\GRFS\\mods\\GRFS_PvpBots.asi".into()),
            ("discord_game_sdk.dll".into(), "C:\\Users\\Jo\\AppData\\Local\\Discord\\discord_game_sdk.dll".into()),
            ("KERNEL32.dll".into(), "C:\\Windows\\System32\\KERNEL32.dll".into()),
            ("ntdll.dll".into(), "C:\\Windows\\System32\\ntdll.dll".into()),
            ("evil, name.asi".into(), "C:\\GAMES\\GRFS\\evil, name.asi".into()),
            ("B.asi".into(), "C:\\GAMES\\GRFS\\B.asi".into()),
            ("A.asi".into(), "C:\\GAMES\\GRFS\\A.asi".into()),
            ("a.asi".into(), "C:\\GAMES\\GRFS\\a.asi".into()),
        ];
        assert_eq!(
            pick_mods(&modules, Path::new("C:\\GAMES\\GRFS"), Some(Path::new("C:\\Windows"))).as_deref(),
            Some("A.asi, B.asi, discord_game_sdk.dll, GRFS_PvpBots.asi")
        );
        assert_eq!(pick_mods(&modules[..2], Path::new("C:\\GAMES\\GRFS"), Some(Path::new("C:\\Windows"))), None);
    }
}
