//! Membership of a network: this server joins a coordinator with the network's join token,
//! reports in every 30 seconds, and when the answer says to move to a release, asks its root
//! updater (`self_update`), which checks the release against the release key. The coordinator
//! only says which release and when; it can't supply code.
//!
//! Joining happens once. The secret it gives is kept in `coordinator-credentials` beside the
//! database, with the coordinator's address and this server's id, readable by the server alone;
//! the token isn't needed again. The token alone never takes back an id that has joined: a server
//! that lost its secret is let in again once the network's admin runs `reset-server` for it. The
//! secret is only ever sent over HTTPS, or to this machine.
//!
//! Linux servers only: a Windows server isn't a member (it updates itself as it starts).

use std::io::Read as _;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use std::time::Instant;

use serde_json::json;
use serde_json::Value;
use slog::info;
use slog::warn;
use slog::Logger;

use crate::clients;
use crate::self_update;

/// How often the server reports in.
pub const EVERY: Duration = Duration::from_secs(30);
/// A release the server was told to move to isn't asked of the updater again for this long.
const ASK_AGAIN_AFTER: Duration = Duration::from_secs(3600);
/// The most of an answer that's read.
const MAX_ANSWER: u64 = 4096;

/// What membership needs from the settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    /// The coordinator's address, such as `https://coordinator.example`.
    pub url: String,
    /// The network's join token, to join the first time.
    pub token: Option<String>,
    /// This server's name in the network.
    pub id: String,
    /// Where the secret is kept.
    pub credentials: PathBuf,
    /// Whether it takes updates (`auto_update`).
    pub auto_update: bool,
    pub update_dir: PathBuf,
    pub update_status: PathBuf,
}

/// The server's id from its public address when none is set: letters, digits and hyphens.
#[must_use]
pub fn default_id(public_address: &str) -> String {
    let id: String = public_address.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).take(64).collect();
    id.trim_matches('-').to_owned()
}

/// Whether the secret may be sent to `url`: HTTPS, or this machine.
#[must_use]
pub fn url_ok(url: &str) -> bool {
    if url.ends_with('/') || url.contains(['?', '#', ' ']) {
        return false;
    }
    if let Some(rest) = url.strip_prefix("https://") {
        return !rest.is_empty() && !rest.contains('@');
    }
    let Some(rest) = url.strip_prefix("http://") else { return false };
    // The host is the whole authority up to its port: nothing before it (no user@) or after it.
    let authority = rest.split('/').next().unwrap_or_default();
    let host = match authority.strip_prefix('[') {
        Some(v6) => v6.split_once(']').map(|(h, port)| (if port.is_empty() || port.starts_with(':') { h } else { "" }, port)),
        None => Some(authority.split_once(':').map_or((authority, ""), |(h, p)| (h, p))),
    };
    host.is_some_and(|(h, port)| matches!(h, "127.0.0.1" | "localhost" | "::1") && port.strip_prefix(':').unwrap_or(port).bytes().all(|b| b.is_ascii_digit()))
}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(10)))
        .http_status_as_error(false)
        .max_redirects(0)
        .user_agent(concat!("crosscom-server/", env!("CARGO_PKG_VERSION")))
        .build()
        .into()
}

/// POSTs `body` and gives the status and the start of the answer.
fn post(agent: &ureq::Agent, url: &str, bearer: Option<&str>, body: &Value) -> Result<(u16, String), String> {
    let mut request = agent.post(url).header("Content-Type", "application/json");
    if let Some(secret) = bearer {
        request = request.header("Authorization", format!("Bearer {secret}"));
    }
    let mut response = request.send(body.to_string()).map_err(|e| e.to_string())?;
    let status = response.status().as_u16();
    let mut text = String::new();
    response.body_mut().as_reader().take(MAX_ANSWER).read_to_string(&mut text).map_err(|e| e.to_string())?;
    Ok((status, text))
}

/// The release the answer says to move to, and whether it's going back.
#[must_use]
pub fn told(answer: &str) -> Option<(String, bool)> {
    let v: Value = serde_json::from_str(answer).ok()?;
    let update = v.get("update")?;
    Some((
        update.get("version")?.as_str()?.to_owned(),
        update.get("rollback").and_then(Value::as_bool).unwrap_or(false),
    ))
}

