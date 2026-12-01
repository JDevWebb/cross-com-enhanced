//! What the server says about itself at `GET /api/info`, for the overlay: its version, how many
//! players are online and its news; and its leaderboard (`GET /api/leaderboard?mode=...`). Also
//! the post that sends the logs (`runs`) and the client's router reports (`net`).
//!
//! Over HTTPS (see `http`). Every field is optional; a server without the page (404) is still a
//! server that answered.

use std::collections::HashSet;
use std::time::Duration;

use serde::Deserialize;

pub use crate::http::address;
pub use crate::http::Unreachable;
pub use crate::http::HTTP_PORT;

/// The page.
pub const PATH: &str = "/api/info";
/// The game a Cross-Com server for Future Soldier says it's for. A machine may host another
/// game's server behind the same Caddy, and an address alone reaches that one's page.
pub const GAME: &str = "ghost-recon-future-soldier";

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct ServerInfo {
    pub name: Option<String>,
    pub game: Option<String>,
    pub version: Option<String>,
    pub players_online: Option<u32>,
    /// Players who signed in to the game in the last 24 hours.
    pub players_today: Option<u32>,
    /// Lobbies waiting for players, which a search would find.
    pub waiting: Vec<Waiting>,
    /// The UDP ports the game signs in on (auth, then secure), which answer the address echo.
    pub udp_ports: Vec<u16>,
    /// The server's public address, when a server on this network (hosted from a launcher at
    /// home) has one: the game's port is forwarded for players on the internet then.
    pub public_address: Option<String>,
    pub news: Vec<NewsItem>,
}

/// A lobby waiting for players (the server names none of them).
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct Waiting {
    /// `Quick Match` or `Squad match`.
    pub kind: String,
    pub mode: Option<String>,
    pub players: u32,
    /// The DLC packs a player needs to join it, by number (1 Arctic Strike, 3 Khyber Strike):
    /// its host's and its mode's. None from a server that doesn't say.
    pub packs: Vec<u8>,
}

impl Waiting {
    /// `Quick Match · Conflict`.
    #[must_use]
    pub fn describe(&self) -> String {
        match self.mode.as_deref().filter(|m| !m.is_empty()) {
            Some(mode) => format!("{} · {mode}", self.kind),
            None => self.kind.clone(),
        }
    }

    /// Why a player with the packs `installed` (their numbers, as `dlc::installed_numbers` gives
    /// them) can't join it, or `None` if they can: `it needs Arctic Strike and Khyber Strike,
    /// which you don't have`. The game refuses a lobby whose host has a pack it hasn't, whatever
    /// the lobby plays, so Quick Match never finds such a lobby.
    #[must_use]
    pub fn out_of_reach(&self, installed: &str) -> Option<String> {
        let missing: Vec<&str> = self
            .packs
            .iter()
            .filter(|n| !installed.contains(&n.to_string()))
            .filter_map(|n| crate::dlc::PACKS.get(usize::from(*n).checked_sub(1)?).map(|p| p.name))
            .collect();
        (!missing.is_empty()).then(|| format!("it needs {}, which you don't have", missing.join(" and ")))
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Deserialize)]
#[serde(default)]
pub struct NewsItem {
    pub title: String,
    pub body: String,
    /// `YYYY-MM-DD`.
    pub date: Option<String>,
    /// Where the game shows it: `multiplayer`, `campaign` or `guerrilla`, or everywhere (none).
    pub shows: Option<String>,
}

/// What the server answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reply {
    Info(ServerInfo),
    /// It answered, but without its info (no such page, or not as expected).
    NoInfo(String),
    /// Another game's server answered (by its name): the address reaches the wrong one.
    OtherGame(String),
}

/// Asks `server` for its info, giving up after `timeout` at each step.
pub fn fetch(server: &str, timeout: Duration) -> Result<Reply, Unreachable> {
    let (status, body) = get(server, PATH, timeout)?;
    Ok(reply(status, &body))
}

/// Where the overlay asks whether the game's own sign-in was accepted.
pub const SIGNED_IN_PATH: &str = "/api/signed-in";

