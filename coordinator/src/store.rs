//! What the coordinator keeps, in one SQLite file: the member servers (their secrets only as
//! hashes), the signed releases it has seen, the one rollout, and the join token's hash. The
//! service and the admin's commands share the file, so a command takes effect at the service's next
//! tick with no other channel.

use std::path::Path;
use std::sync::Mutex;
use std::sync::MutexGuard;

use rusqlite::params;
use rusqlite::Connection;
use rusqlite::OptionalExtension;
use sha2::Digest;
use sha2::Sha256;

use crate::rollout::Member;
use crate::rollout::Rollout;
use crate::rollout::Stage;
use crate::rollout::Updater;

pub struct Store {
    conn: Mutex<Connection>,
}

/// Why joining didn't work.
#[derive(Debug, PartialEq, Eq)]
pub enum JoinError {
    /// The token isn't the join token (or there isn't one yet).
    Token,
    /// The id is taken: re-joining needs that server's own secret.
    Taken,
    /// The id isn't 1-64 letters, digits and hyphens.
    Id,
}

/// A heartbeat, as stored.
pub struct Report<'a> {
    pub version: &'a str,
    pub auto_update: bool,
    pub players: u32,
    pub updater: Option<&'a Updater>,
}

#[must_use]
pub fn hash(secret: &str) -> String {
    Sha256::digest(secret.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

/// A member that hasn't reported in for this long (seconds) may be joined again with just the
/// token: heartbeats come every 30 s, so a server that's still reporting is never taken over.
pub const SILENT_FOR: i64 = 300;

/// 32 random bytes in hex: a secret or a token.
#[must_use]
pub fn random_secret() -> String {
    rand::random::<[u8; 32]>().iter().map(|b| format!("{b:02x}")).collect()
}

#[must_use]
pub fn valid_id(id: &str) -> bool {
    (1..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

impl Store {
    /// Opens (and makes) the file at `path`.
    pub fn open(path: &Path) -> Result<Self, String> {
        let conn = Connection::open(path).map_err(|e| format!("couldn't open {}: {e}", path.display()))?;
        Self::with(conn)
    }

    /// For tests: nothing kept.
    pub fn memory() -> Result<Self, String> {
        Self::with(Connection::open_in_memory().map_err(|e| e.to_string())?)
    }

    fn with(conn: Connection) -> Result<Self, String> {
        conn.busy_timeout(std::time::Duration::from_secs(5)).map_err(|e| e.to_string())?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS servers (
               id TEXT PRIMARY KEY, secret_hash TEXT NOT NULL, joined_at INTEGER NOT NULL,
               version TEXT NOT NULL DEFAULT '', auto_update INTEGER NOT NULL DEFAULT 0,
               players INTEGER NOT NULL DEFAULT 0, last_seen INTEGER NOT NULL DEFAULT 0,
               updater_state TEXT, updater_version TEXT, updater_at INTEGER, cleared_at INTEGER);
             CREATE TABLE IF NOT EXISTS releases (version TEXT PRIMARY KEY, seen_at INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS rollout (
               id INTEGER PRIMARY KEY CHECK (id = 1), target TEXT, previous TEXT, stage TEXT NOT NULL,
               stage_since INTEGER NOT NULL, paused INTEGER NOT NULL, pinned INTEGER NOT NULL,
               note TEXT NOT NULL, rollback INTEGER NOT NULL);",
        )
        .map_err(|e| e.to_string())?;
        Ok(Self { conn: Mutex::new(conn) })
    }

    fn db(&self) -> MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Makes a new join token, replacing any: the token itself is given back once; only its hash
    /// is kept.
    pub fn new_join_token(&self) -> Result<String, String> {
        let token = random_secret();
        self.db()
            .execute(
                "INSERT INTO meta (key, value) VALUES ('join_token_hash', ?1) ON CONFLICT(key) DO UPDATE SET value = ?1",
                [hash(&token)],
            )
            .map_err(|e| e.to_string())?;
        Ok(token)
    }

    pub fn is_join_token(&self, token: &str) -> bool {
        let stored: Option<String> = self
            .db()
            .query_row("SELECT value FROM meta WHERE key = 'join_token_hash'", [], |r| r.get(0))
            .optional()
            .ok()
            .flatten();
        stored.is_some_and(|s| crate::same(s.as_bytes(), hash(token).as_bytes()))
    }

    /// A server joins with the token and gets its secret. Joining again with an id that exists
    /// needs that server's current secret (`current`), so the token alone can't take over a member.
    pub fn join(&self, token: &str, id: &str, current: Option<&str>, now: i64) -> Result<String, JoinError> {
        if !valid_id(id) {
            return Err(JoinError::Id);
        }
        if !self.is_join_token(token) {
            return Err(JoinError::Token);
        }
        let secret = random_secret();
        let db = self.db();
        let existing: Option<(String, i64)> = db
            .query_row("SELECT secret_hash, MAX(last_seen, joined_at) FROM servers WHERE id = ?1", [id], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
            })
            .optional()
            .map_err(|_| JoinError::Taken)?;
        match existing {
            None => db
                .execute("INSERT INTO servers (id, secret_hash, joined_at) VALUES (?1, ?2, ?3)", params![id, hash(&secret), now])
                .map_err(|_| JoinError::Taken)?,
            // Its own secret, or the token once it has been silent long enough that it can't be
            // using its secret: a server that lost its credentials joins again by itself.
            Some((old, seen)) if now - seen >= SILENT_FOR || current.is_some_and(|c| crate::same(old.as_bytes(), hash(c).as_bytes())) => db
                .execute("UPDATE servers SET secret_hash = ?2 WHERE id = ?1", params![id, hash(&secret)])
                .map_err(|_| JoinError::Taken)?,
            Some(_) => return Err(JoinError::Taken),
        };
        Ok(secret)
    }

    /// The id of the server that has this secret.
    pub fn server_for(&self, secret: &str) -> Option<String> {
        self.db()
            .query_row("SELECT id FROM servers WHERE secret_hash = ?1", [hash(secret)], |r| r.get(0))
            .optional()
            .ok()
            .flatten()
    }

    /// Records a server's heartbeat.
    pub fn heartbeat(&self, id: &str, report: &Report<'_>, now: i64) -> Result<(), String> {
        self.db()
            .execute(
                "UPDATE servers SET version = ?2, auto_update = ?3, players = ?4, last_seen = ?5, updater_state = ?6, updater_version = ?7, updater_at = ?8 WHERE id = ?1",
                params![
                    id,
                    report.version,
                    report.auto_update,
                    report.players,
                    now,
                    report.updater.map(|u| u.state.as_str()),
                    report.updater.map(|u| u.version.as_str()),
                    report.updater.map(|u| u.at)
                ],
            )
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    /// Every member server, as the rollout sees them. A server that hasn't reported yet has no
    /// version and takes no updates.
    pub fn members(&self) -> Result<Vec<Member>, String> {
        let db = self.db();
        let mut stmt = db
            .prepare("SELECT id, version, auto_update, players, last_seen, updater_state, updater_version, updater_at, cleared_at FROM servers ORDER BY id")
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |r| {
                let state: Option<String> = r.get(5)?;
                let version: Option<String> = r.get(6)?;
                Ok(Member {
                    id: r.get(0)?,
                    version: r.get(1)?,
                    auto_update: r.get(2)?,
                    players: r.get(3)?,
                    last_seen: r.get(4)?,
                    updater: state.zip(version).map(|(state, version)| Updater {
                        state,
                        version,
                        at: r.get::<_, Option<i64>>(7).ok().flatten().unwrap_or(0),
                    }),
                    cleared: r.get(8)?,
                })
            })
            .map_err(|e| e.to_string())?;
        rows.collect::<Result<_, _>>().map_err(|e| e.to_string())
    }

    /// Lets servers (one, or all) whose updater failed be told again: the failure on file is set
    /// aside, a new one counts. Gives how many had one.
    pub fn retry(&self, id: Option<&str>) -> Result<usize, String> {
        self.db()
            .execute(
                "UPDATE servers SET cleared_at = updater_at WHERE updater_state IN ('failed', 'rolled-back') AND (?1 IS NULL OR id = ?1)",
                params![id],
            )
            .map_err(|e| e.to_string())
    }

    pub fn remove_server(&self, id: &str) -> Result<bool, String> {
        self.db().execute("DELETE FROM servers WHERE id = ?1", [id]).map(|n| n > 0).map_err(|e| e.to_string())
    }

    /// Notes a release whose signature was checked.
    pub fn record_release(&self, version: &str, now: i64) -> Result<(), String> {
        self.db()
            .execute("INSERT OR IGNORE INTO releases (version, seen_at) VALUES (?1, ?2)", params![version, now])
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    pub fn releases(&self) -> Result<Vec<String>, String> {
        let db = self.db();
        let mut stmt = db.prepare("SELECT version FROM releases ORDER BY seen_at, version").map_err(|e| e.to_string())?;
        let rows = stmt.query_map([], |r| r.get(0)).map_err(|e| e.to_string())?;
        rows.collect::<Result<_, _>>().map_err(|e| e.to_string())
    }

    pub fn rollout(&self) -> Result<Rollout, String> {
        read_rollout(&self.db())
    }

    pub fn save_rollout(&self, r: &Rollout) -> Result<(), String> {
        write_rollout(&self.db(), r)
    }

    /// Reads the rollout, lets `f` change it, and saves it, all with no one else in between.
    pub fn with_rollout<T>(&self, f: impl FnOnce(&mut Rollout) -> T) -> Result<T, String> {
        // The service's tick and an admin's command are different processes: the file's own
        // transaction keeps them from overwriting each other.
        let mut db = self.db();
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).map_err(|e| e.to_string())?;
        let mut r = read_rollout(&tx)?;
        let out = f(&mut r);
        write_rollout(&tx, &r)?;
        tx.commit().map_err(|e| e.to_string())?;
        Ok(out)
    }
}

fn read_rollout(conn: &Connection) -> Result<Rollout, String> {
    let found = conn
        .query_row(
            "SELECT target, previous, stage, stage_since, paused, pinned, note, rollback FROM rollout WHERE id = 1",
            [],
            |r| {
                Ok(Rollout {
                    target: r.get(0)?,
                    previous: r.get(1)?,
                    stage: Stage::parse(&r.get::<_, String>(2)?).unwrap_or(Stage::Idle),
                    stage_since: r.get(3)?,
                    paused: r.get(4)?,
                    pinned: r.get(5)?,
                    note: r.get(6)?,
                    rollback: r.get(7)?,
                })
            },
        )
        .optional()
        .map_err(|e| e.to_string())?;
    Ok(found.unwrap_or_default())
}

fn write_rollout(conn: &Connection, r: &Rollout) -> Result<(), String> {
    conn.execute(
        "INSERT INTO rollout (id, target, previous, stage, stage_since, paused, pinned, note, rollback) VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT(id) DO UPDATE SET target = ?1, previous = ?2, stage = ?3, stage_since = ?4, paused = ?5, pinned = ?6, note = ?7, rollback = ?8",
        params![r.target, r.previous, r.stage.name(), r.stage_since, r.paused, r.pinned, r.note, r.rollback],
    )
    .map(|_| ())
    .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report(version: &str) -> Report<'_> {
        Report {
            version,
            auto_update: true,
            players: 2,
            updater: None,
        }
    }

    #[test]
    fn only_the_join_token_joins_and_only_the_servers_own_secret_rejoins() {
        let s = Store::memory().unwrap();
        assert_eq!(s.join("x", "eu1", None, 1), Err(JoinError::Token), "no token made yet");
        let token = s.new_join_token().unwrap();
        assert_eq!(s.join("wrong", "eu1", None, 1), Err(JoinError::Token));
        assert_eq!(s.join(&token, "bad id", None, 1), Err(JoinError::Id));
        assert_eq!(s.join(&token, "", None, 1), Err(JoinError::Id));
        let secret = s.join(&token, "eu1", None, 1).unwrap();
        assert_eq!(s.server_for(&secret).as_deref(), Some("eu1"));
        assert_eq!(s.server_for("nope"), None);
        // The token alone doesn't take the id over.
        assert_eq!(s.join(&token, "eu1", None, 2), Err(JoinError::Taken));
        assert_eq!(s.join(&token, "eu1", Some("wrong"), 2), Err(JoinError::Taken));
        let new = s.join(&token, "eu1", Some(&secret), 2).unwrap();
        assert_eq!(s.server_for(&secret), None, "the old secret is gone");
        assert_eq!(s.server_for(&new).as_deref(), Some("eu1"));
        // A member that has gone silent (it lost its secret) joins again with the token alone;
        // one that's reporting in can't be taken over.
        s.heartbeat("eu1", &report("0.2.0"), 100).unwrap();
        assert_eq!(s.join(&token, "eu1", None, 100 + SILENT_FOR - 1), Err(JoinError::Taken));
        let again = s.join(&token, "eu1", None, 100 + SILENT_FOR).unwrap();
        assert_eq!(s.server_for(&new), None, "the lost secret is dead");
        assert_eq!(s.server_for(&again).as_deref(), Some("eu1"));
        // A new token ends the old one.
        let newer = s.new_join_token().unwrap();
        assert_eq!(s.join(&token, "na1", None, 400), Err(JoinError::Token));
        assert!(s.join(&newer, "na1", None, 400).is_ok());
    }

    #[test]
    fn secrets_are_kept_only_as_hashes() {
        let s = Store::memory().unwrap();
        let token = s.new_join_token().unwrap();
        let secret = s.join(&token, "eu1", None, 1).unwrap();
        let all: String = s.db().query_row("SELECT group_concat(value) FROM meta", [], |r| r.get(0)).unwrap();
        let sh: String = s.db().query_row("SELECT secret_hash FROM servers", [], |r| r.get(0)).unwrap();
        assert!(!all.contains(&token) && !sh.contains(&secret));
    }

    #[test]
    fn heartbeats_are_kept_and_read_back_as_members() {
        let s = Store::memory().unwrap();
        let token = s.new_join_token().unwrap();
        s.join(&token, "eu1", None, 1).unwrap();
        assert_eq!(s.members().unwrap()[0].version, "", "not reported yet");
        let updater = Updater {
            state: "ok".into(),
            version: "0.2.0".into(),
            at: 77,
        };
        s.heartbeat(
            "eu1",
            &Report {
                updater: Some(&updater),
                ..report("0.2.0")
            },
            50,
        )
        .unwrap();
        let m = &s.members().unwrap()[0];
        assert_eq!((m.version.as_str(), m.auto_update, m.players, m.last_seen), ("0.2.0", true, 2, 50));
        assert_eq!(m.updater.as_ref(), Some(&updater));
        // A failure on file is set aside by a retry, for that server or all.
        let failed = Updater {
            state: "failed".into(),
            version: "0.2.1".into(),
            at: 90,
        };
        s.heartbeat(
            "eu1",
            &Report {
                updater: Some(&failed),
                ..report("0.2.0")
            },
            60,
        )
        .unwrap();
        assert_eq!(s.members().unwrap()[0].cleared, None);
        assert_eq!(s.retry(Some("nobody")).unwrap(), 0);
        assert_eq!(s.retry(Some("eu1")).unwrap(), 1);
        assert_eq!(s.members().unwrap()[0].cleared, Some(90));
        assert_eq!(s.retry(None).unwrap(), 1);
        assert!(s.remove_server("eu1").unwrap());
        assert!(!s.remove_server("eu1").unwrap());
    }

    #[test]
    fn the_rollout_and_the_releases_are_kept() {
        let s = Store::memory().unwrap();
        assert_eq!(s.rollout().unwrap(), Rollout::default());
        let r = Rollout {
            target: Some("0.2.0".into()),
            stage: Stage::Halted,
            paused: true,
            note: "n".into(),
            ..Rollout::default()
        };
        s.save_rollout(&r).unwrap();
        assert_eq!(s.rollout().unwrap(), r);
        let was = s.with_rollout(|r| std::mem::replace(&mut r.pinned, true)).unwrap();
        assert!(!was && s.rollout().unwrap().pinned);
        s.record_release("0.2.0", 5).unwrap();
        s.record_release("0.2.0", 6).unwrap();
        assert_eq!(s.releases().unwrap(), ["0.2.0"]);
    }
}
