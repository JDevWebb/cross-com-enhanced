//! The client's settings: `crosscom.toml`, next to the game's exe.
//!
//! The launcher writes it; players can edit it by hand. Both client DLLs read it.

use std::fmt;
use std::path::Path;

use serde::Deserialize;
use serde::Serialize;

/// The settings file's name, in the game's folder.
pub const FILE_NAME: &str = "crosscom.toml";

/// The host the game asks for its online configuration. Its lookups are sent to the Cross-Com server.
pub const ONLINE_CONFIG_HOST: &str = "onlineconfigservice.ubi.com";

/// The longest username, password or CD key the game accepts: it copies each into an 80-byte buffer
/// with its terminating NUL, and a longer one stops the game.
pub const MAX_LOGIN_FIELD_LEN: usize = 79;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// The Cross-Com server, a host name or an address. Without it the game talks to Ubisoft's
    /// (long gone) servers.
    pub server: Option<String>,
    /// The server's own HTTPS certificate, by its fingerprint (SHA-256, in hex), for a server
    /// hosted from a player's launcher (its host's join code gives it): HTTPS to the server then
    /// takes this certificate alone (see `http::pin`).
    pub server_certificate: Option<String>,
    /// The account to sign in with.
    pub username: String,
    /// What the game signs in with: a game token the launcher got over HTTPS (`cct_...`, see
    /// `is_game_token`), or, set by hand or by an older launcher, the account's password.
    pub password: String,
    /// The game's CD key, sent with the sign-in.
    pub cd_key: String,
    /// `error`, `warn`, `info` (the default), `debug` or `trace`.
    pub log_level: Option<String>,
    /// Skip the splash videos the game plays as it starts.
    pub skip_intro_videos: bool,
    /// The fewest players a Quick Match (ranked) lobby needs before it starts. The game's own
    /// data asks for 8 (6 in the smaller modes), which a small community rarely reaches; unset
    /// keeps the game's numbers.
    pub quick_match_min_players: Option<u8>,
    /// Keep PunkBuster, the game's anti-cheat, from loading (on unless set to false): the game
    /// then takes it as not there. It is on for every player because PunkBuster can end a
    /// player's match, and a player who runs it beside players who don't may be kicked by
    /// them.
    pub punkbuster_off: bool,
    /// The in-game overlay (on unless set to false).
    pub overlay: bool,
    /// The key that opens the overlay's panel: `F1` to `F12`. An unknown name means F5.
    pub overlay_key: String,
    /// The field of view, as a percentage of the game's own: 100 (the default) up to 175. It
    /// scales the view the game's renderer projects (the launcher's and the overlay's field of
    /// view slider); zoomed views such as the sniper scope are left alone.
    pub fov_scale: u16,
    /// Send each run's log to the server after it (on unless set to false), with the Windows
    /// user name and the password taken out (see `runs`).
    pub send_logs: bool,
    /// Ask the router to forward the game's peer-to-peer port while it runs (UPnP, PCP or
    /// NAT-PMP), so other players reach it directly (on unless set to false).
    pub port_forwarding: bool,
    /// The address the game gives other players for itself, when this PC has several (a VPN's
    /// adapter beside the network's). Unset: the address of the adapter that reaches the server.
    pub peer_address: Option<std::net::Ipv4Addr>,
    /// Trace which code of the game's AI library sets the reason a lobby is left for (on unless
    /// set to false). It hooks two of the library's functions while the game runs; a PC where
    /// that ever went wrong can turn it off here. The log then still says the reason's number.
    /// The same setting covers the trace of a host's refusals of joiners (`net_trace`: which part
    /// of the game's session code sent a joiner away, with the host's open slots and reservations
    /// at that moment, and the game's message counts), which hooks places of the game's exe.
    pub reason_trace: bool,
    /// Whether the server lets the trace run: the launcher writes what the server's
    /// `/api/info` says at each Play (on for a server that doesn't say). The trace runs only
    /// when this and `reason_trace` are both on.
    pub server_reason_trace: bool,
}

