//! Which build of the game a player runs, for the logs: the exe's size, the version in its
//! version resource, when it was built (its PE header's link time), a short SHA-256, and
//! whether Steam's files are beside it. Copies from different stores may be different builds,
//! and a join between two builds that don't agree would fail inside the game, where nothing
//! else shows it.

use std::path::Path;

use sha2::Digest;
use sha2::Sha256;

/// Steam's files a Steam copy of the game has in its folder.
const STEAM_FILES: [&str; 3] = ["steam_api.dll", "steam_appid.txt", "steam_api64.dll"];

/// The version resource's fixed part starts with this (`VS_FIXEDFILEINFO.dwSignature`).
const FIXED_FILE_INFO: [u8; 4] = 0xFEEF_04BDu32.to_le_bytes();

/// One line about the exe at `path` and the folder it's in, e.g. `Future Soldier DX11.exe:
/// 26214400 bytes, version 1.8.0.0, built 2013-04-22 10:11 UTC, SHA-256 1a2b3c4d5e6f7081; no
/// Steam files beside it`.
///
/// # Errors
/// When the exe can't be read.
pub fn describe(path: &Path) -> std::io::Result<String> {
    let bytes = std::fs::read(path)?;
    let name = path.file_name().map_or_else(|| path.display().to_string(), |n| n.to_string_lossy().into_owned());
    let mut line = format!("{name}: {} bytes", bytes.len());
    if let Some((a, b, c, d)) = file_version(&bytes) {
        line.push_str(&format!(", version {a}.{b}.{c}.{d}"));
    }
    if let Some(secs) = link_time(&bytes) {
        let (y, mo, d, h, mi, _) = crate::runs::utc(u64::from(secs));
        line.push_str(&format!(", built {y}-{mo:02}-{d:02} {h:02}:{mi:02} UTC"));
    }
    let hash = Sha256::digest(&bytes);
    line.push_str(", SHA-256 ");
    for b in &hash[..8] {
        line.push_str(&format!("{b:02x}"));
    }
    let steam: Vec<&str> = path
        .parent()
        .map(|dir| STEAM_FILES.iter().copied().filter(|f| dir.join(f).is_file()).collect())
        .unwrap_or_default();
    if steam.is_empty() {
        line.push_str("; no Steam files beside it");
    } else {
        line.push_str(&format!("; Steam's files beside it: {}", steam.join(", ")));
    }
    Ok(line)
}

/// The PE header's link time (Unix seconds), which differs between builds.
fn link_time(bytes: &[u8]) -> Option<u32> {
    if bytes.get(..2)? != b"MZ" {
        return None;
    }
    let at = u32::from_le_bytes(bytes.get(0x3C..0x40)?.try_into().ok()?) as usize;
    if bytes.get(at..at.checked_add(4)?)? != b"PE\0\0" {
        return None;
    }
    // The COFF header follows the signature: machine (2), sections (2), then the time.
    let time = at.checked_add(8)?;
    Some(u32::from_le_bytes(bytes.get(time..time + 4)?.try_into().ok()?))
}

/// The file version in the exe's version resource (`VS_FIXEDFILEINFO`): found by its signature,
/// which is 4-byte aligned in the resource.
fn file_version(bytes: &[u8]) -> Option<(u16, u16, u16, u16)> {
    let mut from = 0;
    while let Some(i) = bytes.get(from..)?.windows(4).position(|w| w == FIXED_FILE_INFO) {
        let at = from + i;
        // Signature, structure version, then the file version's high and low parts.
        if at % 4 == 0 {
            if let Some(v) = bytes.get(at + 8..at + 16) {
                let ms = u32::from_le_bytes(v[..4].try_into().ok()?);
                let ls = u32::from_le_bytes(v[4..].try_into().ok()?);
                let version = ((ms >> 16) as u16, ms as u16, (ls >> 16) as u16, ls as u16);
                if version != (0, 0, 0, 0) {
                    return Some(version);
                }
            }
        }
        from = at + 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A tiny stand-in for an exe: a DOS header pointing at a PE signature and COFF header,
    /// and a version resource further on.
    fn fake_exe(time: u32, version: Option<(u16, u16, u16, u16)>) -> Vec<u8> {
        let mut b = vec![0u8; 0x200];
        b[..2].copy_from_slice(b"MZ");
        b[0x3C..0x40].copy_from_slice(&0x80u32.to_le_bytes());
        b[0x80..0x84].copy_from_slice(b"PE\0\0");
        b[0x88..0x8C].copy_from_slice(&time.to_le_bytes());
        // An unaligned signature (not the resource) before the real one.
        b[0x101..0x105].copy_from_slice(&FIXED_FILE_INFO);
        if let Some((a, bb, c, d)) = version {
            b[0x140..0x144].copy_from_slice(&FIXED_FILE_INFO);
            let ms = (u32::from(a) << 16) | u32::from(bb);
            let ls = (u32::from(c) << 16) | u32::from(d);
            b[0x148..0x14C].copy_from_slice(&ms.to_le_bytes());
            b[0x14C..0x150].copy_from_slice(&ls.to_le_bytes());
        }
        b
    }

    #[test]
    fn reads_the_link_time_and_the_version() {
        let exe = fake_exe(1_366_625_460, Some((1, 8, 0, 130_422u32 as u16)));
        assert_eq!(link_time(&exe), Some(1_366_625_460));
        assert_eq!(file_version(&exe), Some((1, 8, 0, 130_422u32 as u16)));
        assert_eq!(file_version(&fake_exe(0, None)), None);
        assert_eq!(link_time(b"not an exe"), None);
        assert_eq!(link_time(&[]), None);
    }

    #[test]
    fn the_line_names_the_build_and_steams_files() {
        let dir = std::env::temp_dir().join(format!("crosscom-exe-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("Future Soldier DX11.exe");
        std::fs::write(&exe, fake_exe(1_366_625_460, Some((1, 8, 0, 1)))).unwrap();
        let plain = describe(&exe).unwrap();
        std::fs::write(dir.join("steam_api.dll"), b"x").unwrap();
        let steam = describe(&exe).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            plain.starts_with("Future Soldier DX11.exe: 512 bytes, version 1.8.0.1, built 2013-04-22 10:11 UTC, SHA-256 "),
            "{plain}"
        );
        assert!(plain.ends_with("; no Steam files beside it"), "{plain}");
        assert!(steam.ends_with("; Steam's files beside it: steam_api.dll"), "{steam}");
    }
}