/// Whether `account`'s game is signed in to `server` now, asked with its game `token`. `None`:
/// the server can't say (an older one, or not that account's token).
pub fn signed_in(server: &str, account: &str, token: &str, timeout: Duration) -> Result<Option<bool>, Unreachable> {
    let body = serde_json::json!({ "account": account, "token": token }).to_string();
    let (status, answer) = post(server, SIGNED_IN_PATH, &[("Content-Type", "application/json".into())], body.as_bytes(), timeout)?;
    Ok(signed_in_answer(status, &answer))
}

fn signed_in_answer(status: u16, body: &[u8]) -> Option<bool> {
    if status != 200 {
        return None;
    }
    serde_json::from_slice::<serde_json::Value>(body).ok()?.get("signed_in")?.as_bool()
}

/// The leaderboard's page.
pub const LEADERBOARD_PATH: &str = "/api/leaderboard";
/// The modes the leaderboard has, as the server names them, and as shown.
pub const LEADERBOARD_MODES: [(&str, &str); 7] = [
    ("all", "All modes"),
    ("conflict", "Conflict"),
    ("decoy", "Decoy"),
    ("saboteur", "Saboteur"),
    ("siege", "Siege"),
    ("stockade", "Stockade"),
    ("takeover", "Takeover"),
];

/// One player on the leaderboard.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct Ranked {
    pub rank: u32,
    pub name: String,
    pub wins: u32,
    pub losses: u32,
    pub kills: u32,
    pub deaths: u32,
    pub objectives: u32,
    pub seconds: u32,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct Leaderboard {
    pub mode: String,
    pub rows: Vec<Ranked>,
}

/// Asks `server` for its leaderboard of `mode` (one of [`LEADERBOARD_MODES`]). `Ok(None)`: the
/// server answered without one (an older server).
pub fn fetch_leaderboard(server: &str, mode: &str, timeout: Duration) -> Result<Option<Leaderboard>, Unreachable> {
    let mode: String = mode.chars().filter(char::is_ascii_alphanumeric).collect();
    let (status, body) = get(server, &format!("{LEADERBOARD_PATH}?mode={mode}"), timeout)?;
    Ok((status == 200).then(|| serde_json::from_slice(&body).ok()).flatten())
}

/// Asks `server` for `path`: the answer's status and body.
fn get(server: &str, path: &str, timeout: Duration) -> Result<(u16, Vec<u8>), Unreachable> {
    let response = crate::http::request(server, "GET", path, &[("Accept", "application/json".into())], &[], timeout)?;
    Ok((response.status, response.body))
}

/// Posts `body` with `headers` to `path` on `server` (the logs, see `runs`): the answer's status
/// and body. Header values are put on one line.
pub fn post(server: &str, path: &str, headers: &[(&str, String)], body: &[u8], timeout: Duration) -> Result<(u16, Vec<u8>), Unreachable> {
    let response = crate::http::request(server, "POST", path, headers, body, timeout)?;
    Ok((response.status, response.body))
}

/// Reads the info page's answer.
#[must_use]
pub fn reply(status: u16, body: &[u8]) -> Reply {
    if status != 200 {
        return Reply::NoInfo(format!("HTTP {status}"));
    }
    match serde_json::from_slice::<ServerInfo>(body) {
        Ok(info) if info.game.as_deref() != Some(GAME) => Reply::OtherGame(info.name.filter(|n| !n.trim().is_empty()).unwrap_or_else(|| "another game's server".into())),
        Ok(info) => Reply::Info(info),
        Err(e) => Reply::NoInfo(format!("its info isn't as expected: {e}")),
    }
}

/// What the overlay tells the player about, from one check to the next.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    /// The server stopped answering (or didn't from the start).
    Unreachable,
    /// News items not there at the last check.
    NewNews(usize),
    /// More lobbies wait for players than at the last check: the newest.
    Waiting(Waiting),
}