/// What a heartbeat says.
#[must_use]
pub fn beat(auto_update: bool, players: u32, status: Option<&self_update::Status>) -> Value {
    let mut beat = json!({ "version": clients::RELEASE, "auto_update": auto_update, "players_online": players });
    if let Some(s) = status {
        beat["updater"] = json!({ "state": s.state, "version": s.version, "at": s.at });
    }
    beat
}

fn error_of(body: &str) -> String {
    serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| v.get("error")?.as_str().map(str::to_owned))
        .unwrap_or_else(|| body.chars().take(120).collect())
}

/// The secret kept for this coordinator and id, if there is one.
fn load(settings: &Settings) -> Option<String> {
    let text = std::fs::read_to_string(&settings.credentials).ok()?;
    let mut lines = text.lines();
    let (url, id, secret) = (lines.next()?, lines.next()?, lines.next()?);
    (url == settings.url && id == settings.id && !secret.is_empty()).then(|| secret.to_owned())
}

fn save(settings: &Settings, secret: &str) -> Result<(), String> {
    let temp = settings.credentials.with_extension("tmp");
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let written = options.open(&temp).and_then(|mut f| {
        std::io::Write::write_all(&mut f, format!("{}\n{}\n{secret}\n", settings.url, settings.id).as_bytes())?;
        f.sync_all()
    });
    written
        .and_then(|()| std::fs::rename(&temp, &settings.credentials))
        .map_err(|e| format!("couldn't keep the secret in {}: {e}", settings.credentials.display()))
}

/// One server's membership, step by step.
pub struct Member {
    settings: Settings,
    agent: ureq::Agent,
    secret: Option<String>,
    /// The secret the coordinator last refused, kept (and in the file) until a join replaces it:
    /// a join sends it, so if the refusal was a passing one the secret still proves who this is.
    refused: Option<String>,
    asked: Option<(String, Instant)>,
    /// What went wrong last, so a steady failure is said once.
    trouble: Option<String>,
}

impl Member {
    #[must_use]
    pub fn new(settings: Settings) -> Self {
        let secret = load(&settings);
        Self {
            settings,
            agent: agent(),
            secret,
            refused: None,
            asked: None,
            trouble: None,
        }
    }

    fn problem(&mut self, logger: &Logger, what: String) {
        if self.trouble.as_deref() != Some(what.as_str()) {
            warn!(logger, "Coordinator: {what}");
            self.trouble = Some(what);
        }
    }

    /// Joins with the token, and the secret the coordinator last refused if there is one: a
    /// coordinator that still knows it gives a new one for it; otherwise the id can be taken
    /// again only after the network's admin resets it.
    fn join(&mut self, logger: &Logger) -> Result<(), String> {
        let id = &self.settings.id;
        let token = self.settings.token.as_deref().ok_or_else(|| {
            format!("this server has no secret the coordinator takes and no join token (coordinator_token): ask the network's admin for the token, and to run `crosscom-coordinator reset-server {id}` if {id} joined before")
        })?;
        let url = format!("{}/v1/join", self.settings.url);
        let (status, body) = post(&self.agent, &url, self.refused.as_deref(), &json!({ "token": token, "server_id": id }))?;
        if status == 409 {
            return Err(format!(
                "joining as {id} was refused: that id is a member already, and this server hasn't its secret. If this is that server, ask the network's admin to run `crosscom-coordinator reset-server {id}` (it joins again by itself after that)"
            ));
        }
        if status != 200 {
            return Err(format!("joining as {id} was refused ({status}): {}", error_of(&body)));
        }
        let secret = serde_json::from_str::<Value>(&body)
            .ok()
            .and_then(|v| v.get("secret")?.as_str().map(str::to_owned))
            .ok_or("the coordinator's answer to joining made no sense")?;
        save(&self.settings, &secret)?;
        info!(logger, "Joined the network at {} as {}", self.settings.url, self.settings.id);
        self.secret = Some(secret);
        self.refused = None;
        Ok(())
    }

