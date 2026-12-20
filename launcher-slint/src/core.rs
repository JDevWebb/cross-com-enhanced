//! What the screens ask of the launcher: how things stand, and the setup and play, done by the
//! launcher library. Anything here may wait on the network or the disk: the window calls it off
//! its own thread (ui.rs).
//!
//! The game's logs go to the server once a game the launcher started ends (on a thread that
//! waits for it), and as the launcher starts (see `crosscom_launcher::logs`).

use std::path::Path;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::MutexGuard;

use crosscom_client_common::config::Config;
use crosscom_client_common::profiles;
use crosscom_launcher::client;
use crosscom_launcher::dlc;
use crosscom_launcher::game;
use crosscom_launcher::game::Installed;
use crosscom_launcher::identity;
use crosscom_launcher::language;
use crosscom_launcher::logs;
use crosscom_launcher::server;
use crosscom_launcher::settings;
use crosscom_launcher::settings::Launcher as Prefs;

/// What the game is given as its CD key when none was set: the server doesn't check it.
const NO_CD_KEY: &str = "CROSSCOM";
/// The launcher's release.
pub const RELEASE: &str = env!("CROSSCOM_RELEASE");

/// Where About's links go, by their button's id; `None` for an id About doesn't have.
#[must_use]
pub fn about_link(id: &str) -> Option<&'static str> {
    Some(match id {
        "source" => "https://github.com/JDevWebb/cross-com-enhanced",
        "releases" => "https://github.com/JDevWebb/cross-com-enhanced/releases",
        "issues" => "https://github.com/JDevWebb/cross-com-enhanced/issues",
        "profile" => "https://github.com/JDevWebb",
        "sister" => "https://github.com/JDevWebb/5th-echelon-enhanced",
        "upstream" => "https://github.com/unixoide/5th-echelon",
        "phoenix" => "https://github.com/Phoenix-Network-Ltd/Ghost-Recon-Future-Soldier-Research",
        "grobackend" => "https://github.com/zeroKilo/GROBackendWV",
        "prudp" => "https://github.com/Kinnay/NintendoClients/wiki/PRUDP-Protocol",
        "kofi" => "https://ko-fi.com/jdevwebb",
        _ => return None,
    })
}

/// Opens a web address in the default browser. Only a plain `https` address: nothing a program
/// handed it could take as its own options (explorer.exe reads commas as switches).
pub fn open_url(url: &str) -> Result<(), String> {
    let plain = url.strip_prefix("https://").is_some_and(|rest| {
        !rest.is_empty()
            && !rest.starts_with('/')
            && !rest.split('/').next().unwrap_or_default().contains('@')
            && !rest.chars().any(|c| c.is_whitespace() || matches!(c, ',' | '"' | '\\' | '^' | '&' | '|' | '<' | '>'))
    });
    if !plain {
        return Err("Not a link the launcher opens.".into());
    }
    // Windows' own handler for web addresses (the default browser), not explorer.exe's command line;
    // rundll32 from Windows' system folder, not whatever the bare name finds first.
    #[cfg(windows)]
    let opened = crosscom_launcher::windows_dirs::system_program("rundll32.exe")
        .map_err(std::io::Error::other)
        .and_then(|rundll32| std::process::Command::new(rundll32).arg("url.dll,FileProtocolHandler").arg(url).spawn());
    #[cfg(not(windows))]
    let opened = std::process::Command::new(if cfg!(target_os = "macos") { "open" } else { "xdg-open" }).arg(url).spawn();
    opened.map(|_| ()).map_err(|e| format!("Couldn't open {url}: {e}"))
}

pub struct Launcher {
    prefs_path: PathBuf,
    prefs: Mutex<Prefs>,
    /// What the last sending of logs said, and whether logs are being sent now.
    logs: Mutex<(Option<String>, bool)>,
    /// The server hosted from here, for friends (Host).
    pub host: crate::host::Host,
}

/// Why `command` didn't start the game, in words.
fn start_failed(command: &std::process::Command, e: &std::io::Error) -> String {
    let program = command.get_program().to_string_lossy();
    if cfg!(not(windows)) && e.kind() == std::io::ErrorKind::NotFound {
        return format!("Couldn't start the game: there's no {program} here. Install Wine (or Steam, for a Steam copy), or set CROSSCOM_WINE to the wine to use.");
    }
    format!("Couldn't start the game ({program}): {e}")
}

/// The address the host's own game plays on its own server at: this machine's (on Linux with the
/// server's web port, `hosting::HTTP_PORT`).
#[cfg(windows)]
pub const HOSTED_HERE: &str = "127.0.0.1";
#[cfg(not(windows))]
pub const HOSTED_HERE: &str = "127.0.0.1:8080";

/// Cross-Com's client in the game.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientState {
    /// No game set up.
    NoGame,
    No,
    Yes,
    /// This launcher carries another version: installed when Play is pressed.
    Update,
    /// Out for now, to bring progress over from another server: put back when Play is pressed.
    Aside,
}

/// The fewest players a Quick Match starts with unless the player chooses otherwise (the game's own
/// 8, or 6, is rarely reached on a small community's server): 2, and squad matches 1 a side.
pub const DEFAULT_MIN_PLAYERS: u8 = 2;

/// How things stand, for every screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Info {
    pub game_dir: Option<PathBuf>,
    pub client: ClientState,
    /// Whether this launcher carries the client (a release build does).
    pub carries_client: bool,
    pub server: Option<String>,
    /// The server's own HTTPS certificate, when it was set up with a join code.
    pub server_certificate: Option<String>,
    pub account: Option<String>,
    pub skip_intro: bool,
    pub dx9: bool,
    /// The in-game overlay, and the key that opens it (`F1` to `F12`).
    pub overlay: bool,
    pub overlay_key: String,
    /// The field of view, as a percentage of the game's own (100 to 175; 100 is the game's).
    pub fov_scale: u16,
    /// Send the game's logs to the server after each game.
    pub send_logs: bool,
    /// Ask the router to forward the game's port while it runs.
    pub port_forwarding: bool,
    /// Keep PunkBuster from loading (see `Config::punkbuster_off`).
    pub punkbuster_off: bool,
    /// The fewest players a Quick Match starts with (2 to 12); a squad match, half that a side.
    pub min_players: u8,
    /// The DLC packs, and how each stands in the game's folder (empty with no game).
    pub dlc: Vec<(dlc::Pack, dlc::State)>,
    /// The languages the game's text can be in (as `language::available` names them; empty with
    /// no game), and the one it's in now.
    pub languages: Vec<String>,
    pub language: String,
}

impl Info {
    /// Everything's set: Play can go.
    #[must_use]
    pub fn ready(&self) -> bool {
        self.game_dir.is_some() && self.server.is_some() && self.account.is_some() && self.client != ClientState::No
    }
}

/// What the setup screen sends.
#[derive(Debug, Clone, Default)]
pub struct Setup {
    pub game_dir: PathBuf,
    pub server: String,
    /// The name for a new account (with the server's sign-up code, if it has one), when the
    /// player's identity has none on the server yet.
    pub name: String,
    pub code: String,
    pub skip_intro: bool,
    pub dx9: bool,
    /// The in-game overlay, sending the game's logs, and asking the router to forward the game's
    /// port (each on unless the player turns it off).
    pub overlay: bool,
    pub send_logs: bool,
    pub port_forwarding: bool,
}

/// What using an identity from another PC came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Imported {
    /// It would replace this PC's own, a different one: the two (short), to ask first.
    Confirm { current: String, new: String },
    /// It's in use: what to tell the player.
    Done(String),
}

