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
//! Each heartbeat says how busy the server is ([`Load`]): its players signed in, or for a relay
//! node the ports a match goes through and the players relayed, so a release is never installed
//! under a match (the coordinator waits, and so does the server, whose count is fresher); and what
//! it thinks it is, the relay link protocol it speaks and, for a matchmaking server, how it sees
//! its relay nodes, which the coordinator only shows its admin.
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
/// The most relay nodes a heartbeat tells of (as many as the coordinator takes).
const MAX_NODES: usize = 32;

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

/// How a relay node is, as its matchmaking server sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeHealth {
    pub id: String,
    /// Linked and heard lately.
    pub up: bool,
    /// The link protocol they speak, while linked.
    pub protocol: Option<u16>,
    /// How many times the link has gone down since the matchmaking server started.
    pub flaps: u64,
}

/// What a heartbeat says of the server besides its release.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Load {
    /// What it is: `mm` (a server with relay nodes), `relay` (a relay node), or not said.
    pub role: Option<&'static str>,
    /// Players signed in; on a relay node, the players relayed in the last minute.
    pub players: u32,
    /// Its relay's ports a match goes through.
    pub relay_ports_in_use: u32,
    /// The relay link protocol it speaks, if it has a link.
    pub protocol: Option<u16>,
    /// A matchmaking server's relay nodes.
    pub relay_nodes: Vec<NodeHealth>,
}

impl Load {
    /// Somebody plays on it, or a match goes through it.
    #[must_use]
    pub fn busy(&self) -> bool {
        self.players > 0 || self.relay_ports_in_use > 0
    }
}