    /// Reports in once (joining first when it has to), and acts on what it's told.
    pub fn step(&mut self, logger: &Logger, players: u32) {
        if self.secret.is_none() {
            if let Err(e) = self.join(logger) {
                return self.problem(logger, e);
            }
        }
        let Some(secret) = self.secret.clone() else { return };
        let status = self_update::status(&self.settings.update_status);
        let url = format!("{}/v1/heartbeat", self.settings.url);
        let (code, body) = match post(&self.agent, &url, Some(&secret), &beat(self.settings.auto_update, players, status.as_ref())) {
            Ok(r) => r,
            Err(e) => return self.problem(logger, format!("couldn't reach {}: {e}", self.settings.url)),
        };
        match code {
            200 => {
                self.trouble = None;
                if let Some((version, rollback)) = told(&body) {
                    self.told_to_update(logger, &version, rollback, players);
                }
            }
            // It doesn't take this secret (the admin reset or removed the server, or a new
            // database): join again, if there's a token. The secret is kept until a join gives a
            // new one.
            401 => {
                self.refused = self.secret.take();
                self.problem(logger, "the coordinator doesn't take this server's secret: joining again".into());
            }
            429 => {}
            c => self.problem(logger, format!("the heartbeat was refused ({c}): {}", error_of(&body))),
        }
    }

    fn told_to_update(&mut self, logger: &Logger, version: &str, rollback: bool, players: u32) {
        if !self.settings.auto_update {
            return self.problem(logger, format!("told to move to {version}, but auto_update is off"));
        }
        // The coordinator's count is up to 30 s old: a rollback goes at once, an update waits for
        // nobody to be on the server now (the next report asks again).
        if players > 0 && !rollback {
            return;
        }
        if self.asked.as_ref().is_some_and(|(v, at)| v == version && at.elapsed() < ASK_AGAIN_AFTER) {
            return;
        }
        let checked = self_update::check_version(version, clients::RELEASE, rollback);
        match checked.and_then(|v| self_update::request(&self.settings.update_dir, &v)) {
            Ok(path) => {
                info!(logger, "The coordinator says to move to {version}: asked the updater ({})", path.display());
                self.asked = Some((version.to_owned(), Instant::now()));
            }
            Err(e) => self.problem(logger, format!("told to move to {version}, but {e}")),
        }
    }
}

/// Reports in for good, every [`EVERY`].
pub fn run(logger: &Logger, settings: Settings, players: impl Fn() -> u32) {
    info!(logger, "Member of the network at {} as {}", settings.url, settings.id);
    let mut member = Member::new(settings);
    loop {
        member.step(logger, players());
        std::thread::sleep(EVERY);
    }
}

/// The settings for membership, or why this server isn't a member.
pub fn settings(config: &crate::config::Config) -> Result<Option<Settings>, String> {
    let Some(url) = config.coordinator.as_deref().map(str::trim).filter(|u| !u.is_empty()) else {
        return Ok(None);
    };
    if !url_ok(url) {
        return Err(format!(
            "coordinator {url:?} must be https://… (or http://127.0.0.1…), with no trailing slash: the server's secret goes there"
        ));
    }
    let id = config.server_id.clone().unwrap_or_else(|| default_id(&config.public_address));
    if !id_ok(&id) {
        return Err(format!("server_id {id:?} must be 1-64 letters, digits and hyphens"));
    }
    let dir = config.database.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    Ok(Some(Settings {
        url: url.to_owned(),
        token: config.coordinator_token.clone().filter(|t| !t.is_empty()),
        id,
        credentials: dir.join("coordinator-credentials"),
        auto_update: config.auto_update,
        update_dir: config.update_dir.clone(),
        update_status: config.update_status.clone(),
    }))
}