/// Whether `path` names one of PunkBuster's libraries, `pbcl.dll` (the client's) or `pbsv.dll`
/// (a host's): the file name, in any case, in any folder, with either kind of slash.
#[must_use]
pub fn is_punkbuster_library(path: &str) -> bool {
    let name = path.rsplit(['\\', '/']).next().unwrap_or(path);
    name.eq_ignore_ascii_case("pbcl.dll") || name.eq_ignore_ascii_case("pbsv.dll")
}

impl Default for Config {
    fn default() -> Self {
        Self {
            server: None,
            server_certificate: None,
            username: String::new(),
            password: String::new(),
            cd_key: String::new(),
            log_level: None,
            skip_intro_videos: false,
            quick_match_min_players: None,
            punkbuster_off: true,
            overlay: true,
            overlay_key: DEFAULT_OVERLAY_KEY.to_owned(),
            fov_scale: DEFAULT_FOV_SCALE,
            send_logs: true,
            port_forwarding: true,
            peer_address: None,
            reason_trace: true,
            server_reason_trace: true,
        }
    }
}

impl Config {
    /// Whether the reason trace may run: this PC's setting and the server's both allow it.
    #[must_use]
    pub fn traces_reasons(&self) -> bool {
        self.reason_trace && self.server_reason_trace
    }
}

/// The overlay's key unless another is chosen.
pub const DEFAULT_OVERLAY_KEY: &str = "F5";

/// The field of view, in percent of the game's own: no change (the default), and the most the
/// slider gives. A 45° vertical view (about 73° across at 16:9) becomes 78.8° vertically (about
/// 111° across) at 175%; the game's own view varies a little with the scene.
pub const MIN_FOV_SCALE: u16 = 100;
/// The most the field of view can be widened to.
pub const MAX_FOV_SCALE: u16 = 175;
/// The field of view unless another is chosen: the game's own.
pub const DEFAULT_FOV_SCALE: u16 = MIN_FOV_SCALE;

/// The keys the overlay can open with, by name, with their Windows virtual-key codes.
pub const OVERLAY_KEYS: [(&str, u16); 12] = [
    ("F1", 0x70),
    ("F2", 0x71),
    ("F3", 0x72),
    ("F4", 0x73),
    ("F5", 0x74),
    ("F6", 0x75),
    ("F7", 0x76),
    ("F8", 0x77),
    ("F9", 0x78),
    ("F10", 0x79),
    ("F11", 0x7A),
    ("F12", 0x7B),
];

/// The fewest players a match can be played with.
pub const MIN_QUICK_MATCH_PLAYERS: u8 = 2;

/// The splash videos the game plays as it starts, in its `Video` folder.
pub const INTRO_VIDEOS: [&str; 3] = ["SPL_ESRB_UBI_CLANCY.bik", "SPL_RSE_Logo_fade.bik", "SPL_Intro_Trailer.bik"];

/// Whether `path` is one of the splash videos (by file name, in any case, after `/` or `\\`).
#[must_use]
pub fn is_intro_video(path: &str) -> bool {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    INTRO_VIDEOS.iter().any(|v| v.eq_ignore_ascii_case(name))
}

#[derive(Debug)]
pub enum Error {
    Read(std::io::Error),
    Write(std::io::Error),
    /// Only the message and the line: `toml`'s own error quotes the line, which may hold the
    /// password, and these errors go into the log players share.
    Parse {
        message: String,
        line: Option<usize>,
    },
    /// A username, password or CD key the game can't take.
    Invalid(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Read(e) => write!(f, "couldn't read {FILE_NAME}: {e}"),
            Error::Write(e) => write!(f, "couldn't write {FILE_NAME}: {e}"),
            Error::Parse { message, line: Some(line) } => write!(f, "{FILE_NAME} isn't valid at line {line}: {message}"),
            Error::Parse { message, line: None } => write!(f, "{FILE_NAME} isn't valid: {message}"),
            Error::Invalid(e) => write!(f, "{FILE_NAME}: {e}"),
        }
    }
}

