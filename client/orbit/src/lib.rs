//! `ubiorbitapi_r2_loader.dll`, Cross-Com's stand-in for Ubisoft's Orbit client library.
//!
//! The game gets its sign-in details from Orbit: the account name, password and CD key it sends
//! to the online service. This library gives it the ones in `crosscom.toml`. It also sends the
//! game's lookup of Ubisoft's online config service to the Cross-Com server (`net`), and draws
//! the in-game overlay (`overlay`).
//!
//! Orbit's cloud saves are kept on this PC instead (`crosscom_client_common::saves`).

#[cfg(all(windows, target_arch = "x86"))]
mod crash;
#[cfg(windows)]
mod dll;
#[cfg(any(test, windows))]
mod fov;
#[cfg(any(test, windows))]
mod host_address;
#[cfg(any(test, windows))]
mod host_header;
#[cfg(any(test, windows))]
mod late_signin;
#[cfg(any(test, windows))]
mod lobby;
#[cfg(windows)]
mod lobby_join;
#[cfg(windows)]
mod logs;
#[cfg(windows)]
mod memory;
#[cfg(windows)]
mod net;
#[cfg(all(windows, target_arch = "x86"))]
mod net_trace;
#[cfg(all(windows, target_arch = "x86"))]
mod orbit;
#[cfg(windows)]
mod overlay;
#[cfg(all(windows, target_arch = "x86"))]
mod peer_port;
#[cfg(any(test, windows))]
mod peers;
#[cfg(all(windows, target_arch = "x86"))]
mod punkbuster_state;
#[cfg(windows)]
mod quick_match;
#[cfg(all(windows, target_arch = "x86"))]
mod reason_trace;
#[cfg(any(test, all(windows, target_arch = "x86")))]
mod reason_trace_guard;
#[cfg(all(windows, target_arch = "x86"))]
mod route_dial;
#[cfg(any(test, all(windows, target_arch = "x86")))]
mod route_text;
#[cfg(any(test, windows))]
mod split;
#[cfg(all(windows, target_arch = "x86"))]
mod squad_minimum;
#[cfg(windows)]
mod video;
#[cfg(any(test, windows))]
mod wire;

use std::ffi::CString;
use std::sync::OnceLock;

use crosscom_client_common::Config;

/// The settings, read once when the game loads this library.
#[cfg(windows)]
static CONFIG: OnceLock<Config> = OnceLock::new();

/// The sign-in details, in the forms the game takes them: the password as a wide string, the
/// others as narrow ones, all NUL-terminated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Login {
    pub username: CString,
    pub password: Vec<u16>,
    pub cd_key: CString,
}

/// The longest each sign-in detail may be: the game copies each into an 80-byte buffer.
///
/// The user name and CD key are copied as they are, so it's 79 bytes. The password the game is
/// given as a wide string, which it converts to narrow characters in its own code page as it
/// copies it into its 80 bytes; one too long for those stops the game (the C runtime's checked
/// copy). As ASCII it's one byte per character, so a password is given only when it's ASCII and
/// at most 79 characters; anything else might not fit, and the game wouldn't send it as written
/// anyway.
const MAX_DETAIL: usize = 79;

/// `value` if it fits the game's buffer (see [`MAX_DETAIL`]), else nothing (the server then
/// refuses the sign-in, rather than the game stopping), saying why. Measured in UTF-8: the game
/// copies the password into its own code page, where no character takes more bytes than in
/// UTF-8, so this is never shorter than what it copies (an accented password still works, as it
/// did; a game token is plain ASCII anyway).
fn fitting<'a>(name: &str, value: &'a str) -> &'a str {
    if value.len() > MAX_DETAIL {
        log::error!("The {name} is longer than the game takes ({MAX_DETAIL} bytes): not given to the game");
        ""
    } else {
        value
    }
}

/// Whether a save of `have` bytes can take `more`: within the largest save kept, counted so it
/// can't overflow (a `usize` is 32 bits in the game).
#[cfg_attr(not(all(windows, target_arch = "x86")), allow(dead_code))]
fn save_fits(have: usize, more: u32) -> bool {
    usize::try_from(more)
        .ok()
        .and_then(|more| have.checked_add(more))
        .is_some_and(|total| total <= crosscom_client_common::saves::MAX_SIZE)
}