/// The game options, from Settings.
#[derive(Debug, Clone, Default)]
pub struct Options {
    pub skip_intro: bool,
    pub dx9: bool,
    pub overlay: bool,
    pub overlay_key: String,
    /// The field of view, as a percentage of the game's own (100 to 175).
    pub fov_scale: u16,
    pub send_logs: bool,
    pub port_forwarding: bool,
    pub punkbuster_off: bool,
    pub min_players: u8,
}

/// How the logs stand, for Settings.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LogsStatus {
    /// The last report the server took, and when (Unix time).
    pub last: Option<(String, u64)>,
    /// What the last sending said.
    pub said: Option<String>,
    pub sending: bool,
}

/// A name the server takes: letters, digits, `-`, `_` and `.`, up to 32.
#[must_use]
pub fn name_ok(name: &str) -> bool {
    (1..=32).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// What's wrong with a new account's name, or `None` when the server will take it.
#[must_use]
pub fn name_missing(name: &str) -> Option<&'static str> {
    (!name_ok(name.trim())).then_some("Enter a name: letters, digits, \"-\", \"_\" or \".\".")
}

impl Launcher {
    /// The launcher's own settings in `prefs_path`; the game's folder found again when the one
    /// kept is gone.
    pub fn new(prefs_path: PathBuf) -> Self {
        let mut prefs = Prefs::load(&prefs_path);
        if prefs.game_dir.as_deref().is_none_or(|d| !game::is_game_dir(d)) {
            prefs.game_dir = game::find(&game::candidates());
        }
        let host = crate::host::Host::new(prefs_path.parent().unwrap_or_else(|| Path::new(".")));
        Self {
            prefs_path,
            prefs: Mutex::new(prefs),
            logs: Mutex::new((None, false)),
            host,
        }
    }

    /// Where the launcher keeps its own settings: `%APPDATA%\Cross-Com\launcher.toml`; on Linux
    /// `~/.local/share/Cross-Com/launcher.toml` (or under `$XDG_DATA_HOME`).
    #[must_use]
    pub fn default_prefs_path() -> PathBuf {
        #[cfg(windows)]
        let base = std::env::var_os("APPDATA").map_or_else(|| PathBuf::from("."), PathBuf::from);
        #[cfg(not(windows))]
        let base = std::env::var_os("XDG_DATA_HOME")
            .filter(|d| !d.is_empty())
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local").join("share")))
            .unwrap_or_else(|| PathBuf::from("."));
        base.join("Cross-Com").join("launcher.toml")
    }

    fn prefs(&self) -> Prefs {
        self.prefs.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
    }

    fn save(&self, prefs: Prefs) -> Result<(), String> {
        prefs.save(&self.prefs_path)?;
        *self.prefs.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = prefs;
        Ok(())
    }

    fn logs(&self) -> MutexGuard<'_, (Option<String>, bool)> {
        self.logs.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The launcher's own folder: its settings, and the player's identity.
    fn dir(&self) -> PathBuf {
        self.prefs_path.parent().map_or_else(|| PathBuf::from("."), Path::to_path_buf)
    }

    /// The player's identity, made the first time it's needed.
    pub fn identity(&self) -> Result<identity::Identity, String> {
        identity::load_or_create(&self.dir())
    }

    /// The identity as Settings shows it (`ABCD-EFGH`), or why it can't be read.
    pub fn identity_short(&self) -> Result<String, String> {
        self.identity().map(|id| identity::short(&id))
    }

    /// The identity as text, to move it to another PC.
    pub fn identity_export(&self) -> Result<String, String> {
        self.identity().map(|id| identity::export(&id))
    }

    /// The name of the identity's account on `host`, if it has one there (Setup's account step).
    pub fn find_account(&self, host: &str) -> Result<Option<String>, String> {
        let identity = self.identity()?;
        Ok(server::key_login(host, &identity)?.map(|a| a.name))
    }

    /// Uses the identity pasted from another PC (`text`, as copied there). Replacing a different
    /// one asks first, unless `confirmed`. The one replaced is kept beside it; the account on the
    /// server set up is then the new identity's.
    pub fn use_identity(&self, text: &str, confirmed: bool) -> Result<Imported, String> {
        let new = identity::import(text)?;
        let dir = self.dir();
        let current = identity::load(&dir).ok().flatten().filter(|c| c.global_id() != new.global_id());
        if let (Some(current), false) = (&current, confirmed) {
            return Ok(Imported::Confirm {
                current: identity::short(current),
                new: identity::short(&new),
            });
        }
        let kept = identity::replace(&dir, &new)?;
        let mut said = format!("This PC uses the identity {} now.", identity::short(&new));
        if let Some(kept) = kept {
            said += &format!(" The one it replaced is kept in {}.", kept.display());
        }
        Ok(Imported::Done(said + &self.sign_in_again(&new)))
    }

    /// After the identity changed: the game's account on the server set up becomes the new
    /// identity's (none when it has none there). What to add to what the player is told.
    fn sign_in_again(&self, identity: &identity::Identity) -> String {
        let Some(dir) = self.game_dir() else { return String::new() };
        let config = settings::client(&dir);
        let Some(host) = config.server.clone().filter(|s| !s.is_empty()) else {
            return String::new();
        };
        let (account, said) = match server::key_login(&host, identity) {
            Ok(Some(account)) => (Some((account.name.clone(), account.token)), format!(" Signed in to {host} as {}.", account.name)),
            Ok(None) => (None, format!(" It has no account on {host} yet: Setup makes one.")),
            Err(e) => return format!(" Couldn't sign in to {host} with it ({e}); Setup tries again."),
        };
        let (username, password) = account.unwrap_or_default();
        match settings::save_client(&dir, &Config { username, password, ..config }, &settings::overlay(&dir)) {
            Ok(()) => said,
            Err(e) => format!(" {e}"),
        }
    }

    /// The game's folder, while it still holds the game.
    pub fn game_dir(&self) -> Option<PathBuf> {
        self.prefs().game_dir.filter(|d| game::is_game_dir(d))
    }

    pub fn info(&self) -> Info {
        let prefs = self.prefs();
        let dir = prefs.game_dir.filter(|d| game::is_game_dir(d));
        let config = dir.as_deref().map(settings::client).unwrap_or_default();
        let overlay = dir.as_deref().map(settings::overlay).unwrap_or_default();
        let dlc = dir.as_deref().map(dlc::scan).unwrap_or_default();
        let languages = dir.as_deref().map(language::available).unwrap_or_default();
        let language = dir.as_deref().map(language::current).unwrap_or_default();
        Info {
            client: client_state(dir.as_deref()),
            game_dir: dir,
            carries_client: client::files().is_some(),
            server: config.server.clone().filter(|s| !s.is_empty()),
            server_certificate: config.server_certificate.clone(),
            account: Some(config.username.clone()).filter(|n| !n.is_empty()),
            skip_intro: config.skip_intro_videos,
            dx9: prefs.dx9,
            overlay: overlay.on,
            overlay_key: overlay.key,
            fov_scale: config.fov_scale,
            send_logs: config.send_logs,
            port_forwarding: config.port_forwarding,
            punkbuster_off: config.punkbuster_off,
            min_players: config.quick_match_min_players.unwrap_or(DEFAULT_MIN_PLAYERS),
            dlc,
            languages,
            language,
        }
    }

    /// Puts the game's text into a language (one of `Info::languages`): Windows asks permission
    /// first, so this waits for the player.
    pub fn set_game_language(&self, name: &str) -> Result<(), String> {
        let dir = self.game_dir().ok_or("No game set up.")?;
        language::set(&dir, name)
    }