/// What a heartbeat says.
#[must_use]
pub fn beat(auto_update: bool, load: &Load, status: Option<&self_update::Status>) -> Value {
    let mut beat = json!({
        "version": clients::RELEASE,
        "auto_update": auto_update,
        "players_online": load.players,
        "relay_ports_in_use": load.relay_ports_in_use,
    });
    if let Some(role) = load.role {
        beat["role"] = json!(role);
    }
    if let Some(protocol) = load.protocol {
        beat["protocol"] = json!(protocol);
    }
    if !load.relay_nodes.is_empty() {
        let nodes: Vec<Value> = load
            .relay_nodes
            .iter()
            .take(MAX_NODES)
            .map(|n| json!({ "id": n.id, "up": n.up, "protocol": n.protocol, "flaps": n.flaps }))
            .collect();
        beat["relay_nodes"] = json!(nodes);
    }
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
    pub fn step(&mut self, logger: &Logger, load: &Load) {
        if self.secret.is_none() {
            if let Err(e) = self.join(logger) {
                return self.problem(logger, e);
            }
        }
        let Some(secret) = self.secret.clone() else { return };
        let status = self_update::status(&self.settings.update_status);
        let url = format!("{}/v1/heartbeat", self.settings.url);
        let (code, body) = match post(&self.agent, &url, Some(&secret), &beat(self.settings.auto_update, load, status.as_ref())) {
            Ok(r) => r,
            Err(e) => return self.problem(logger, format!("couldn't reach {}: {e}", self.settings.url)),
        };
        match code {
            200 => {
                self.trouble = None;
                if let Some((version, rollback)) = told(&body) {
                    self.told_to_update(logger, &version, rollback, load.busy());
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

    fn told_to_update(&mut self, logger: &Logger, version: &str, rollback: bool, busy: bool) {
        if !self.settings.auto_update {
            return self.problem(logger, format!("told to move to {version}, but auto_update is off"));
        }
        // The coordinator's count is up to 30 s old: a rollback goes at once, an update waits for
        // nobody to be on the server now and no match to go through its relay (the next report
        // asks again).
        if busy && !rollback {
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

/// Reports in for good, every [`EVERY`], with the load `load` gives at each.
pub fn run(logger: &Logger, settings: Settings, load: impl Fn() -> Load) {
    info!(logger, "Member of the network at {} as {}", settings.url, settings.id);
    let mut member = Member::new(settings);
    loop {
        member.step(logger, &load());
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

    fn players(n: u32) -> Load {
        Load { players: n, ..Load::default() }
    }

    /// A relay node's load: `ports` ports in use, and as many players.
    fn relaying(ports: u32) -> Load {
        Load {
            role: Some("relay"),
            players: ports,
            relay_ports_in_use: ports,
            protocol: Some(crate::link::PROTOCOL),
            relay_nodes: Vec::new(),
        }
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
        m.step(&quiet(), &players(3));
        assert!(!dir.path().join("update-request").exists(), "nothing was asked yet");
        m.step(&quiet(), &players(0));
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
        off.step(&quiet(), &players(0));
        off.step(&quiet(), &players(0));
        assert!(!dir.path().join("update-request").exists(), "auto_update is off");
        let mut on = Member::new(Settings {
            auto_update: true,
            ..settings(dir.path(), &url, None, true)
        });
        on.step(&quiet(), &players(0));
        assert!(!dir.path().join("update-request").exists(), "older than this one, and not a rollback");
    }

    #[test]
    fn a_release_isnt_asked_of_the_updater_again_and_again() {
        let dir = tempfile::tempdir().unwrap();
        let tell = r#"{"update":{"version":"99.0.0"}}"#;
        let (url, _) = fake(vec![(200, r#"{"secret":"s"}"#), (200, tell), (200, tell)]);
        let mut m = Member::new(settings(dir.path(), &url, Some("t"), true));
        m.step(&quiet(), &players(0));
        let request = dir.path().join("update-request");
        assert!(request.exists());
        // The updater takes it and fails; told again, it isn't asked again at once.
        std::fs::remove_file(&request).unwrap();
        m.step(&quiet(), &players(0));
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
        m.step(&quiet(), &players(0));
        assert_eq!(m.secret, None);
        assert_eq!(load(&s).as_deref(), Some("old"), "kept until a join gives a new one");
        m.step(&quiet(), &players(0));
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
        m.step(&quiet(), &players(0));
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
        m.step(&quiet(), &players(0));
        assert_eq!(m.secret, None, "the token alone doesn't take the id back");
        assert!(m.trouble.as_deref().is_some_and(|t| t.contains("reset-server eu1")), "{:?}", m.trouble);
        m.step(&quiet(), &players(0));
        // The admin ran reset-server: the next try joins, with nothing done by hand here.
        m.step(&quiet(), &players(0));
        assert_eq!(m.secret.as_deref(), Some("after-reset"));
        assert!(!seen.lock().unwrap()[0].to_lowercase().contains("authorization"), "no secret to send");
        // Without a token, it says what to ask for.
        let mut none = Member::new(settings(&dir.path().join("x"), &url, None, true));
        none.step(&quiet(), &players(0));
        assert!(
            none.trouble.as_deref().is_some_and(|t| t.contains("coordinator_token") && t.contains("reset-server eu1")),
            "{:?}",
            none.trouble
        );
    }

    #[test]
    fn a_relay_node_with_a_match_on_isnt_moved_even_when_told() {
        let dir = tempfile::tempdir().unwrap();
        let tell = r#"{"update":{"version":"99.0.0"}}"#;
        let (url, seen) = fake(vec![(200, r#"{"secret":"s"}"#), (200, tell), (200, tell)]);
        let mut m = Member::new(settings(dir.path(), &url, Some("t"), true));
        m.step(&quiet(), &relaying(1));
        assert!(!dir.path().join("update-request").exists(), "a match goes through it");
        let beat = seen.lock().unwrap()[1].clone();
        for said in [r#""relay_ports_in_use":1"#, r#""players_online":1"#, r#""role":"relay""#, r#""protocol":"#] {
            assert!(beat.contains(said), "{said} in {beat}");
        }
        assert!(!beat.contains("relay_nodes"), "{beat}");
        m.step(&quiet(), &relaying(0));
        assert!(dir.path().join("update-request").exists(), "empty: asked");
    }

    #[test]
    fn a_matchmaking_server_tells_how_it_sees_its_relay_nodes() {
        let load = Load {
            role: Some("mm"),
            players: 7,
            relay_ports_in_use: 0,
            protocol: Some(1),
            relay_nodes: (0..40)
                .map(|i| NodeHealth {
                    id: format!("node-{i}"),
                    up: i % 2 == 0,
                    protocol: (i % 2 == 0).then_some(1),
                    flaps: u64::from(i as u32),
                })
                .collect(),
        };
        let b = beat(true, &load, None);
        assert_eq!(b["role"], "mm");
        assert_eq!(b["relay_nodes"].as_array().unwrap().len(), MAX_NODES, "no more than the coordinator takes");
        assert_eq!(b["relay_nodes"][0], json!({"id": "node-0", "up": true, "protocol": 1, "flaps": 0}));
        assert_eq!(b["relay_nodes"][1], json!({"id": "node-1", "up": false, "protocol": null, "flaps": 1}));
        assert!(b.to_string().len() < 4096);
        // A server that says nothing of the sort sends none of it.
        let plain = beat(false, &players(2), None);
        assert!(plain.get("role").is_none() && plain.get("protocol").is_none() && plain.get("relay_nodes").is_none());
    }

    /// The whole way: a real coordinator, and the relay node's membership reporting to it.
    #[test]
    fn a_real_coordinator_never_moves_a_relay_node_while_a_match_goes_through_it() {
        use std::sync::atomic::AtomicI64;
        use std::sync::atomic::Ordering;

        use crosscom_coordinator::rollout;
        use crosscom_coordinator::rollout::Role;
        use crosscom_coordinator::store::Setting;

        static CLOCK: AtomicI64 = AtomicI64::new(1_000_000);
        // Heartbeats are taken a few seconds apart at least: each step is a minute later.
        let step = |m: &mut Member, load: &Load| {
            CLOCK.fetch_add(60, Ordering::Relaxed);
            m.step(&quiet(), load);
        };
        let store = crosscom_coordinator::store::Store::memory().unwrap();
        let token = store.new_join_token().unwrap();
        let app = crosscom_coordinator::api::App::with_clock(store, crosscom_coordinator::proxy::Trusted::default(), || CLOCK.load(Ordering::Relaxed));
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let coordinator = Arc::clone(&app);
        std::thread::spawn(move || crosscom_coordinator::api::serve_blocking(listener, coordinator));
        let dir = tempfile::tempdir().unwrap();
        let mut node = Member::new(Settings {
            id: "seoul".into(),
            ..settings(dir.path(), &url, Some(&token), true)
        });
        step(&mut node, &relaying(0));
        assert!(node.secret.is_some(), "joined: {:?}", node.trouble);
        // The admin makes it a relay; a release is out, long since.
        app.store.set("seoul", &Setting::Role(Role::Relay)).unwrap();
        let since = CLOCK.load(Ordering::Relaxed) - 10 * rollout::QUIET_WAIT;
        app.store.with_rollout(|r| rollout::release_found(r, "99.0.0", since)).unwrap();
        let request = dir.path().join("update-request");
        for _ in 0..3 {
            step(&mut node, &relaying(2));
            assert!(!request.exists(), "never while a match goes through it");
        }
        let m = &app.store.members().unwrap()[0];
        assert_eq!((m.relay_ports, m.players, m.role_seen, m.protocol), (2, 2, Some(Role::Relay), Some(crate::link::PROTOCOL)));
        step(&mut node, &relaying(0));
        assert_eq!(std::fs::read_to_string(&request).unwrap(), "99.0.0\n", "told once it's empty: {:?}", node.trouble);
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