impl std::error::Error for Error {}

impl Config {
    /// Reads `crosscom.toml` from the game's folder.
    pub fn load(game_dir: &Path) -> Result<Self, Error> {
        let text = std::fs::read_to_string(game_dir.join(FILE_NAME)).map_err(Error::Read)?;
        Self::parse(&text)
    }

    pub fn parse(text: &str) -> Result<Self, Error> {
        let config: Self = toml::from_str(text).map_err(|e| Error::Parse {
            message: safe_message(e.message()),
            line: e.span().map(|span| text[..span.start.min(text.len())].lines().count().max(1)),
        })?;
        config.validate()?;
        config.pin_server();
        Ok(config)
    }

    /// Has HTTPS to the server take its own certificate alone, when the settings name one
    /// (`server_certificate`); or any it names by its domain, when they don't.
    pub fn pin_server(&self) {
        if let Some(server) = self.server.as_deref().filter(|s| !s.trim().is_empty()) {
            crate::http::pin(server, self.server_certificate.as_deref().and_then(crate::http::parse_fingerprint));
        }
    }

    fn validate(&self) -> Result<(), Error> {
        if let Some(f) = self.server_certificate.as_deref().filter(|f| crate::http::parse_fingerprint(f).is_none()) {
            return Err(Error::Invalid(format!("server_certificate is a certificate's SHA-256 in 64 hex digits, not {f:?}")));
        }
        if let Some(n) = self.quick_match_min_players {
            if !(MIN_QUICK_MATCH_PLAYERS..=12).contains(&n) {
                return Err(Error::Invalid(format!("quick_match_min_players is {MIN_QUICK_MATCH_PLAYERS} to 12, not {n}")));
            }
        }
        if !(MIN_FOV_SCALE..=MAX_FOV_SCALE).contains(&self.fov_scale) {
            return Err(Error::Invalid(format!("fov_scale is {MIN_FOV_SCALE} to {MAX_FOV_SCALE}, not {}", self.fov_scale)));
        }
        for (name, value) in [("username", &self.username), ("password", &self.password), ("cd_key", &self.cd_key)] {
            if value.len() > MAX_LOGIN_FIELD_LEN {
                return Err(Error::Invalid(format!("{name} is longer than {MAX_LOGIN_FIELD_LEN} characters")));
            }
            if value.contains('\0') {
                return Err(Error::Invalid(format!("{name} contains a NUL character")));
            }
        }
        Ok(())
    }

    /// The overlay's key: its name and virtual-key code. F5 when `overlay_key` isn't one of
    /// [`OVERLAY_KEYS`] (any case).
    #[must_use]
    pub fn overlay_key(&self) -> (&'static str, u16) {
        let find = |key: &str| OVERLAY_KEYS.iter().copied().find(|(name, _)| name.eq_ignore_ascii_case(key.trim()));
        find(&self.overlay_key).or_else(|| find(DEFAULT_OVERLAY_KEY)).unwrap_or(("F5", 0x74))
    }

    /// Where a lookup of `host` should go instead, if anywhere: the server's host, and the port
    /// its web side is on (80, the game's own, unless the server names another: a server hosted
    /// at home, whose router forwards some other port).
    #[must_use]
    pub fn redirect(&self, host: &str) -> Option<(String, u16)> {
        if host.eq_ignore_ascii_case(ONLINE_CONFIG_HOST) {
            self.server.as_deref().filter(|s| !s.trim().is_empty()).map(crate::http::address)
        } else {
            None
        }
    }