    /// The connection test against the server set up (`crosscom_client_net::check`): how well
    /// other players can reach this PC's game. Takes a few seconds.
    ///
    /// The test's packet comes in to the launcher, and a launcher Windows Firewall blocks gets
    /// none. It's first run without adding a rule: a packet that came in shows there's nothing
    /// to add, and a rule is asked for only when it didn't (`test_needs_firewall`), with
    /// `allow_launcher` for the run after. That says the launcher is let in, not the game (rules
    /// are for programs): the game's own check, from its last game, is given beside it.
    pub fn test_connection(&self, allow_launcher: bool) -> Result<ConnectionTest, String> {
        let dir = self.game_dir().ok_or("No game set up.")?;
        let server = settings::client(&dir).server.filter(|s| !s.is_empty()).ok_or("No server set up.")?;
        use crosscom_launcher::firewall::Outcome;
        let unchecked = if allow_launcher {
            match crosscom_launcher::firewall::ensure_launcher() {
                Outcome::Present | Outcome::Added | Outcome::Off(_) => None,
                Outcome::Declined => Some("Windows Firewall wasn't allowed to let the test in (the game checks it itself when you play)".to_owned()),
                Outcome::Failed(why) => Some(format!("the launcher couldn't be let through Windows Firewall ({why})")),
            }
        } else {
            None
        };
        let report = crosscom_client_net::check::run_with(&server, unchecked);
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
        Ok(ConnectionTest {
            report,
            last_game: last_game_line(last_connection(&dir).as_ref(), now),
        })
    }

