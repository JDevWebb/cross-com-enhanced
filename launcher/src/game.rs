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
                found.push(PathBuf::from(crate::firewall::windows_path(&dir)));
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

/// The game's own DLLs, as its release ships them: their SHA-256. (Any edition's are known by
/// their signature too: see [`maker`].)
const GAMES_OWN: [(&str, &str); 2] = [
    ("ubiorbitapi_r2_loader.dll", "bb6ca200ffb7c895746505c5aadbb374e4340b81f7d21be11f4df2bd94cddb15"),
    ("uplay_r1_loader.dll", "75c37f0fdc4870bbe7ee1f594baebd7c61331f0854b9bea3bf035ccad54799d8"),
];

fn sha256(bytes: &[u8]) -> String {
    ring::digest::digest(&ring::digest::SHA256, bytes).as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

/// Who made one of the game's two loader DLLs, by what's in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Maker {
    /// Cross-Com's: this launcher's, or any version's (they say so).
    Ours,
    /// The game's own: Ubisoft's, which they sign (any edition: Ubisoft Connect's, Steam's), or
    /// as the release ships them.
    Games,
    /// Something else: another online service's, with the domain it names, if it names one
    /// beyond those every DLL may (Ubisoft's own, certificate authorities', build paths').
    Other(Option<String>),
}

/// Who made `bytes`, a loader DLL.
#[must_use]
pub fn maker(bytes: &[u8], client: &[File]) -> Maker {
    if client.iter().any(|(_, b)| *b == bytes) || memchr::memmem::find(bytes, b"Cross-Com").is_some() {
        Maker::Ours
    } else if GAMES_OWN.iter().any(|(_, hash)| *hash == sha256(bytes)) || signed_by(bytes, b"Ubisoft Entertainment") {
        Maker::Games
    } else {
        Maker::Other(service_domain(bytes))
    }
}

/// Whether a PE file carries a code signature naming `signer` (its certificate's subject). The
/// signature's presence and signer only: telling files apart, not proving who made them, which
/// Windows' own check does (and isn't there under Wine).
fn signed_by(pe: &[u8], signer: &[u8]) -> bool {
    let u16_at = |at: usize| pe.get(at..at + 2).map(|b| u16::from_le_bytes([b[0], b[1]]));
    let u32_at = |at: usize| pe.get(at..at + 4).and_then(|b| usize::try_from(u32::from_le_bytes([b[0], b[1], b[2], b[3]])).ok());
    let signature = || -> Option<&[u8]> {
        let header = u32_at(0x3c)?;
        if pe.get(header..header + 4)? != b"PE\0\0" {
            return None;
        }
        let optional = header + 24;
        // The data directories, after PE32's or PE32+'s fields; the fifth is the signature's,
        // as a file offset and size.
        let directories = optional + if u16_at(optional)? == 0x20b { 112 } else { 96 };
        let (at, len) = (u32_at(directories + 4 * 8)?, u32_at(directories + 4 * 8 + 4)?);
        pe.get(at..at.checked_add(len)?).filter(|s| !s.is_empty())
    };
    signature().is_some_and(|s| memchr::memmem::find(s, signer).is_some())
}

/// Domains any loader DLL may name, which say nothing of the service it's for: Ubisoft's own (the
/// game's services, which a replacement redirects), certificate authorities' (in signatures) and
/// those in a build's source paths.
const NOT_A_SERVICE: [&str; 21] = [
    "ubi.com",
    "ubisoft.com",
    "uplay.com",
    "ubisoftconnect.com",
    "crates.io",
    "github.com",
    "rust-lang.org",
    "globalsign.com",
    "globalsign.net",
    "symantec.com",
    "symcb.com",
    "symcd.com",
    "thawte.com",
    "verisign.com",
    "digicert.com",
    "microsoft.com",
    "sectigo.com",
    "usertrust.com",
    "comodoca.com",
    "letsencrypt.org",
    "w3.org",
];

/// Top-level domains a service's host is likely under (a name ending otherwise, `config.rs` or
/// `kernel32.dll`, isn't taken for one).
const SERVICE_TLDS: [&str; 40] = [
    "com", "net", "org", "io", "gg", "dev", "app", "xyz", "eu", "ru", "de", "uk", "co", "me", "online", "cc", "tv", "info", "biz", "fr", "nl", "pl", "us", "ca", "au", "nz", "se",
    "no", "fi", "es", "it", "ch", "at", "be", "cz", "pro", "club", "site", "games", "fun",
];