    /// The field of view as the multiplier the client draws with: `fov_scale` / 100.
    #[must_use]
    pub fn fov_mul(&self) -> f32 {
        f32::from(self.fov_scale) / 100.0
    }
}

/// Writes `fov_scale` into the `crosscom.toml` in `game`, replacing that one line: what the
/// overlay's field-of-view slider calls to keep a choice for the next run. The rest of the
/// file (its comments and layout) is kept as it was. (The launcher writes the whole file
/// itself.)
pub fn save_fov_scale(game: &Path, percent: u16) -> Result<(), Error> {
    if !(MIN_FOV_SCALE..=MAX_FOV_SCALE).contains(&percent) {
        return Err(Error::Invalid(format!("fov_scale is {MIN_FOV_SCALE} to {MAX_FOV_SCALE}, not {percent}")));
    }
    let path = game.join(FILE_NAME);
    let text = std::fs::read_to_string(&path).map_err(Error::Read)?;
    // The file at hand must make a valid config before it's changed.
    Config::parse(&text)?;

    let newline = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let mut out = String::with_capacity(text.len() + 24);
    let mut replaced = false;
    for line in text.split_inclusive('\n') {
        let is_fov = !replaced && line.trim_start().strip_prefix("fov_scale").is_some_and(|rest| rest.trim_start().starts_with('='));
        if is_fov {
            out.push_str("fov_scale = ");
            out.push_str(&percent.to_string());
            if line.ends_with('\n') {
                out.push_str(newline);
            }
            replaced = true;
        } else {
            out.push_str(line);
        }
    }
    if !replaced {
        if !out.is_empty() && !out.ends_with('\n') {
            out.push_str(newline);
        }
        out.push_str(&format!("fov_scale = {percent}"));
        out.push_str(newline);
    }
    // Whatever came out must still be the config it was, plus the choice.
    Config::parse(&out)?;
    std::fs::write(&path, out).map_err(Error::Write)
}

/// What every game token starts with (the server makes them: `crosscom-server`'s `accounts`).
pub const GAME_TOKEN_PREFIX: &str = "cct_";

/// Whether `secret`, the game's sign-in secret (`password`), is a game token rather than the
/// player's password. The launcher signs in over HTTPS and writes a token there, so the
/// password, which the game sends with only the protocol's shared-key encryption, never leaves
/// the launcher; an older setup has the password, which the launcher swaps for a token.
#[must_use]
pub fn is_game_token(secret: &str) -> bool {
    secret
        .strip_prefix(GAME_TOKEN_PREFIX)
        .is_some_and(|rest| rest.len() == 28 && rest.bytes().all(|b| b.is_ascii_alphanumeric()))
}