    /// Sends the game's pending logs (after moving the last run's aside, when no game has it
    /// open), unless they're being sent already; `exit` is how the run that just ended exited,
    /// when the launcher watched it. What came of it.
    pub fn send_logs(&self, exit: Option<logs::Exit>) -> String {
        let Some(dir) = self.game_dir() else {
            return "No game set up.".into();
        };
        if std::mem::replace(&mut self.logs().1, true) {
            return "Logs are being sent.".into();
        }
        let ended = logs::finish_run(&dir);
        let outcome = logs::send(
            &dir,
            RELEASE,
            ended.map(|run| (run, exit.unwrap_or_else(|| logs::Exit::unknown(logs::ExitReason::NoLauncher)))),
        );
        let said = logs::said(&outcome);
        if let Some(latest) = outcome.sent.first() {
            let mut prefs = self.prefs();
            prefs.last_logs = Some(settings::LastLogs {
                id: latest.id.clone(),
                at: std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs()),
            });
            let _ = self.save(prefs);
        }
        *self.logs() = (Some(said.clone()), false);
        said
    }

    pub fn logs_status(&self) -> LogsStatus {
        let (said, sending) = self.logs().clone();
        LogsStatus {
            last: self.prefs().last_logs.map(|l| (l.id, l.at)),
            said,
            sending,
        }
    }

    /// How the server set up is: its version, players online and news. `None` for a server that
    /// answers but is older than the launcher's API; an error if it doesn't answer, or is
    /// another game's.
    pub fn server_info(&self) -> Result<Option<server::Info>, String> {
        let dir = self.game_dir().ok_or("No game set up.")?;
        let host = settings::client(&dir).server.filter(|s| !s.is_empty()).ok_or("No server set up.")?;
        server::info(&host)
    }

    /// Sets everything up in one go: checks the game and the server, signs in to the identity's
    /// account there (or makes it), installs the client and writes its settings. What to tell the
    /// player.
    pub fn setup(&self, setup: Setup) -> Result<String, String> {
        let Some(files) = client::files() else {
            return Err("This launcher was built without the client; download a release.".into());
        };
        let dir = setup.game_dir;
        if !game::is_game_dir(&dir) {
            return Err("That folder doesn't hold the game.".into());
        }
        // A host's join code pins the server's own HTTPS certificate.
        let (_, fingerprint) = server::join_code(&setup.server)?;
        let host = server::chosen(&setup.server)?;
        if host.is_empty() {
            return Err("Enter the server's address.".into());
        }
        server::check(&host)?;
        let identity = self.identity()?;
        let (account, made) = account(&host, &identity, &setup.name, &setup.code)?;
        let name = account.name.clone();
        let old = settings::client(&dir);
        let overlay = settings::Overlay {
            on: setup.overlay,
            ..settings::overlay(&dir)
        };
        let config = Config {
            server: Some(host),
            server_certificate: fingerprint.as_ref().map(crosscom_client_common::http::fingerprint_text),
            username: account.name,
            // The game signs in with the game token, as its password.
            password: account.token,
            cd_key: if old.cd_key.is_empty() { NO_CD_KEY.into() } else { old.cd_key.clone() },
            skip_intro_videos: setup.skip_intro,
            send_logs: setup.send_logs,
            port_forwarding: setup.port_forwarding,
            quick_match_min_players: Some(old.quick_match_min_players.unwrap_or(DEFAULT_MIN_PLAYERS)),
            ..old
        };
        game::install(&dir, &files)?;
        settings::save_client(&dir, &config, &overlay)?;
        // Before the game first hosts: Windows' own prompt takes the focus from the fullscreen game.
        let wall = firewall_note(crosscom_launcher::firewall::ensure(&dir));
        let mut prefs = self.prefs();
        prefs.game_dir = Some(dir);
        prefs.dx9 = setup.dx9;
        self.save(prefs)?;
        let said = if made {
            format!("Account {name} made, and the game is set up.")
        } else {
            format!("Signed in as {name}, and the game is set up.")
        };
        Ok(said + &wall)
    }

    /// The game options: written into the client's settings and the launcher's.
    pub fn set_options(&self, options: Options) -> Result<(), String> {
        let mut prefs = self.prefs();
        if let Some(dir) = prefs.game_dir.clone().filter(|d| game::is_game_dir(d)) {
            let mut config = settings::client(&dir);
            if !config.username.is_empty() {
                config.skip_intro_videos = options.skip_intro;
                config.send_logs = options.send_logs;
                config.port_forwarding = options.port_forwarding;
                config.punkbuster_off = options.punkbuster_off;
                config.fov_scale = options
                    .fov_scale
                    .clamp(crosscom_client_common::config::MIN_FOV_SCALE, crosscom_client_common::config::MAX_FOV_SCALE);
                config.quick_match_min_players = Some(options.min_players.clamp(crosscom_client_common::config::MIN_QUICK_MATCH_PLAYERS, 12));
                let overlay = settings::Overlay {
                    on: options.overlay,
                    key: options.overlay_key,
                };
                settings::save_client(&dir, &config, &overlay)?;
            }
        }
        prefs.dx9 = options.dx9;
        self.save(prefs)
    }

    /// Starts the game, bringing the client up to date first if this launcher carries a newer
    /// one: the game, and what to tell the player.
    pub fn play(&self) -> Result<(std::process::Child, String), String> {
        let prefs = self.prefs();
        let dir = prefs.game_dir.clone().filter(|d| game::is_game_dir(d)).ok_or("Set the game up first.")?;
        let exe = dir.join(if prefs.dx9 { game::EXE_DX9 } else { game::EXE_DX11 });
        // A game set up by an older launcher has no minimum: it gets the default before it starts.
        let config = settings::client(&dir);
        let server = config.server.clone().filter(|s| !s.is_empty());
        if config.quick_match_min_players.is_none() && !config.username.is_empty() {
            let config = Config {
                quick_match_min_players: Some(DEFAULT_MIN_PLAYERS),
                ..config
            };
            settings::save_client(&dir, &config, &settings::overlay(&dir))?;
        }
        // A server that needs a newer release refuses the game as it signs in, which the game
        // only shows as a failed connection: said here instead. (A server that doesn't answer
        // now is left to the game.)
        if let Some(host) = server {
            let info = server::info(&host).ok().flatten();
            if let Some(why) = info.as_ref().and_then(|info| info.needs_newer()) {
                return Err(why);
            }
            // The server can turn the game's reason trace off: passed on in the game's settings.
            if let Some(info) = info {
                let config = settings::client(&dir);
                if config.server_reason_trace != info.allows_reason_trace() {
                    let config = Config {
                        server_reason_trace: info.allows_reason_trace(),
                        ..config
                    };
                    settings::save_client(&dir, &config, &settings::overlay(&dir))?;
                }
            }
        }
        let mut updated = false;
        if let Some(files) = client::files() {
            if game::installed(&dir, &files) != Installed::Yes {
                game::install(&dir, &files)?;
                updated = true;
            }
        }
        #[cfg(windows)]
        let mut command = std::process::Command::new(&exe);
        #[cfg(windows)]
        command.current_dir(&dir);
        // Under Wine: through Steam for a Steam copy, else with Wine in the game's prefix.
        #[cfg(not(windows))]
        let mut command = crosscom_launcher::wine::command(&dir, &exe);
        let child = command.spawn().map_err(|e| start_failed(&command, &e))?;
        let said = if updated {
            "Cross-Com's client was brought up to date. The game is starting."
        } else {
            "The game is starting."
        };
        Ok((child, said.into()))
    }

    /// Whether the server hosted here lets anyone on the internet join (with a join code), or only
    /// this PC's networks.
    #[must_use]
    pub fn host_internet(&self) -> bool {
        self.prefs().host_internet
    }

    /// Chooses who can join the server hosted here (from its next start).
    pub fn set_host_internet(&self, internet: bool) -> Result<(), String> {
        let mut prefs = self.prefs();
        prefs.host_internet = internet;
        self.save(prefs)
    }

    /// Whether the game plays on the server hosted from here.
    #[must_use]
    pub fn plays_on_hosted(&self) -> bool {
        self.game_dir().is_some_and(|dir| settings::client(&dir).server.as_deref() == Some(HOSTED_HERE))
    }

    /// Has the game play on the server hosted from here (at this machine's address, with the
    /// server's own certificate), with the player's identity's account there, made with the
    /// player's name when it has none yet. What to tell the player.
    pub fn play_on_hosted(&self) -> Result<String, String> {
        let dir = self.game_dir().ok_or("Set the game up first: Play opens the setup.")?;
        let fingerprint = self.host.fingerprint().ok_or("Start the server first.")?;
        crosscom_client_common::http::pin(HOSTED_HERE, Some(fingerprint));
        let identity = self.identity()?;
        let old = settings::client(&dir);
        let name = if name_ok(&old.username) { old.username.clone() } else { "Host".to_owned() };
        let (account, made) = account(HOSTED_HERE, &identity, &name, "")?;
        let said = if made {
            format!("Your game plays on your server now, as {} (a new account there).", account.name)
        } else {
            format!("Your game plays on your server now, as {}.", account.name)
        };
        let config = Config {
            server: Some(HOSTED_HERE.into()),
            server_certificate: Some(crosscom_client_common::http::fingerprint_text(&fingerprint)),
            username: account.name,
            password: account.token,
            cd_key: if old.cd_key.is_empty() { NO_CD_KEY.into() } else { old.cd_key.clone() },
            ..old
        };
        settings::save_client(&dir, &config, &settings::overlay(&dir))?;
        Ok(said)
    }

    /// The game's profiles on this PC (`crosscom_client_common::profiles`), the most recently
    /// played first, with the one the game plays now marked.
    pub fn profiles(&self) -> Result<Vec<ProfileView>, String> {
        let root = self.profiles_root()?;
        let current = self.game_dir().map(|dir| settings::client(&dir).username).unwrap_or_default();
        Ok(profiles::list(&root)
            .into_iter()
            .map(|p| ProfileView {
                current: p.account == current,
                played: p.last_played.and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs()),
                campaign: p.campaign,
                name: p.name.unwrap_or_else(|| p.account.clone()),
                account: p.account,
            })
            .collect())
    }

    /// The game's profiles folder: in the Windows user's Documents; on Linux, in the Documents of
    /// the Wine prefix the game runs in.
    fn profiles_root(&self) -> Result<PathBuf, String> {
        #[cfg(windows)]
        {
            profiles::root().ok_or_else(|| "Windows didn't say where your Documents folder is.".into())
        }
        #[cfg(not(windows))]
        {
            let dir = self.game_dir().ok_or("Set the game up first: its profiles are in its Wine prefix.")?;
            let prefix = crosscom_launcher::wine::prefix_of(&dir)
                .ok_or("The game's folder isn't in a Wine prefix (a folder with drive_c), so its profiles can't be found. Play it once first.")?;
            let documents =
                crosscom_launcher::wine::documents(&prefix).ok_or_else(|| format!("No Documents folder in the game's Wine prefix ({}). Play it once first.", prefix.display()))?;
            Ok(profiles::under(&documents))
        }
    }

    /// Makes the profile played as `from` the one the game plays now, named after the account (the
    /// one it replaces kept in the launcher's folder). What to tell the player.
    pub fn use_profile(&self, from: &str) -> Result<String, String> {
        let root = self.profiles_root()?;
        let dir = self.game_dir().ok_or("Set the game up first.")?;
        let account = settings::client(&dir).username;
        if account.is_empty() {
            return Err("Set the game up first: there's no account yet.".into());
        }
        profiles::use_for(&root, from, &account, &self.dir().join(PROFILE_BACKUPS)).map_err(|e| format!("Couldn't use that profile: {e}"))?;
        Ok(format!(
            "The game plays {from}'s profile now, as {account}. Its own was kept in the launcher's folder, in {PROFILE_BACKUPS}."
        ))
    }

    /// Copies the game's profiles and the client's saves into a new folder in `to`. What to tell
    /// the player.
    pub fn back_up_saves(&self, to: &Path) -> Result<String, String> {
        let root = self.profiles_root()?;
        let backup = profiles::unused(&to.join(format!("Cross-Com saves {}", profiles::stamp())));
        copy_saves(&root, &self.dir().join(SAVES), &backup)?;
        Ok(format!("Backed up to {}.", backup.display()))
    }

    /// Brings in game profiles from `from`: a backup made by [`Launcher::back_up_saves`] (its
    /// Cross-Com saves too), a profiles folder copied from another PC, one account's folder or
    /// one profile's ([`profiles::what_is`]). The profiles and saves there now are kept in the
    /// launcher's folder first. What to tell the player.
    pub fn restore_saves(&self, from: &Path) -> Result<String, String> {
        let root = self.profiles_root()?;
        let what = profiles::what_is(from).ok_or(
            "That folder has no game profiles in it. Choose a \"Cross-Com saves …\" backup, a profiles folder, or one account's folder from it (one with folders that have profile.dat in them).",
        )?;
        if profiles::overlaps(&root, from) {
            return Err("That's the game's own profiles folder, or in it: choose a backup, or profiles from another PC.".into());
        }
        let kept = profiles::unused(&self.dir().join(PROFILE_BACKUPS).join(format!("before restoring {}", profiles::stamp())));
        copy_saves(&root, &self.dir().join(SAVES), &kept)?;
        let account = profiles::import(&root, &what).map_err(|e| format!("Couldn't bring the profiles in: {e}"))?;
        if matches!(what, profiles::Import::All(_)) && from.join(BACKUP_SAVES).is_dir() {
            profiles::copy_dir(&from.join(BACKUP_SAVES), &self.dir().join(SAVES)).map_err(|e| format!("Couldn't put the saves back: {e}"))?;
        }
        let playing = self.game_dir().map(|dir| settings::client(&dir).username).unwrap_or_default();
        let then = match account {
            Some(account) if account == playing => format!("Your account plays {account}'s profile now."),
            Some(account) => format!("{account}'s profile is in the list: Use for my account plays it."),
            None => "To play one of them, Use for my account.".into(),
        };
        Ok(format!("Done. {then} What was there before is kept in the launcher's folder, in {PROFILE_BACKUPS}."))
    }

    /// What Settings › Saves says when the game was set up for another online service before
    /// Cross-Com (its DLLs kept), naming the domain they go to when they name one; empty when it
    /// wasn't.
    pub fn other_service(&self) -> String {
        let files = client::files().map(|f| f.to_vec()).unwrap_or_default();
        match self.game_dir().and_then(|dir| game::other_service(&dir, &files)) {
            None => String::new(),
            Some(game::OtherService { domain: Some(domain) }) => {
                format!("This game was set up for another online service ({domain}) before Cross-Com. ")
            }
            Some(_) => "This game was set up for another online service before Cross-Com. ".into(),
        }
    }

    /// Begins bringing progress over from another server: where it goes (the account on the
    /// server set up) and what to tell the player; the other online service's DLLs are put back
    /// in place of Cross-Com's for now, when the game had them.
    pub fn import_begin(&self) -> Result<(ImportTarget, String), String> {
        let dir = self.game_dir().ok_or("Set the game up first.")?;
        let config = settings::client(&dir);
        let server = config
            .server
            .clone()
            .filter(|s| !s.is_empty())
            .ok_or("Set up first: your progress goes into your account on the server you play on.")?;
        if config.username.is_empty() {
            return Err(format!("Set up first: your progress goes into your account on {server}, and there isn't one yet."));
        }
        let files = client::files().map(|f| f.to_vec()).unwrap_or_default();
        // Already running: it's looked at as it is (its files can't be changed under it).
        let said = if crosscom_launcher::progress::game_process().is_some() {
            "The game is running: have it in its main menu, signed in to the other server."
        } else if let Some(kept) = game::step_aside(&dir, &files)? {
            match kept {
                game::Kept::OtherService => {
                    "The game is set to play on the other online service for now (Play puts Cross-Com's client back). Start it the way you did there, sign in if it asks, and wait in its main menu."
                }
                game::Kept::GamesOwn => {
                    "Cross-Com's client is out of the game for now, so it plays the way it did before Cross-Com (Play puts it back). Start it the way you played on the other server (with its launcher, if it has one), sign in if it asks, and wait in its main menu."
                }
            }
        } else {
            "Start the game the way you play on the other server, sign in if it asks, and wait in its main menu."
        };
        crate::journal::note(&format!("Import: begun for {} on {server}: {said}", config.username));
        let target = ImportTarget {
            server,
            account: config.username,
            certificate: config.server_certificate.as_deref().and_then(crosscom_client_common::http::parse_fingerprint),
        };
        Ok((target, said.into()))
    }

    /// Why what the game holds can't be brought into `target`, if it can't: the game played on
    /// that same server (Cross-Com's client in, set up for it).
    pub fn import_refused(&self, target: &ImportTarget) -> Option<String> {
        let dir = self.game_dir()?;
        let files = client::files().map(|f| f.to_vec()).unwrap_or_default();
        let ours = client::files().is_some() && game::installed(&dir, &files) != Installed::No;
        let same = settings::client(&dir).server.is_some_and(|s| server::host(&s) == server::host(&target.server));
        (ours && same).then(|| {
            format!(
                "The game is playing on {} itself (Cross-Com's client is in it), so there's nothing to bring over. Close the game and press Bring my progress over… again: the launcher takes Cross-Com's client out for now. Then start the game the way you played on the other server, not with Play.",
                target.server
            )
        })
    }

    /// Starts the game as it is now, for the other server: nothing changed first.
    pub fn import_start_game(&self) -> Result<std::process::Child, String> {
        let prefs = self.prefs();
        let dir = prefs.game_dir.clone().filter(|d| game::is_game_dir(d)).ok_or("Set the game up first.")?;
        let exe = dir.join(if prefs.dx9 { game::EXE_DX9 } else { game::EXE_DX11 });
        #[cfg(windows)]
        let mut command = std::process::Command::new(&exe);
        #[cfg(windows)]
        command.current_dir(&dir);
        #[cfg(not(windows))]
        let mut command = crosscom_launcher::wine::command(&dir, &exe);
        command.spawn().map_err(|e| start_failed(&command, &e))
    }

    /// Brings `rows` (found in the game) into `target`, kept first in the launcher's folder
    /// ([`Launcher::keep_progress`]). What to tell the player.
    pub fn import_send(&self, target: &ImportTarget, rows: &[crosscom_launcher::progress::Row]) -> Result<String, String> {
        let identity = self.identity()?;
        self.keep_progress(target, rows)?;
        // The server's own certificate, as it was when the import began: the game's settings may
        // have been read since, set for another server.
        crosscom_client_common::http::pin(&target.server, target.certificate);
        let taken = server::import_progress(&target.server, &identity, rows)
            .map_err(|e| format!("{}. What the game held is kept in the launcher's folder, in {PROGRESS_BACKUPS}.", e.trim_end_matches('.')))?;
        Ok(format!(
            "Done: your progress is in {}'s account on {} ({taken} numbers). Close the game, then Play. A copy is kept in the launcher's folder, in {PROGRESS_BACKUPS}.",
            target.account, target.server
        ))
    }

    /// Keeps what the game held, before it's sent: in a new folder of [`PROGRESS_BACKUPS`], the
    /// rows found ([`crosscom_launcher::progress::backup`], `progress.json`) and a copy of the
    /// game's profiles and the client's saves as they are now. The folder.
    pub fn keep_progress(&self, target: &ImportTarget, rows: &[crosscom_launcher::progress::Row]) -> Result<PathBuf, String> {
        let name = format!("{} on {} {}", target.account, server::host(&target.server), profiles::stamp());
        let name: String = name.chars().map(|c| if c.is_alphanumeric() || " .-_()".contains(c) { c } else { '_' }).collect();
        let to = profiles::unused(&self.dir().join(PROGRESS_BACKUPS).join(name));
        std::fs::create_dir_all(&to).map_err(|e| format!("Couldn't keep a copy of your progress in {}: {e}", to.display()))?;
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
        let found = crosscom_launcher::progress::backup(&target.server, &target.account, i64::try_from(now).unwrap_or(0), rows);
        let text = serde_json::to_string_pretty(&found).map_err(|e| e.to_string())?;
        std::fs::write(to.join(PROGRESS_FILE), text).map_err(|e| format!("Couldn't keep a copy of your progress in {}: {e}", to.display()))?;
        crate::journal::note(&format!("Import: kept {} numbers in {}", rows.len(), to.display()));
        // The profiles too, where they're found; the rows are what matters, so not finding them
        // doesn't stop the import.
        match self.profiles_root() {
            Ok(root) => {
                crate::journal::note(&format!("Import: copying the profiles from {}", root.display()));
                match copy_saves(&root, &self.dir().join(SAVES), &to) {
                    Ok(()) => crate::journal::note("Import: profiles copied"),
                    Err(e) => crate::journal::note(&format!("Import: profiles not copied (the import goes on): {e}")),
                }
            }
            Err(e) => crate::journal::note(&format!("Import: no profiles to copy: {e}")),
        }
        Ok(to)
    }

    /// Opens the game's profiles folder.
    pub fn open_profiles(&self) -> Result<(), String> {
        let root = self.profiles_root()?;
        std::fs::create_dir_all(&root).map_err(|e| format!("Couldn't make {}: {e}", root.display()))?;
        open_folder(&root)
    }

    /// Opens the folder the game's logs are kept in.
    pub fn open_logs(&self) -> Result<(), String> {
        let dir = self.game_dir().ok_or("No game set up.")?;
        let logs = dir.join(crosscom_client_common::runs::DIR);
        std::fs::create_dir_all(&logs).map_err(|e| format!("Couldn't make {}: {e}", logs.display()))?;
        // explorer from the Windows folder, not whatever the bare name finds first.
        #[cfg(windows)]
        let opener = crosscom_launcher::windows_dirs::windows_program("explorer.exe")?;
        #[cfg(not(windows))]
        let opener = std::path::PathBuf::from("xdg-open");
        std::process::Command::new(opener)
            .arg(&logs)
            .spawn()
            .map_err(|e| format!("Couldn't open {}: {e}", logs.display()))?;
        Ok(())
    }

    /// Puts the game's own files back (Cross-Com's client comes out of it).
    pub fn restore(&self) -> Result<String, String> {
        let dir = self.game_dir().ok_or("No game set up.")?;
        game::restore(&dir)?;
        Ok("The game's own files are back. To play on Cross-Com again, go to Play: the setup shows there.".into())
    }
}