/// The service a DLL names: the first domain in it that isn't one of [`NOT_A_SERVICE`], as its
/// registered name (`example.net`: strings in a DLL run into each other, so a host's first
/// labels can't be told from what comes before them); else the first public IPv4 address.
fn service_domain(bytes: &[u8]) -> Option<String> {
    let mut address = None;
    for token in bytes.split(|b| !(b.is_ascii_alphanumeric() || *b == b'.' || *b == b'-')).filter(|t| t.len() >= 4) {
        let Ok(text) = std::str::from_utf8(token) else { continue };
        let text = text.trim_matches(|c| c == '.' || c == '-').to_ascii_lowercase();
        let labels: Vec<&str> = text.split('.').collect();
        if labels.len() == 4 && labels.iter().all(|l| !l.is_empty() && l.bytes().all(|b| b.is_ascii_digit())) {
            if address.is_none() {
                address = public_ipv4(&labels);
            }
            continue;
        }
        let (Some(tld), true) = (labels.last(), labels.len() >= 2) else { continue };
        if !SERVICE_TLDS.contains(tld) || labels.iter().any(|l| l.is_empty() || l.starts_with('-') || l.ends_with('-')) {
            continue;
        }
        // co.uk, com.au and the like keep a third label.
        let keep = if labels.len() >= 3 && matches!(labels[labels.len() - 2], "co" | "com" | "net" | "org") {
            3
        } else {
            2
        };
        let domain = labels[labels.len() - keep..].join(".");
        if !NOT_A_SERVICE.contains(&domain.as_str()) && !labels[labels.len() - keep].bytes().all(|b| b.is_ascii_digit()) {
            return Some(domain);
        }
    }
    address
}

/// `labels` as an IPv4 address if it's a public one (not a version number such as 1.0.0.0, nor
/// a private, loopback or reserved address).
fn public_ipv4(labels: &[&str]) -> Option<String> {
    let o: Vec<u8> = labels.iter().map(|l| l.parse().ok()).collect::<Option<_>>()?;
    let private =
        o[0] == 0 || o[0] == 10 || o[0] == 127 || o[0] >= 224 || (o[0] == 172 && (16..32).contains(&o[1])) || (o[0] == 192 && o[1] == 168) || (o[0] == 169 && o[1] == 254);
    (!private && o.iter().any(|&x| x >= 10)).then(|| labels.join("."))
}

/// Another online service the game was set up for before Cross-Com.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OtherService {
    /// The domain its DLLs name, if they name one.
    pub domain: Option<String>,
}

/// Whether the game was set up for another online service before Cross-Com: the DLLs it had
/// before Cross-Com's (kept as `.orig`), or has now when Cross-Com's aren't in, are neither the
/// game's own nor Cross-Com's (see [`maker`]).
#[must_use]
pub fn other_service(game: &Path, client: &[File]) -> Option<OtherService> {
    let mut found = None;
    for dll in CLIENT_DLLS {
        let kept = original(game, dll);
        let Ok(bytes) = std::fs::read(if kept.is_file() { kept } else { game.join(dll) }) else {
            continue;
        };
        if let Maker::Other(domain) = maker(&bytes, client) {
            let other = found.get_or_insert(OtherService { domain: None });
            other.domain = other.domain.take().or(domain);
        }
    }
    found
}

/// Puts the other online service's DLLs (see [`other_service`]) back in place of Cross-Com's, so
/// the game plays there for now; Play puts Cross-Com's back (keeping these again). Whether it did.
pub fn use_other_service(game: &Path, client: &[File]) -> Result<bool, String> {
    if other_service(game, client).is_none() || !CLIENT_DLLS.iter().all(|d| original(game, d).is_file()) {
        return Ok(false);
    }
    restore(game).map(|()| true)
}

/// The DLLs the game had before Cross-Com's, when they're kept: put back by [`step_aside`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kept {
    /// Another online service's (see [`other_service`]).
    OtherService,
    /// The game's own: a service that plays with them (its own launcher, a redirect) works again.
    GamesOwn,
}