/// `toml`'s message, when it can only name settings ("unknown field `sever`"); any other may quote
/// a value, such as a password written without quotes, so it's replaced.
fn safe_message(message: &str) -> String {
    if message.starts_with("unknown field") || message.starts_with("missing field") || message.starts_with("duplicate key") {
        message.to_owned()
    } else {
        "a setting isn't written correctly; text values need double quotes".to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tells_a_game_token_from_a_password() {
        assert!(is_game_token(&format!("cct_{}", "aZ9".repeat(9) + "x")));
        assert!(!is_game_token("hunter2"));
        assert!(!is_game_token("cct_short"));
        assert!(!is_game_token(&format!("cct_{}!", "a".repeat(27))));
    }

    #[test]
    fn parses_a_full_file() {
        let config = Config::parse(
            r#"
            server = "play.example.net"
            username = "Kozak"
            password = "hunter2"
            cd_key = "ABCD-EFGH-IJKL-MNOP"
            log_level = "debug"
            "#,
        )
        .unwrap();
        assert_eq!(config.server.as_deref(), Some("play.example.net"));
        assert_eq!(config.username, "Kozak");
        assert_eq!(config.cd_key, "ABCD-EFGH-IJKL-MNOP");
        assert_eq!(config.log_level.as_deref(), Some("debug"));
    }

    #[test]
    fn the_reason_trace_needs_this_pc_and_the_server_to_allow_it() {
        assert!(Config::default().traces_reasons());
        assert!(!Config::parse("reason_trace = false").unwrap().traces_reasons());
        assert!(!Config::parse("server_reason_trace = false").unwrap().traces_reasons());
    }

    #[test]
    fn reads_the_peer_address() {
        let config = Config::parse("peer_address = \"192.168.1.207\"").unwrap();
        assert_eq!(config.peer_address, Some(std::net::Ipv4Addr::new(192, 168, 1, 207)));
        assert!(Config::parse("peer_address = \"not an address\"").is_err());
        assert_eq!(Config::default().peer_address, None);
    }

    #[test]
    fn everything_is_optional() {
        assert_eq!(Config::parse("").unwrap(), Config::default());
    }

    #[test]
    fn refuses_unknown_settings() {
        assert!(matches!(Config::parse("sever = \"typo\""), Err(Error::Parse { .. })));
    }

    #[test]
    fn parse_errors_never_quote_the_file() {
        let err = Config::parse("username = \"Kozak\"\npassword = \"s3cret-pass\" oops\n").unwrap_err();
        let text = err.to_string();
        assert!(!text.contains("s3cret-pass"), "{text}");
        assert!(text.contains("line 2"), "{text}");

        let err = Config::parse("password = 123456").unwrap_err().to_string();
        assert!(!err.contains("123456"), "{err}");
        let err = Config::parse("sever = \"x\"").unwrap_err().to_string();
        assert!(err.contains("unknown field `sever`"), "{err}");
    }

    #[test]
    fn punkbuster_is_off_only_when_set_and_its_libraries_are_known_by_name() {
        assert!(Config::default().punkbuster_off);
        assert!(Config::parse("").unwrap().punkbuster_off);
        assert!(!Config::parse("punkbuster_off = false").unwrap().punkbuster_off);
        for yes in ["pbcl.dll", "PBSV.DLL", "C:\\Games\\FS\\pbcl.dll", "./pb/pbsv.dll", "D:/x/PbCl.Dll"] {
            assert!(is_punkbuster_library(yes), "{yes}");
        }
        for no in ["", "pbcl.dll.bak", "xpbcl.dll", "pbcl", "AICLASS_PC_F.dll", "C:\\pbcl.dll\\other.dll"] {
            assert!(!is_punkbuster_library(no), "{no}");
        }
    }

    #[test]
    fn refuses_fields_the_game_cant_take() {
        let long = "x".repeat(MAX_LOGIN_FIELD_LEN + 1);
        assert!(matches!(Config::parse(&format!("password = \"{long}\"")), Err(Error::Invalid(_))));
        let longest = "x".repeat(MAX_LOGIN_FIELD_LEN);
        assert!(Config::parse(&format!("password = \"{longest}\"")).is_ok());
    }

    #[test]
    fn knows_the_intro_videos_by_name() {
        assert!(is_intro_video("Video\\SPL_Intro_Trailer.bik"));
        assert!(is_intro_video("C:/Games/GRFS/video/spl_esrb_ubi_clancy.BIK"));
        assert!(is_intro_video("SPL_RSE_Logo_fade.bik"));
        assert!(!is_intro_video("Video\\MP_Intro.bik"));
        assert!(!is_intro_video("Video\\SPL_Intro_Trailer.bik.bak"));
        let config = Config::parse("skip_intro_videos = true").unwrap();
        assert!(config.skip_intro_videos);
        assert!(!Config::default().skip_intro_videos);
    }

    #[test]
    fn redirects_only_the_online_config_host() {
        let config = Config {
            server: Some("10.0.0.5".into()),
            ..Config::default()
        };
        assert_eq!(config.redirect("onlineconfigservice.ubi.com"), Some(("10.0.0.5".into(), 80)));
        assert_eq!(config.redirect("OnlineConfigService.Ubi.com"), Some(("10.0.0.5".into(), 80)));
        let hosted = Config {
            server: Some("203.0.113.7:8080".into()),
            ..Config::default()
        };
        assert_eq!(hosted.redirect(ONLINE_CONFIG_HOST), Some(("203.0.113.7".into(), 8080)), "a hosted server's web port");
        assert_eq!(config.redirect("www.ubi.com"), None);
        assert_eq!(Config::default().redirect(ONLINE_CONFIG_HOST), None);
    }

    #[test]
    fn the_overlay_is_on_with_f5_unless_set() {
        let config = Config::parse("").unwrap();
        assert!(config.overlay);
        assert_eq!(config.overlay_key(), ("F5", 0x74));
        let config = Config::parse("overlay = false\noverlay_key = \"F12\"").unwrap();
        assert!(!config.overlay);
        assert_eq!(config.overlay_key(), ("F12", 0x7B));
        assert_eq!(Config::parse("overlay_key = \"f1\"").unwrap().overlay_key(), ("F1", 0x70));
        // A key it doesn't know doesn't stop the game signing in: F5 instead.
        assert_eq!(Config::parse("overlay_key = \"Insert\"").unwrap().overlay_key(), ("F5", 0x74));
    }

    #[test]
    fn logs_are_sent_unless_turned_off() {
        assert!(Config::parse("").unwrap().send_logs);
        assert!(!Config::parse("send_logs = false").unwrap().send_logs);
    }

    #[test]
    fn the_quick_match_minimum_is_two_to_twelve() {
        assert_eq!(Config::parse("quick_match_min_players = 2").unwrap().quick_match_min_players, Some(2));
        assert!(Config::parse("quick_match_min_players = 1").is_err());
        assert!(Config::parse("quick_match_min_players = 13").is_err());
        assert_eq!(Config::parse("").unwrap().quick_match_min_players, None);
    }

    #[test]
    fn the_fov_is_one_hundred_to_one_hundred_and_seventy_five_percent() {
        assert_eq!(Config::default().fov_scale, 100);
        assert_eq!(Config::parse("fov_scale = 125").unwrap().fov_scale, 125);
        assert!(Config::parse("fov_scale = 99").is_err());
        assert!(Config::parse("fov_scale = 176").is_err());
        assert!(Config::parse("fov_scale = -1").is_err());
        assert_eq!(Config::parse("fov_scale = 175").unwrap().fov_mul(), 1.75);
    }

    #[test]
    fn the_overlay_can_save_the_fov_and_keeps_the_other_settings() {
        let dir = tempfile::tempdir().unwrap();
        let before = "# a comment that stays\nusername = \"Kozak\"\nserver = \"example.net\"\nfov_scale = 100\n";
        std::fs::write(dir.path().join(FILE_NAME), before).unwrap();
        save_fov_scale(dir.path(), 160).unwrap();
        let after = std::fs::read_to_string(dir.path().join(FILE_NAME)).unwrap();
        assert_eq!(after, before.replace("fov_scale = 100", "fov_scale = 160"), "only that line changes");
        let config = Config::load(dir.path()).unwrap();
        assert_eq!(config.fov_scale, 160);
        assert_eq!(config.username, "Kozak");
        assert_eq!(config.server.as_deref(), Some("example.net"));
        assert!(save_fov_scale(dir.path(), 200).is_err());

        // A file from before the setting existed gets the line added.
        std::fs::write(dir.path().join(FILE_NAME), "username = \"Kozak\"").unwrap();
        save_fov_scale(dir.path(), 120).unwrap();
        assert_eq!(Config::load(dir.path()).unwrap().fov_scale, 120);
        assert_eq!(std::fs::read_to_string(dir.path().join(FILE_NAME)).unwrap(), "username = \"Kozak\"\nfov_scale = 120\n");
    }
}