/// The client's saves (`crosscom_client_common::saves`), in the launcher's folder.
const SAVES: &str = "Saves";
/// Where profiles replaced or restored over are kept, in the launcher's folder.
pub const PROFILE_BACKUPS: &str = "Profile backups";
/// Where what the game held is kept each time progress is brought over, in the launcher's folder,
/// and the file in each.
pub const PROGRESS_BACKUPS: &str = "Progress backups";
const PROGRESS_FILE: &str = "progress.json";
/// A backup's folders: the game's profiles, and the client's saves.
const BACKUP_PROFILES: &str = "profiles";
const BACKUP_SAVES: &str = "Cross-Com saves";

/// Where progress brought over from another server goes: the server set up as the import
/// began, and the account there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportTarget {
    pub server: String,
    pub account: String,
    /// The server's own HTTPS certificate, for one with no other (a join code's).
    pub certificate: Option<crosscom_client_common::http::Fingerprint>,
}

/// A game profile, as Settings › Saves lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileView {
    /// The account it was played with (its folder).
    pub account: String,
    /// Its name in the game.
    pub name: String,
    /// When it was last played (Unix time).
    pub played: Option<u64>,
    pub campaign: bool,
    /// The game plays it now.
    pub current: bool,
}

/// Copies the game's profiles in `profiles` and the client's saves in `saves` into `to`.
fn copy_saves(profiles: &Path, saves: &Path, to: &Path) -> Result<(), String> {
    if profiles.is_dir() {
        profiles::copy_dir(profiles, &to.join(BACKUP_PROFILES)).map_err(|e| format!("Couldn't copy the profiles: {e}"))?;
    }
    if saves.is_dir() {
        profiles::copy_dir(saves, &to.join(BACKUP_SAVES)).map_err(|e| format!("Couldn't copy the saves: {e}"))?;
    }
    Ok(())
}