impl Login {
    /// The CD key goes to the server with this client's release after it (`;client=0.1.4`: the
    /// server refuses clients older than it lets in) and `packs`, the numbers of the DLC packs
    /// installed (`dlc::installed_numbers`), as `;packs=` (searches go by them), or `None` to say
    /// nothing. The server checks no CD keys.
    #[must_use]
    pub fn new(config: &Config, packs: Option<&str>) -> Self {
        let release = format!(";client={}", env!("CROSSCOM_RELEASE"));
        let packs = packs.map(|p| format!(";packs={p}")).unwrap_or_default();
        // Too long for the game's buffer: the release alone (the server then takes it the player
        // has every pack, as before), or the CD key alone.
        let cd_key = [format!("{}{release}{packs}", config.cd_key), format!("{}{release}", config.cd_key)]
            .into_iter()
            .find(|with| with.len() <= MAX_DETAIL)
            .unwrap_or_else(|| config.cd_key.clone());
        // The settings are checked for NULs (and their lengths) when they're read, so these can't
        // fail; the lengths are checked again here, as the game's buffers are what count.
        Self {
            username: CString::new(fitting("user name", &config.username)).unwrap_or_default(),
            password: fitting("password", &config.password).encode_utf16().chain(std::iter::once(0)).collect(),
            cd_key: CString::new(fitting("CD key", &cd_key)).unwrap_or_default(),
        }
    }
}

#[cfg(windows)]
fn config() -> &'static Config {
    CONFIG.get_or_init(Config::default)
}