/// Takes Cross-Com's client out of `game` for now, putting back the DLLs kept from before it
/// (another service's, or the game's own), so the game plays the way it did before Cross-Com: to
/// bring progress over from another server. Play puts Cross-Com's back (keeping these again).
/// What was put back; `None` when nothing is kept (Cross-Com's client stays).
pub fn step_aside(game: &Path, client: &[File]) -> Result<Option<Kept>, String> {
    if !CLIENT_DLLS.iter().all(|d| original(game, d).is_file()) {
        return Ok(None);
    }
    // Only when what's kept isn't Cross-Com's own (an old install kept over the originals).
    let makers: Vec<Maker> = CLIENT_DLLS
        .iter()
        .filter_map(|d| std::fs::read(original(game, d)).ok().map(|b| maker(&b, client)))
        .collect();
    if makers.len() != CLIENT_DLLS.len() || makers.contains(&Maker::Ours) {
        return Ok(None);
    }
    let kept = if makers.iter().any(|m| matches!(m, Maker::Other(_))) {
        Kept::OtherService
    } else {
        Kept::GamesOwn
    };
    restore(game)?;
    let note = "Cross-Com's client is out of the game for now, to bring progress over from another server. \
                The Cross-Com launcher's Play puts it back.\n";
    std::fs::write(game.join(ASIDE_MARKER), note).map_err(|e| format!("couldn't note that Cross-Com's client is out for now: {e}"))?;
    Ok(Some(kept))
}

/// Left in the game's folder while Cross-Com's client is stepped aside ([`step_aside`]): the
/// game is still set up for Cross-Com, and Play puts the client back ([`install`] takes it away).
pub const ASIDE_MARKER: &str = "crosscom-client-aside.txt";