#[must_use]
pub fn id_ok(id: &str) -> bool {
    (1..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

#[cfg(test)]
mod tests {
    use std::io::BufRead as _;
    use std::io::Write as _;
    use std::sync::Arc;
    use std::sync::Mutex;

    use super::*;

    fn quiet() -> Logger {
        Logger::root(slog::Discard, slog::o!())
    }

    /// A coordinator that answers the requests it gets, in turn, and keeps them.
    fn fake(answers: Vec<(u16, &'static str)>) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        std::thread::spawn(move || {
            for (status, body) in answers {
                let Ok((stream, _)) = listener.accept() else { return };
                let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
                let mut head = String::new();
                let mut length = 0usize;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if line == "\r\n" || line.is_empty() {
                        break;
                    }
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = v.trim().parse().unwrap();
                    }
                    head.push_str(&line);
                }
                let mut payload = vec![0; length];
                std::io::Read::read_exact(&mut reader, &mut payload).unwrap();
                log.lock().unwrap().push(format!("{head}\n{}", String::from_utf8_lossy(&payload)));
                let mut stream = stream;
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        (url, seen)
    }

    fn settings(dir: &Path, url: &str, token: Option<&str>, auto_update: bool) -> Settings {
        Settings {
            url: url.to_owned(),
            token: token.map(str::to_owned),
            id: "eu1".into(),
            credentials: dir.join("coordinator-credentials"),
            auto_update,
            update_dir: dir.to_owned(),
            update_status: dir.join("none"),
        }
    }

    #[test]
    fn it_joins_once_reports_in_and_asks_the_updater_when_told() {
        let dir = tempfile::tempdir().unwrap();
        let (url, seen) = fake(vec![
            (200, r#"{"secret":"s3cret"}"#),
            (200, r#"{}"#),
            (200, r#"{"update":{"version":"99.0.0","rollback":false}}"#),
        ]);
        let mut m = Member::new(settings(dir.path(), &url, Some("tok"), true));
        // It joins and reports in at its first step; nothing is asked of the updater yet.
        m.step(&quiet(), 3);
        assert!(!dir.path().join("update-request").exists(), "nothing was asked yet");
        m.step(&quiet(), 0);
        let seen = seen.lock().unwrap();
        assert!(
            seen[0].starts_with("POST /v1/join") && seen[0].contains(r#""token":"tok""#) && seen[0].contains(r#""server_id":"eu1""#),
            "{}",
            seen[0]
        );
        assert!(
            seen[1].starts_with("POST /v1/heartbeat") && seen[1].to_lowercase().contains("authorization: bearer s3cret"),
            "{}",
            seen[1]
        );
        assert!(
            seen[1].contains(r#""players_online":3"#) && seen[1].contains(r#""auto_update":true"#) && seen[1].contains(clients::RELEASE),
            "{}",
            seen[1]
        );
        assert!(!seen[1].contains("tok\""), "the token isn't sent again");
        assert_eq!(std::fs::read_to_string(dir.path().join("update-request")).unwrap(), "99.0.0\n");
        // The secret is kept for the next start, without the token.
        let again = Member::new(settings(dir.path(), &url, None, true));
        assert_eq!(again.secret.as_deref(), Some("s3cret"));
        #[cfg(unix)]
        assert_eq!(
            std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(dir.path().join("coordinator-credentials")).unwrap().permissions()) & 0o777,
            0o600
        );
        // Another coordinator or id isn't this one's secret.
        assert_eq!(Member::new(settings(dir.path(), "https://other.example", None, true)).secret, None);
    }

    #[test]
    fn it_isnt_moved_without_auto_update_or_to_something_older() {
        let dir = tempfile::tempdir().unwrap();
        let (url, _) = fake(vec![
            (200, r#"{"secret":"s"}"#),
            (200, r#"{"update":{"version":"99.0.0"}}"#),
            (200, r#"{"update":{"version":"0.0.1","rollback":false}}"#),
        ]);
        let mut off = Member::new(settings(dir.path(), &url, Some("t"), false));
        off.step(&quiet(), 0);
        off.step(&quiet(), 0);
        assert!(!dir.path().join("update-request").exists(), "auto_update is off");
        let mut on = Member::new(Settings {
            auto_update: true,
            ..settings(dir.path(), &url, None, true)
        });
        on.step(&quiet(), 0);
        assert!(!dir.path().join("update-request").exists(), "older than this one, and not a rollback");
    }

    #[test]
    fn a_release_isnt_asked_of_the_updater_again_and_again() {
        let dir = tempfile::tempdir().unwrap();
        let tell = r#"{"update":{"version":"99.0.0"}}"#;
        let (url, _) = fake(vec![(200, r#"{"secret":"s"}"#), (200, tell), (200, tell)]);
        let mut m = Member::new(settings(dir.path(), &url, Some("t"), true));
        m.step(&quiet(), 0);
        let request = dir.path().join("update-request");
        assert!(request.exists());
        // The updater takes it and fails; told again, it isn't asked again at once.
        std::fs::remove_file(&request).unwrap();
        m.step(&quiet(), 0);
        assert!(!request.exists());
    }

    #[test]
    fn a_coordinator_that_forgets_the_server_has_it_join_again_and_a_bad_answer_is_survived() {
        let dir = tempfile::tempdir().unwrap();
        save(&settings(dir.path(), "http://127.0.0.1:9", Some("t"), true), "old").unwrap();
        let (url, seen) = fake(vec![(401, r#"{"error":"not a member: join first"}"#), (200, r#"{"secret":"new"}"#), (200, "not json")]);
        let mut s = settings(dir.path(), &url, Some("t"), true);
        s.credentials = dir.path().join("c2");
        save(&s, "old").unwrap();
        let mut m = Member::new(s.clone());
        assert_eq!(m.secret.as_deref(), Some("old"));
        m.step(&quiet(), 0);
        assert_eq!(m.secret, None);
        assert_eq!(load(&s).as_deref(), Some("old"), "kept until a join gives a new one");
        m.step(&quiet(), 0);
        assert_eq!(m.secret.as_deref(), Some("new"));
        assert_eq!(load(&s).as_deref(), Some("new"));
        {
            let seen = seen.lock().unwrap();
            // The join sends the refused secret too: a coordinator that still knows it swaps it
            // for a new one, so a passing refusal doesn't strand the server.
            assert!(
                seen[1].starts_with("POST /v1/join") && seen[1].to_lowercase().contains("authorization: bearer old"),
                "{}",
                seen[1]
            );
        }
        // An answer that isn't JSON changes nothing.
        m.step(&quiet(), 0);
        assert!(!dir.path().join("update-request").exists());
    }

    #[test]
    fn a_server_that_lost_its_secret_says_how_to_get_back_in() {
        let dir = tempfile::tempdir().unwrap();
        let (url, seen) = fake(vec![
            (409, r#"{"error":"that server id is in use"}"#),
            (409, r#"{"error":"that server id is in use"}"#),
            (200, r#"{"secret":"after-reset"}"#),
        ]);
        let mut m = Member::new(settings(dir.path(), &url, Some("t"), true));
        m.step(&quiet(), 0);
        assert_eq!(m.secret, None, "the token alone doesn't take the id back");
        assert!(m.trouble.as_deref().is_some_and(|t| t.contains("reset-server eu1")), "{:?}", m.trouble);
        m.step(&quiet(), 0);
        // The admin ran reset-server: the next try joins, with nothing done by hand here.
        m.step(&quiet(), 0);
        assert_eq!(m.secret.as_deref(), Some("after-reset"));
        assert!(!seen.lock().unwrap()[0].to_lowercase().contains("authorization"), "no secret to send");
        // Without a token, it says what to ask for.
        let mut none = Member::new(settings(&dir.path().join("x"), &url, None, true));
        none.step(&quiet(), 0);
        assert!(
            none.trouble.as_deref().is_some_and(|t| t.contains("coordinator_token") && t.contains("reset-server eu1")),
            "{:?}",
            none.trouble
        );
    }

    #[test]
    fn the_secret_only_goes_to_https_or_this_machine() {
        for ok in [
            "https://coordinator.example",
            "https://coordinator.example:8443",
            "http://127.0.0.1:8700",
            "http://localhost:8700",
            "http://[::1]:8700",
            "http://[::1]",
        ] {
            assert!(url_ok(ok), "{ok}");
        }
        for bad in [
            "http://coordinator.example",
            "ftp://x",
            "https://",
            "https://a@b.example",
            "https://x.example/",
            "http://127.0.0.1.evil.example",
            "http://127.0.0.1@evil.example",
            "http://[::1]@evil.example",
            "http://[::1].evil.example",
            "http://127.0.0.1:80@evil.example",
            "",
        ] {
            assert!(!url_ok(bad), "{bad}");
        }
    }

    #[test]
    fn answers_and_ids() {
        assert_eq!(told(r#"{"update":{"version":"0.2.0","rollback":true}}"#), Some(("0.2.0".into(), true)));
        assert_eq!(told(r#"{"update":{"version":"0.2.0"}}"#), Some(("0.2.0".into(), false)));
        assert_eq!(told("{}"), None);
        assert_eq!(told("garbage"), None);
        assert_eq!(default_id("eu1.example.net"), "eu1-example-net");
        assert!(id_ok("eu1-a") && !id_ok("") && !id_ok("a b"));
    }
}