/// Opens `dir` in File Explorer.
fn open_folder(dir: &Path) -> Result<(), String> {
    #[cfg(windows)]
    let opener = crosscom_launcher::windows_dirs::windows_program("explorer.exe")?;
    #[cfg(not(windows))]
    let opener = std::path::PathBuf::from("xdg-open");
    std::process::Command::new(opener)
        .arg(dir)
        .spawn()
        .map_err(|e| format!("Couldn't open {}: {e}", dir.display()))?;
    Ok(())
}

fn client_state(dir: Option<&Path>) -> ClientState {
    match (dir, client::files()) {
        (None, _) => ClientState::NoGame,
        (Some(dir), Some(files)) => match game::installed(dir, &files) {
            Installed::No if game::stepped_aside(dir) => ClientState::Aside,
            Installed::No => ClientState::No,
            Installed::Yes => ClientState::Yes,
            Installed::Other => ClientState::Update,
        },
        (Some(dir), None) if game::CLIENT_DLLS.iter().all(|d| dir.join(format!("{d}.orig")).is_file()) => ClientState::Yes,
        (Some(_), None) => ClientState::No,
    }
}

/// The game's folder, found on its own, if it can be.
#[must_use]
pub fn find_game() -> Option<PathBuf> {
    game::find(&game::candidates())
}

/// Whether `dir` (chosen by the player) holds the game.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn check_game(dir: &Path) -> Result<(), String> {
    if game::is_game_dir(dir) {
        Ok(())
    } else {
        Err("That folder doesn't hold the game: choose the one with \"Future Soldier DX11.exe\" in it.".into())
    }
}

/// Signs `identity` in to its account on `host`, or, when it has none there, makes the account
/// `name` (with the sign-up `code`, if the server has one): the account, with the game token the
/// game signs in with, and whether it was made.
fn account(host: &str, identity: &identity::Identity, name: &str, code: &str) -> Result<(server::Account, bool), String> {
    if let Some(account) = server::key_login(host, identity)? {
        return Ok((account, false));
    }
    if let Some(missing) = name_missing(name) {
        return Err(missing.into());
    }
    server::sign_up(host, identity, name, code).map(|account| (account, true))
}

/// One line of Play's checklist: what's checked, how it stands ("good", "warn", "bad" or
/// "muted"), and what it means.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    pub label: &'static str,
    pub value: String,
    pub tone: &'static str,
    pub detail: String,
    /// The button that fixes it ("" for none).
    pub action: &'static str,
}

/// Play's checklist for the game in `dir`: the firewall rules, the port forward, and how other
/// players reached the last game (what the client wrote, see `crosscom_client_net::keep`).
/// Asks Windows about the firewall rules: off the window's thread. On Linux there's no firewall
/// line: Linux desktops don't block a game's incoming UDP unless their user set it up.
#[must_use]
pub fn checklist(dir: &Path, port_forwarding: bool, now: u64) -> Vec<Check> {
    let last = last_connection(dir);
    let firewall = if !cfg!(windows) {
        None
    } else if let crosscom_launcher::firewall::Wall::Off(why) = crosscom_launcher::firewall::state() {
        Some(Check {
            label: "Firewall",
            value: "Off".into(),
            tone: "muted",
            detail: format!("Windows Firewall is off ({why}): it doesn't stop other players reaching your game."),
            action: "",
        })
    } else {
        Some(firewall_check(crosscom_launcher::firewall::game_allowed(dir), last.as_ref(), now))
    };
    let forwarding = if port_forwarding {
        Check {
            label: "Port forwarding",
            value: "On".into(),
            tone: "good",
            detail: "Asked of your router (UPnP, PCP or NAT-PMP) while the game runs.".into(),
            action: "",
        }
    } else {
        Check {
            label: "Port forwarding",
            value: "Off".into(),
            tone: "muted",
            detail: "Turned off in Settings › Network.".into(),
            action: "",
        }
    };
    firewall.into_iter().chain([forwarding, connection_check(last.as_ref(), now)]).collect()
}

/// How long the server's check of the last game counts for the Firewall line: Windows' rules or
/// the router may have changed since.
const CHECK_FRESH: u64 = 24 * 3600;