/// Whether Cross-Com's client is stepped aside in `game` for now (see [`step_aside`]).
#[must_use]
pub fn stepped_aside(game: &Path) -> bool {
    game.join(ASIDE_MARKER).is_file()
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
    let _ = std::fs::remove_file(game.join(ASIDE_MARKER));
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
        let dir = game();
        let ours: Vec<File> = vec![(CLIENT_DLLS[0], b"ours"), (CLIENT_DLLS[1], b"ours")];
        assert!(other_service(dir.path(), &ours).is_some(), "unknown DLLs");
        assert_eq!(use_other_service(dir.path(), &ours), Ok(false), "nothing kept to put back");
        install(dir.path(), &ours).unwrap();
        assert!(other_service(dir.path(), &ours).is_some(), "kept as the originals");
        assert_eq!(use_other_service(dir.path(), &ours), Ok(true));
        assert_eq!(std::fs::read(dir.path().join(CLIENT_DLLS[0])).unwrap(), b"ubisoft");
        assert_eq!(installed(dir.path(), &ours), Installed::No, "Play installs Cross-Com's again");

        // Stepping aside: the game's own DLLs kept (a Steam copy, a service that redirects the
        // game) are put back too; another service's are said as such; Cross-Com's never.
        let steam = game();
        let own = pe(Some(b"..Ubisoft Entertainment.."), b"loader");
        for dll in CLIENT_DLLS {
            std::fs::write(steam.path().join(dll), &own).unwrap();
        }
        assert_eq!(step_aside(steam.path(), &ours), Ok(None), "nothing kept yet");
        install(steam.path(), &ours).unwrap();
        assert_eq!(step_aside(steam.path(), &ours), Ok(Some(Kept::GamesOwn)));
        assert_eq!(std::fs::read(steam.path().join(CLIENT_DLLS[0])).unwrap(), own, "the game's own back");
        assert_eq!(installed(steam.path(), &ours), Installed::No);
        assert!(stepped_aside(steam.path()), "noted: still set up for Cross-Com");
        install(steam.path(), &ours).unwrap();
        assert!(!stepped_aside(steam.path()), "back in");
        assert_eq!(installed(steam.path(), &ours), Installed::Yes);
        assert_eq!(std::fs::read(steam.path().join(format!("{}{ORIGINAL_SUFFIX}", CLIENT_DLLS[0]))).unwrap(), own, "kept again");
        install(dir.path(), &ours).unwrap();
        assert_eq!(step_aside(dir.path(), &ours), Ok(Some(Kept::OtherService)));
        let kept_ours = game();
        install(kept_ours.path(), &ours).unwrap();
        for dll in CLIENT_DLLS {
            std::fs::write(kept_ours.path().join(format!("{dll}{ORIGINAL_SUFFIX}")), b"..Cross-Com..").unwrap();
        }
        assert_eq!(step_aside(kept_ours.path(), &ours), Ok(None), "Cross-Com's own kept: left as is");

        // An older Cross-Com client, by its name in it.
        std::fs::write(dir.path().join(CLIENT_DLLS[0]), b"..Cross-Com..").unwrap();
        std::fs::write(dir.path().join(CLIENT_DLLS[1]), b"..Cross-Com..").unwrap();
        assert_eq!(other_service(dir.path(), &ours), None);
    }

    /// A PE file's bones: the header's offset, `PE\0\0`, a PE32 optional header, and a signature
    /// (when given) where its data directory says.
    fn pe(signature: Option<&[u8]>, rest: &[u8]) -> Vec<u8> {
        let mut pe = vec![0u8; 0x200];
        pe[0..2].copy_from_slice(b"MZ");
        pe[0x3c..0x40].copy_from_slice(&0x80u32.to_le_bytes());
        pe[0x80..0x84].copy_from_slice(b"PE\0\0");
        pe[0x98..0x9a].copy_from_slice(&0x10bu16.to_le_bytes());
        pe.extend_from_slice(rest);
        if let Some(signature) = signature {
            let at = u32::try_from(pe.len()).unwrap();
            let directory = 0x98 + 96 + 4 * 8;
            pe[directory..directory + 4].copy_from_slice(&at.to_le_bytes());
            pe[directory + 4..directory + 8].copy_from_slice(&u32::try_from(signature.len()).unwrap().to_le_bytes());
            pe.extend_from_slice(signature);
        }
        pe
    }

    #[test]
    fn knows_the_games_own_dlls_by_their_signature_in_any_edition() {
        let ours: Vec<File> = vec![(CLIENT_DLLS[0], b"ours")];
        let signed = pe(Some(b"..0..Ubisoft Entertainment SA1..http://crl.globalsign.net/root.crl"), b"uplay_r1.dll");
        assert_eq!(maker(&signed, &ours), Maker::Games);
        // Its name outside the signature, or another signer's, isn't it.
        assert_eq!(maker(&pe(None, b"Ubisoft Entertainment SA"), &ours), Maker::Other(None));
        assert_eq!(maker(&pe(Some(b"Someone Else Ltd"), b""), &ours), Maker::Other(None));
        assert_eq!(maker(b"not a PE file", &ours), Maker::Other(None));
        assert_eq!(maker(&pe(None, b"..Cross-Com 0.1.2.."), &ours), Maker::Ours);
        assert_eq!(maker(b"ours", &ours), Maker::Ours);
    }

    #[test]
    fn another_services_dlls_say_where_they_go() {
        let ours: Vec<File> = vec![(CLIENT_DLLS[0], b"ours")];
        let other = |text: &[u8]| maker(&pe(None, text), &ours);
        // Strings run into each other: the registered domain is what's sure.
        assert_eq!(
            other(b"\0loader::configconf.play-example.net\0\0onlineconfigservice.ubi.com\0index.crates.io\0"),
            Maker::Other(Some("play-example.net".into()))
        );
        assert_eq!(other(b"https://api.example.co.uk/v1"), Maker::Other(Some("example.co.uk".into())));
        // Only what any DLL names: the game's own services, build paths, file names.
        assert_eq!(
            other(b"onlineconfigservice.ubi.com\0index.crates.io\0src/config.rs\0kernel32.dll\0github.com/x/y"),
            Maker::Other(None)
        );
        // An address, when there's no name; never a version number or a private address.
        assert_eq!(other(b"connect 203.0.113.7:21030"), Maker::Other(Some("203.0.113.7".into())));
        assert_eq!(other(b"version 1.0.0.0 at 192.168.1.20 or 127.0.0.1"), Maker::Other(None));
    }

    #[test]
    fn says_the_other_services_domain_from_either_dll() {
        let game = game();
        std::fs::write(game.path().join(CLIENT_DLLS[0]), pe(None, b"no host here")).unwrap();
        std::fs::write(game.path().join(CLIENT_DLLS[1]), pe(None, b"conf.play-example.net")).unwrap();
        let ours: Vec<File> = vec![(CLIENT_DLLS[0], b"ours"), (CLIENT_DLLS[1], b"ours")];
        assert_eq!(
            other_service(game.path(), &ours),
            Some(OtherService {
                domain: Some("play-example.net".into())
            })
        );
        let signed = pe(Some(b"Ubisoft Entertainment SA"), b"");
        for dll in CLIENT_DLLS {
            std::fs::write(game.path().join(dll), &signed).unwrap();
        }
        assert_eq!(other_service(game.path(), &ours), None, "the game's own, in any edition");
    }

    /// The DLLs in `CROSSCOM_CHECK_DLLS` (a folder of them, kept outside the repository), as
    /// `maker` tells them: `cargo test -p crosscom-launcher -- --ignored --nocapture
    /// tells_real_dlls`.
    #[test]
    #[ignore = "needs CROSSCOM_CHECK_DLLS: a folder of loader DLLs to tell apart"]
    fn tells_real_dlls() {
        let dir = std::env::var_os("CROSSCOM_CHECK_DLLS").expect("CROSSCOM_CHECK_DLLS");
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            if let Ok(bytes) = std::fs::read(entry.path()) {
                println!("{}: {:?}", entry.path().display(), maker(&bytes, &[]));
            }
        }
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