/// Starts this run's log, reads the settings; called once, when the game loads the library.
#[cfg(windows)]
fn start() {
    use crosscom_client_common::game_dir;
    use crosscom_client_common::logging;
    use crosscom_client_common::runs;

    let Some(dir) = game_dir() else {
        return;
    };
    // The last run's log moves aside before this run's opens (unless it's this launch's: the game
    // starts itself again a moment after it's started). Only this library writes the log
    // (uplay_r1_loader.dll doesn't), so nothing else has it open.
    let rotated = runs::rotate_at_start(&dir);
    let again = matches!(rotated, Ok(runs::Start::Again));
    let loaded = Config::load(&dir);
    // The log starts with the server and account this run plays with: it's only sent there. The
    // game starting itself again carries on in the log, which says so already.
    let begun = match loaded.as_ref().ok().and_then(|c| c.server.as_deref().map(|s| (s, c.username.as_str()))) {
        Some((server, account)) if !again => runs::begin(&dir, server, account),
        _ => Ok(()),
    };
    let level = loaded.as_ref().ok().and_then(|c| c.log_level.clone());
    logging::init(&dir, "orbit", level.as_deref());
    if let Some(mods) = crosscom_client_common::system::loaded_mods(&dir) {
        log::info!("Loaded third-party modules: {mods}");
    }
    let exe = std::env::current_exe()
        .ok()
        .and_then(|e| e.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_default();
    if again {
        // The first process loaded this library a moment ago and wrote the run's start.
        log::info!("The game started itself again (process {}): Cross-Com loaded in {exe} once more", std::process::id());
    } else {
        log::info!("Cross-Com {} loaded in {exe} from {}", env!("CROSSCOM_RELEASE"), dir.display());
        if let Some(os) = crosscom_client_common::system::os_version() {
            log::info!("{os}");
        }
    }
    // Which build of the game this is (copies from different stores may differ): read and hashed
    // on a thread of its own, not to hold the game up. In each process: the first often starts
    // the game again and ends before the hash is done.
    if let Ok(path) = std::env::current_exe() {
        std::thread::spawn(move || match crosscom_client_common::exe::describe(&path) {
            Ok(line) => log::info!("The game's exe: {line}"),
            Err(e) => log::warn!("Couldn't read the game's exe ({}): {e}", path.display()),
        });
    }
    match rotated {
        Ok(runs::Start::New(Some(last))) => log::info!("The last run's log is {}", last.display()),
        Ok(_) => {}
        Err(e) => log::warn!("Couldn't move the last run's log aside: {e}"),
    }
    if let Err(e) = begun {
        log::warn!("Couldn't note this run's server in its log (it won't be sent): {e}");
    }
    match loaded {
        Ok(config) => {
            if config.server.is_none() {
                log::warn!("No server in {}: the game will look for Ubisoft's servers", crosscom_client_common::config::FILE_NAME);
            }
            let _ = CONFIG.set(config);
        }
        Err(e) => log::error!("{e}"),
    }
    #[cfg(target_arch = "x86")]
    crash::install();
    net::install();
    host_address::install(
        CONFIG.get().and_then(|c| c.server.as_deref()).filter(|s| !s.trim().is_empty()),
        CONFIG.get().and_then(|c| c.peer_address),
    );
    #[cfg(target_arch = "x86")]
    if let Some(server) = CONFIG.get().and_then(|c| c.server.as_deref()).filter(|s| !s.trim().is_empty()) {
        host_header::install(server);
    }
    #[cfg(target_arch = "x86")]
    late_signin::install();
    lobby_join::install();
    #[cfg(target_arch = "x86")]
    net_trace::install();
    if CONFIG.get().is_some_and(|c| c.skip_intro_videos) {
        video::install();
    }
    #[cfg(target_arch = "x86")]
    {
        let players = CONFIG.get().and_then(|c| c.quick_match_min_players);
        let punkbuster_off = CONFIG.get().is_some_and(|c| c.punkbuster_off);
        squad_minimum::install(players, punkbuster_off);
    }
    if let Some(players) = CONFIG.get().and_then(|c| c.quick_match_min_players) {
        quick_match::install(players);
    }
    peers::install(CONFIG.get().and_then(|c| c.server.clone()).filter(|s| !s.trim().is_empty()));
    #[cfg(all(windows, target_arch = "x86"))]
    route_dial::install();
    logs::start(dir, config());
    overlay::start(config());
    fov::install(config());
    // The router's forward for the game's peer-to-peer port, on a thread of its own.
    if let Some(config) = CONFIG.get().filter(|c| c.port_forwarding) {
        if let Some(server) = config.server.clone().filter(|s| crosscom_client_net::keep::wanted(s)) {
            let token = Some(config.password.clone()).filter(|p| crosscom_client_common::config::is_game_token(p));
            crosscom_client_net::keep::spawn(server, config.username.clone(), token, game_dir());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn login_strings_are_nul_terminated() {
        let config = Config {
            username: "Kozak".into(),
            password: "p4ssword!".into(),
            cd_key: "AAAA-BBBB".into(),
            ..Config::default()
        };
        let login = Login::new(&config, None);
        assert_eq!(login.username.as_bytes_with_nul(), b"Kozak\0");
        assert_eq!(login.cd_key.as_bytes_with_nul(), format!("AAAA-BBBB;client={}\0", env!("CROSSCOM_RELEASE")).as_bytes());
        assert_eq!(String::from_utf16(&login.password[..login.password.len() - 1]).unwrap(), "p4ssword!");
        assert_eq!(login.password.last(), Some(&0));
    }

    #[test]
    fn nothing_longer_than_the_games_buffers_is_given() {
        let config = |password: &str, username: &str| Config {
            username: username.into(),
            password: password.into(),
            ..Config::default()
        };
        let longest = "p".repeat(MAX_DETAIL);
        assert_eq!(Login::new(&config(&longest, "Kozak"), None).password.len(), MAX_DETAIL + 1, "79 and the NUL");
        assert_eq!(Login::new(&config(&"p".repeat(MAX_DETAIL + 1), "Kozak"), None).password, vec![0]);
        // Not ASCII: within the bytes, it's given (the game copies it into its code page).
        assert_ne!(Login::new(&config("pässword", "Kozak"), None).password, vec![0]);
        assert_eq!(Login::new(&config(&"ä".repeat(40), "Kozak"), None).password, vec![0], "80 bytes in UTF-8");
        assert_eq!(Login::new(&config("x", &"u".repeat(MAX_DETAIL + 1)), None).username.as_bytes(), b"");
        assert_eq!(Login::new(&config("x", &"u".repeat(MAX_DETAIL)), None).username.as_bytes().len(), MAX_DETAIL);
    }

    #[test]
    fn a_save_cant_overflow_its_size() {
        use crosscom_client_common::saves::MAX_SIZE;
        assert!(save_fits(0, 1024));
        assert!(save_fits(MAX_SIZE - 10, 10));
        assert!(!save_fits(MAX_SIZE - 10, 11));
        assert!(!save_fits(usize::MAX - 5, 10), "wraps on 32 bits");
        assert!(!save_fits(MAX_SIZE, u32::MAX));
    }

    #[test]
    fn empty_settings_give_empty_strings() {
        let login = Login::new(&Config::default(), None);
        assert_eq!(login.username.as_bytes_with_nul(), b"\0");
        assert_eq!(login.password, vec![0]);
    }

    #[test]
    fn the_dlc_packs_go_after_the_cd_key() {
        let config = Config {
            cd_key: "AAAA-BBBB".into(),
            ..Config::default()
        };
        let release = env!("CROSSCOM_RELEASE");
        let key = |config: &Config, packs| Login::new(config, packs).cd_key.into_string().unwrap();
        assert_eq!(key(&config, Some("13")), format!("AAAA-BBBB;client={release};packs=13"));
        assert_eq!(key(&config, Some("")), format!("AAAA-BBBB;client={release};packs="));
        assert_eq!(key(&config, None), format!("AAAA-BBBB;client={release}"));
        let long = Config {
            cd_key: "K".repeat(60),
            ..Config::default()
        };
        assert_eq!(key(&long, Some("123")), format!("{};client={release}", "K".repeat(60)), "the release before the packs");
        let longer = Config {
            cd_key: "K".repeat(75),
            ..Config::default()
        };
        assert_eq!(key(&longer, Some("123")), "K".repeat(75), "never past the game's buffer");
        assert!(
            Login::new(
                &Config {
                    cd_key: "K".repeat(69),
                    ..Config::default()
                },
                Some("123")
            )
            .cd_key
            .as_bytes()
            .len()
                <= MAX_DETAIL
        );
    }
}