/// The Firewall line: whether the launcher's rules for the game are there (`rules`), and what the
/// server found in the last game, which says whether other players get in whatever the rules say.
///
/// - The server reached the game from the internet (not from this network: a server hosted here
///   can't): Windows isn't stopping it, with the rules there or not (the player allowed it when
///   Windows asked, or another rule does).
/// - The router forwards the game's port and the server's packet still didn't come in: something
///   is stopping it. Not said to be Windows: another firewall or a security program do it too.
/// - Anything else says only whether the rules are there. A game's check older than a day, or
///   one from a server on this network, says nothing about Windows.
fn firewall_check(rules: bool, last: Option<&crosscom_client_net::keep::Connection>, now: u64) -> Check {
    let fresh = last.filter(|c| !c.beside && now.saturating_sub(c.at) <= CHECK_FRESH);
    let age = fresh.map(|c| ago(now.saturating_sub(c.at)));
    let reached = fresh.is_some_and(|c| c.open == Some(true));
    let refused = fresh.is_some_and(|c| c.open == Some(false) && c.forward.is_some());
    let age = age.unwrap_or_default();
    match (rules, reached, refused) {
        (true, true, _) => Check {
            label: "Firewall",
            value: "Open · confirmed".into(),
            tone: "good",
            detail: format!("The server reached your game from the internet in your last game ({age}), so Windows lets other players in."),
            action: "",
        },
        (false, true, _) => Check {
            label: "Firewall",
            value: "Not needed · open anyway".into(),
            tone: "good",
            detail: format!("The server reached your game from the internet in your last game ({age}), so Windows isn't stopping other players."),
            action: "",
        },
        (true, false, true) => Check {
            label: "Firewall",
            value: "Rules added · still blocked".into(),
            tone: "warn",
            detail: format!(
                "Your router forwards the game's port, but the server couldn't reach your game in your last game ({age}). Something else may be stopping it: another firewall or a security program. Allow the game's two exes (UDP) in it."
            ),
            action: "",
        },
        (true, false, false) => Check {
            label: "Firewall",
            value: "Rules added".into(),
            tone: "good",
            detail: "The launcher's rules for your game are in Windows Firewall. The server's check after your next game says whether other players get in.".into(),
            action: "",
        },
        (false, false, _) => Check {
            label: "Firewall",
            value: "Rules missing".into(),
            tone: "warn",
            detail: "Windows may stop other players reaching your game. Allow adds the rules (Windows asks first).".into(),
            action: "Allow",
        },
    }
}

/// The checklist's line for the last game's connection.
fn connection_check(last: Option<&crosscom_client_net::keep::Connection>, now: u64) -> Check {
    use crosscom_client_net::keep::Reachable;
    let label = "Last game";
    let Some(c) = last.filter(|c| c.reachable() != Reachable::Checking) else {
        return Check {
            label,
            value: "Not checked yet".into(),
            tone: "muted",
            detail: "The server checks who can reach your game during your next game.".into(),
            action: "",
        };
    };
    let r = c.reachable();
    let tone = match r {
        Reachable::Open | Reachable::Forwarded => "good",
        Reachable::Moderate => "warn",
        _ => "bad",
    };
    Check {
        label,
        value: format!("{} · {}", r.title(), ago(now.saturating_sub(c.at))),
        tone,
        detail: r.advice().into(),
        action: "",
    }
}

/// "5 min ago".
fn ago(secs: u64) -> String {
    match secs {
        0..=119 => "just now".into(),
        120..=7199 => format!("{} min ago", secs / 60),
        7200..=172_799 => format!("{} h ago", secs / 3600),
        _ => format!("{} days ago", secs / 86400),
    }
}

/// Lets the game in `dir` (and this launcher's connection test) through Windows Firewall, asking
/// Windows for permission: what Play's Firewall card's Allow does. What to tell the player.
pub fn allow_firewall(dir: &Path) -> String {
    use crosscom_launcher::firewall::Outcome;
    match crosscom_launcher::firewall::ensure(dir) {
        Outcome::Present | Outcome::Added => "The game is let through Windows Firewall.".into(),
        Outcome::Off(why) => format!("Windows Firewall is off ({why}): it doesn't stop other players reaching your game."),
        Outcome::Declined => "Windows Firewall wasn't changed: Windows asks again the first time you play online.".into(),
        Outcome::Failed(why) => format!("Couldn't let the game through Windows Firewall: {why}"),
    }
}

/// Whether finishing Setup in `dir` will ask Windows for permission (the firewall rules aren't
/// all there), so the launcher says why first.
#[must_use]
pub fn firewall_would_ask(dir: &Path) -> bool {
    game::is_game_dir(dir) && crosscom_launcher::firewall::ensure_would_ask(dir)
}

/// What the connection test found, and what the game's own check found in its last game.
#[derive(Debug, Clone)]
pub struct ConnectionTest {
    pub report: crosscom_client_net::check::Report,
    /// A line about the last game's connection, when there's one to give.
    pub last_game: Option<String>,
}

/// What the client wrote of the last game's connection, in the game's folder `dir`.
fn last_connection(dir: &Path) -> Option<crosscom_client_net::keep::Connection> {
    let file = std::fs::read(dir.join(crosscom_client_net::keep::STATUS_FILE)).ok()?;
    serde_json::from_slice(&file).ok()
}

/// The connection test's line about the last game: the game's own check, the one that says
/// whether Windows lets other players in to the game. None before a game has been checked.
fn last_game_line(last: Option<&crosscom_client_net::keep::Connection>, now: u64) -> Option<String> {
    let c = last.filter(|c| c.reachable() != crosscom_client_net::keep::Reachable::Checking)?;
    let check = connection_check(Some(c), now);
    Some(format!("Your last game: {}. {}", check.value, check.detail))
}

/// Whether a connection test run without the launcher's firewall rule calls for it: the router
/// agreed to forward, and the server's packet didn't come in through it, with Windows Firewall
/// on and no rule for the launcher. A test that passed, or that found nothing to forward (the
/// server on this network, or a router that doesn't answer), needs no rule.
#[must_use]
pub fn test_needs_firewall(report: &crosscom_client_net::check::Report) -> bool {
    report.forward_works == Some(false) && crosscom_launcher::firewall::ensure_launcher_would_ask()
}