/// Follows the checks, to say what changed.
#[derive(Debug, Default)]
pub struct Watch {
    /// Whether the last check failed.
    failing: bool,
    /// The news items seen so far, once the server has given its news.
    seen: Option<HashSet<NewsItem>>,
    /// How many lobbies waited at the last check.
    waiting: usize,
}

impl Watch {
    /// The changes since the last check. The first news the server gives is what's there, not new.
    pub fn update(&mut self, result: &Result<Reply, Unreachable>) -> Vec<Change> {
        let mut changes = Vec::new();
        let failing = result.is_err();
        if failing && !self.failing {
            changes.push(Change::Unreachable);
        }
        self.failing = failing;
        if let Ok(Reply::Info(info)) = result {
            let now: HashSet<NewsItem> = info.news.iter().cloned().collect();
            if let Some(seen) = &self.seen {
                let new = now.difference(seen).count();
                if new > 0 {
                    changes.push(Change::NewNews(new));
                }
            }
            self.seen = Some(now);
            // Oldest first: the last is the newest.
            if info.waiting.len() > self.waiting {
                if let Some(newest) = info.waiting.last() {
                    changes.push(Change::Waiting(newest.clone()));
                }
            }
            self.waiting = info.waiting.len();
        }
        changes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(body: &str) -> Reply {
        reply(200, body.as_bytes())
    }

    #[test]
    fn reads_whether_the_game_signed_in() {
        assert_eq!(signed_in_answer(200, br#"{"signed_in":true}"#), Some(true));
        assert_eq!(signed_in_answer(200, br#"{"signed_in":false}"#), Some(false));
        assert_eq!(signed_in_answer(404, b"{}"), None, "an older server");
        assert_eq!(signed_in_answer(401, br#"{"error":"x"}"#), None);
        assert_eq!(signed_in_answer(200, b"oops"), None);
    }

    #[test]
    fn says_when_a_lobby_starts_waiting() {
        let info = |waiting: &str| ok(&format!(r#"{{"game":"ghost-recon-future-soldier","players_today":3,"waiting":[{waiting}]}}"#));
        let conflict = r#"{"kind":"Quick Match","mode":"Conflict","players":1}"#;
        let squad = r#"{"kind":"Squad match","players":2}"#;
        let Reply::Info(read) = info(conflict) else { panic!() };
        assert_eq!(read.players_today, Some(3));
        assert_eq!(read.waiting[0].describe(), "Quick Match · Conflict");
        let mut watch = Watch::default();
        let described = |changes: Vec<Change>| -> Vec<String> {
            changes
                .into_iter()
                .map(|c| match c {
                    Change::Waiting(w) => w.describe(),
                    other => format!("{other:?}"),
                })
                .collect()
        };
        assert_eq!(watch.update(&Ok(info(""))), vec![]);
        assert_eq!(described(watch.update(&Ok(info(conflict)))), ["Quick Match · Conflict"]);
        assert_eq!(watch.update(&Ok(info(conflict))), vec![], "the same one");
        assert_eq!(described(watch.update(&Ok(info(&format!("{conflict},{squad}"))))), ["Squad match"]);
        assert_eq!(watch.update(&Ok(info(""))), vec![], "gone");
        let mut first = Watch::default();
        assert_eq!(described(first.update(&Ok(info(conflict)))), ["Quick Match · Conflict"], "waiting already");
    }

    #[test]
    fn says_why_a_lobby_is_out_of_reach() {
        let lobby = |packs: &str| -> Waiting { serde_json::from_str(&format!(r#"{{"kind":"Quick Match","mode":"Conflict","players":1{packs}}}"#)).unwrap() };
        assert_eq!(lobby("").out_of_reach(""), None, "a server that doesn't say, or a lobby for anyone");
        assert_eq!(lobby(r#","packs":[1,3]"#).out_of_reach("123"), None);
        assert_eq!(lobby(r#","packs":[1,3]"#).out_of_reach("13"), None);
        assert_eq!(
            lobby(r#","packs":[1,3]"#).out_of_reach("").as_deref(),
            Some("it needs Arctic Strike and Khyber Strike, which you don't have")
        );
        assert_eq!(
            lobby(r#","packs":[1,3]"#).out_of_reach("12").as_deref(),
            Some("it needs Khyber Strike, which you don't have")
        );
        assert_eq!(lobby(r#","packs":[1]"#).out_of_reach("3").as_deref(), Some("it needs Arctic Strike, which you don't have"));
        assert_eq!(lobby(r#","packs":[9]"#).out_of_reach(""), None, "a pack this client doesn't know");
    }

    #[test]
    fn reads_the_info() {
        let body = r#"{"game":"ghost-recon-future-soldier","version":"0.3.0","players_online":4,"udp_ports":[21030,21031],"news":[{"title":"Welcome","body":"Hi","date":"2026-11-15","shows":null},{"title":"Campaign","body":"Co-op","date":"2026-11-14","shows":"campaign"}],"later":1}"#;
        let Reply::Info(info) = ok(body) else { panic!() };
        assert_eq!(info.version.as_deref(), Some("0.3.0"));
        assert_eq!(info.players_online, Some(4));
        assert_eq!(info.udp_ports, [21030, 21031]);
        assert_eq!(info.news.len(), 2);
        assert_eq!(info.news[1].shows.as_deref(), Some("campaign"));
        assert_eq!(info.news[0].date.as_deref(), Some("2026-11-15"));
    }

    #[test]
    fn every_field_but_the_game_is_optional() {
        let Reply::Info(info) = ok(r#"{"game":"ghost-recon-future-soldier"}"#) else { panic!() };
        assert_eq!(info.version, None);
        let Reply::Info(info) = ok(r#"{"game":"ghost-recon-future-soldier","news":[{"title":"Only a title"}]}"#) else {
            panic!()
        };
        assert_eq!(info.news[0].body, "");
    }

    #[test]
    fn knows_another_games_server() {
        assert_eq!(ok(r#"{"name":"5th Echelon Enhanced","version":"0.5.0"}"#), Reply::OtherGame("5th Echelon Enhanced".into()));
        assert_eq!(ok("{}"), Reply::OtherGame("another game's server".into()));
    }

    #[test]
    fn a_server_without_the_page_still_answered() {
        assert_eq!(reply(404, b""), Reply::NoInfo("HTTP 404".into()));
        assert!(matches!(ok("not json"), Reply::NoInfo(_)));
    }

    #[test]
    fn reads_the_leaderboard() {
        let body = r#"{"mode":"siege","modes":["all"],"rows":[{"rank":1,"name":"Kozak","wins":3,"losses":1,"kills":9,"deaths":2,"objectives":1,"seconds":1140}]}"#;
        let board: Leaderboard = serde_json::from_str(body).unwrap();
        assert_eq!(board.mode, "siege");
        assert_eq!((board.rows[0].name.as_str(), board.rows[0].wins, board.rows[0].seconds), ("Kozak", 3, 1140));
    }

    #[test]
    fn says_when_the_server_goes_and_when_news_comes() {
        let news = |titles: &[&str]| {
            Ok(Reply::Info(ServerInfo {
                news: titles
                    .iter()
                    .map(|t| NewsItem {
                        title: (*t).into(),
                        ..NewsItem::default()
                    })
                    .collect(),
                ..ServerInfo::default()
            }))
        };
        let down = Err(Unreachable("no".into()));
        let mut watch = Watch::default();
        assert_eq!(watch.update(&news(&["a"])), vec![], "the first news is what's there");
        assert_eq!(watch.update(&news(&["a"])), vec![]);
        assert_eq!(watch.update(&news(&["b", "a", "c"])), vec![Change::NewNews(2)]);
        assert_eq!(watch.update(&down), vec![Change::Unreachable]);
        assert_eq!(watch.update(&down), vec![], "once, when it starts failing");
        assert_eq!(watch.update(&news(&["b", "a", "c"])), vec![], "back, with the same news");
        assert_eq!(watch.update(&Ok(Reply::NoInfo("HTTP 404".into()))), vec![], "answering without info isn't failing");

        let mut watch = Watch::default();
        assert_eq!(watch.update(&down), vec![Change::Unreachable], "failing from the start");
    }
}