/// What to add to setup's message about the firewall rules.
fn firewall_note(outcome: crosscom_launcher::firewall::Outcome) -> String {
    use crosscom_launcher::firewall::Outcome;
    match outcome {
        Outcome::Present | Outcome::Added | Outcome::Off(_) => String::new(),
        Outcome::Declined => " The game wasn't let through Windows Firewall: when Windows asks, the first time you play online, allow it.".into(),
        Outcome::Failed(why) => format!(" The game couldn't be let through Windows Firewall ({why}): when Windows asks, the first time you play online, allow it."),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn about_opens_only_its_own_plain_links() {
        for id in ["source", "releases", "issues", "profile", "sister", "upstream", "phoenix", "grobackend", "prudp", "kofi"] {
            let url = about_link(id).unwrap();
            assert!(url.starts_with("https://"), "{id}");
            assert!(!url.contains(',') && !url.contains(' '), "{id}");
        }
        assert_eq!(about_link("file"), None);
        for bad in [
            "http://example.org",
            "https://",
            "https://user@example.org",
            "https://a.org/x,y",
            "file:///c:/x",
            "https://a.org/\\x",
        ] {
            assert!(open_url(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn checks_a_new_accounts_name() {
        assert_eq!(name_missing("Kozak"), None);
        assert_eq!(name_missing(" Kozak "), None, "trimmed, as it's sent");
        assert!(name_missing("Ko zak").unwrap().contains("name"));
        assert!(name_missing("").unwrap().contains("name"));
        assert!(name_ok("a.b-c_9") && !name_ok(&"x".repeat(33)));
    }

    #[test]
    fn ready_once_everything_is_set() {
        let info = Info {
            game_dir: Some("C:/Games/GRFS".into()),
            client: ClientState::Yes,
            carries_client: true,
            server: Some(server::COMMUNITY.into()),
            server_certificate: None,
            account: Some("Kozak".into()),
            skip_intro: true,
            dx9: false,
            overlay: true,
            overlay_key: "F5".into(),
            fov_scale: 100,
            min_players: DEFAULT_MIN_PLAYERS,
            send_logs: true,
            port_forwarding: true,
            punkbuster_off: false,
            dlc: Vec::new(),
            languages: Vec::new(),
            language: String::new(),
        };
        assert!(info.ready());
        assert!(
            Info {
                client: ClientState::Update,
                ..info.clone()
            }
            .ready(),
            "Play brings it up to date"
        );
        assert!(!Info {
            client: ClientState::No,
            ..info.clone()
        }
        .ready());
        assert!(!Info { account: None, ..info.clone() }.ready());
        let no_packs = dlc::PACKS.iter().map(|&p| (p, dlc::State::Missing)).collect();
        assert!(Info { dlc: no_packs, ..info }.ready(), "missing packs only warn: Play still goes");
    }
}

#[cfg(test)]
mod checklist_tests {
    use crosscom_client_net::keep::Connection;

    use super::*;

    #[test]
    fn the_last_games_connection() {
        assert_eq!(connection_check(None, 1000).value, "Not checked yet");
        let open = Connection {
            nat: "consistent".into(),
            forward: Some("UPnP 203.0.113.7:2346".into()),
            open: Some(true),
            at: 1000,
            beside: false,
        };
        let c = connection_check(Some(&open), 1000 + 600);
        assert_eq!((c.value.as_str(), c.tone), ("Open · 10 min ago", "good"));
        let strict = Connection {
            nat: "symmetric".into(),
            forward: None,
            open: Some(false),
            at: 0,
            beside: false,
        };
        assert_eq!(connection_check(Some(&strict), 3 * 86400).tone, "bad");
        let unchecked = Connection { open: None, ..strict };
        assert_eq!(connection_check(Some(&unchecked), 10).value, "Not checked yet");
        // Hosting from the launcher: forwarded, which the server on this network can't check.
        let hosting = Connection {
            nat: "consistent".into(),
            forward: Some("UPnP 203.0.113.7:2346".into()),
            open: None,
            at: 1000,
            beside: true,
        };
        let c = connection_check(Some(&hosting), 1000 + 60);
        assert_eq!((c.value.as_str(), c.tone), ("Forwarded · just now", "good"));
        assert!(c.detail.contains("a friend joining is the test"), "{}", c.detail);
    }

    #[test]
    fn the_connection_test_gives_the_last_games_check_beside_its_own() {
        let open = Connection {
            nat: "consistent".into(),
            forward: Some("UPnP 203.0.113.7:2346".into()),
            open: Some(true),
            at: 1000,
            beside: false,
        };
        assert_eq!(
            last_game_line(Some(&open), 1000 + 600).as_deref(),
            Some("Your last game: Open · 10 min ago. Any player can join the matches you host.")
        );
        assert_eq!(last_game_line(None, 5), None, "no game checked yet");
        assert_eq!(
            last_game_line(
                Some(&Connection {
                    open: None,
                    forward: None,
                    ..open
                }),
                5
            ),
            None,
            "still checking"
        );
    }

    #[test]
    fn the_firewall_line_follows_what_the_server_found_in_the_last_game() {
        use crosscom_client_net::keep::Connection;
        let at = 100_000;
        let now = at + 2 * 3600;
        let reached = Connection {
            nat: "consistent".into(),
            forward: None,
            open: Some(true),
            at,
            beside: false,
        };
        let refused = Connection {
            open: Some(false),
            forward: Some("UPnP 203.0.113.7:2346".into()),
            ..reached.clone()
        };
        let show = |rules: bool, last: Option<&Connection>, now: u64| {
            let c = firewall_check(rules, last, now);
            (c.value, c.tone, c.action)
        };
        let line = |v: &str, t: &'static str, a: &'static str| (v.to_owned(), t, a);

        // The server got in: confirmed with the rules there, not needed without.
        assert_eq!(show(true, Some(&reached), now), line("Open · confirmed", "good", ""));
        assert_eq!(show(false, Some(&reached), now), line("Not needed · open anyway", "good", ""));
        assert!(firewall_check(true, Some(&reached), now).detail.contains("2 h ago"));

        // The router forwards and the server still didn't get in: something else stops it.
        assert_eq!(show(true, Some(&refused), now), line("Rules added · still blocked", "warn", ""));
        assert!(!firewall_check(true, Some(&refused), now).detail.contains("Windows is"));
        assert_eq!(show(false, Some(&refused), now), line("Rules missing", "warn", "Allow"));

        // Nothing tested: only whether the rules are there.
        let not_forwarded = Connection { forward: None, ..refused.clone() };
        let tests = [
            ("none", None),
            ("still checking", Some(Connection { open: None, ..reached.clone() })),
            ("refused without a forward: the router, not Windows", Some(not_forwarded)),
            // A server hosted here can't check from outside: nothing says Windows lets players in.
            ("beside", Some(Connection { beside: true, ..reached.clone() })),
            ("beside, refused", Some(Connection { beside: true, ..refused.clone() })),
        ];
        for (why, last) in tests {
            assert_eq!(show(true, last.as_ref(), now), line("Rules added", "good", ""), "{why}");
            assert_eq!(show(false, last.as_ref(), now), line("Rules missing", "warn", "Allow"), "{why}");
        }

        // A day old says nothing: the rules or the router may have changed.
        for old in [&reached, &refused] {
            let later = at + CHECK_FRESH + 1;
            assert_eq!(show(true, Some(old), later), line("Rules added", "good", ""));
            assert_eq!(show(false, Some(old), later), line("Rules missing", "warn", "Allow"));
            assert_ne!(show(true, Some(old), at + CHECK_FRESH).0, "Rules added", "the day's last second still counts");
        }
    }
}

#[cfg(test)]
mod identity_tests {
    use super::*;

    #[test]
    fn another_pcs_identity_asks_before_replacing_this_ones() {
        let dir = std::env::temp_dir().join(format!("cc-identity-test-{}", std::process::id()));
        let l = Launcher::new(dir.join("launcher.toml"));
        let mine = l.identity_short().unwrap();
        assert_eq!(l.identity_short().unwrap(), mine, "made once");
        let same = l.identity_export().unwrap();
        assert!(matches!(l.use_identity(&same, false), Ok(Imported::Done(_))), "the same one: nothing to ask");

        let other = identity::Identity::generate();
        let text = identity::export(&other);
        let asked = l.use_identity(&text, false).unwrap();
        assert_eq!(
            asked,
            Imported::Confirm {
                current: mine.clone(),
                new: identity::short(&other)
            }
        );
        assert_eq!(l.identity_short().unwrap(), mine, "nothing changed before it's confirmed");
        let Imported::Done(said) = l.use_identity(&text, true).unwrap() else { panic!("used") };
        assert!(said.contains(&identity::short(&other)) && said.contains("kept"), "{said}");
        assert_eq!(l.identity_short().unwrap(), identity::short(&other));
        assert!(l.use_identity("my password", false).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

#[cfg(test)]
mod progress_backup_tests {
    use super::*;

    #[test]
    fn what_the_game_held_is_kept_before_its_sent_and_reads_back() {
        let dir = std::env::temp_dir().join(format!("cc-progress-test-{}", std::process::id()));
        let l = Launcher::new(dir.join("launcher.toml"));
        let target = ImportTarget {
            server: "https://grfs-test.jdevwebb.net".into(),
            account: "Ko/zak".into(),
            certificate: None,
        };
        let rows = vec![crosscom_launcher::progress::Row {
            kind: 1,
            board: 2,
            keys: vec![0],
            column: 4,
            value: 80i32.to_le_bytes().to_vec(),
        }];
        let first = l.keep_progress(&target, &rows).unwrap();
        let second = l.keep_progress(&target, &rows).unwrap();
        assert_ne!(first, second, "each import keeps its own");
        assert!(first.starts_with(dir.join(PROGRESS_BACKUPS)));
        let name = first.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.starts_with("Ko_zak on grfs-test.jdevwebb.net "), "{name}");
        let text = std::fs::read_to_string(first.join(PROGRESS_FILE)).unwrap();
        assert_eq!(crosscom_launcher::progress::from_backup(&text), Ok(rows));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
