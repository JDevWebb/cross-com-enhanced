//! What the coordinator keeps, in one SQLite file: the member servers (their secrets only as
//! hashes), the signed releases it has seen, the one rollout, and the join token's hash. The
//! service and the admin's commands share the file, so a command takes effect at the service's next
//! tick with no other channel.

use std::net::IpAddr;
use std::path::Path;
use std::sync::Mutex;
use std::sync::MutexGuard;

use rusqlite::params;
use rusqlite::Connection;
use rusqlite::OptionalExtension;
use sha2::Digest;
use sha2::Sha256;

use crate::rollout::LinkSeen;
use crate::rollout::Member;
use crate::rollout::Role;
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
    /// Its relay's ports in use.
    pub relay_ports: u32,
    pub updater: Option<&'a Updater>,
    /// What it says it is (shown, never taken for its role).
    pub role_seen: Option<Role>,
    /// The relay link protocol it speaks.
    pub protocol: Option<u16>,
}

/// A relay node as a matchmaking server's heartbeat says it sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeView {
    pub id: String,
    pub up: bool,
    pub protocol: Option<u16>,
    pub flaps: u64,
}

/// What the admin sets for a member (never the member itself).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Setting {
    Role(Role),
    /// A region code ([`valid_region`]), or none.
    Region(Option<String>),
    /// The only address its joins and heartbeats are taken from, or none.
    PinnedIp(Option<IpAddr>),
    /// Its relay ports ([`port_range`]), or none.
    Ports(Option<String>),
    Enabled(bool),
}

#[must_use]
pub fn hash(secret: &str) -> String {
    Sha256::digest(secret.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

/// The secret hash of a member an admin has reset (`reset-server`): no secret hashes to it, and
/// the next join with the token takes the id, once.
const RESET: &str = "";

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
        add_columns(&conn)?;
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
    /// needs that server's current secret (`current`), or an admin's `reset-server` since, so the
    /// token alone never takes over a member, however long it has been silent: a member may be a
    /// relay that is handed players' addresses.
    pub fn join(&self, token: &str, id: &str, current: Option<&str>, now: i64) -> Result<String, JoinError> {
        if !valid_id(id) {
            return Err(JoinError::Id);
        }
        if !self.is_join_token(token) {
            return Err(JoinError::Token);
        }
        let secret = random_secret();
        let db = self.db();
        let existing: Option<String> = db
            .query_row("SELECT secret_hash FROM servers WHERE id = ?1", [id], |r| r.get(0))
            .optional()
            .map_err(|_| JoinError::Taken)?;
        match existing {
            None => db
                .execute("INSERT INTO servers (id, secret_hash, joined_at) VALUES (?1, ?2, ?3)", params![id, hash(&secret), now])
                .map_err(|_| JoinError::Taken)?,
            // Reset by an admin (a server that lost its secret), or its own secret (a new one for
            // the old). What an admin set for the member stays.
            Some(old) if old == RESET || current.is_some_and(|c| crate::same(old.as_bytes(), hash(c).as_bytes())) => db
                .execute("UPDATE servers SET secret_hash = ?2 WHERE id = ?1", params![id, hash(&secret)])
                .map_err(|_| JoinError::Taken)?,
            Some(_) => return Err(JoinError::Taken),
        };
        Ok(secret)
    }

    /// An admin forgets a member's secret: the secret stops working at once, and the next join
    /// with the token takes the id (once), keeping what the admin set for it. For a server that
    /// lost its secret, or one whose host may have been compromised. Gives whether there's such a
    /// member.
    pub fn reset_server(&self, id: &str) -> Result<bool, String> {
        self.db()
            .execute("UPDATE servers SET secret_hash = ?2 WHERE id = ?1", params![id, RESET])
            .map(|n| n > 0)
            .map_err(|e| e.to_string())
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
                "UPDATE servers SET version = ?2, auto_update = ?3, players = ?4, last_seen = ?5, updater_state = ?6, updater_version = ?7, updater_at = ?8, relay_ports = ?9,
                        role_seen = ?10, protocol = ?11 WHERE id = ?1",
                params![
                    id,
                    report.version,
                    report.auto_update,
                    report.players,
                    now,
                    report.updater.map(|u| u.state.as_str()),
                    report.updater.map(|u| u.version.as_str()),
                    report.updater.map(|u| u.at),
                    report.relay_ports,
                    report.role_seen.map(Role::name),
                    report.protocol
                ],
            )
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    /// What the matchmaking server `mm` says of its relay nodes: kept on each member it names that
    /// the admin made a relay (others are ignored), for the admin to see. Gives how many were kept.
    pub fn mm_view(&self, mm: &str, nodes: &[NodeView], now: i64) -> Result<usize, String> {
        let db = self.db();
        let mut kept = 0;
        for node in nodes {
            if node.id == mm {
                continue;
            }
            kept += db
                .execute(
                    "UPDATE servers SET link_up = ?2, link_protocol = ?3, link_flaps = ?4, link_at = ?5 WHERE id = ?1 AND role = 'relay'",
                    params![node.id, node.up, node.protocol, node.flaps, now],
                )
                .map_err(|e| e.to_string())?;
        }
        Ok(kept)
    }

    /// Every member server, as the rollout sees them. A server that hasn't reported yet has no
    /// version and takes no updates.
    pub fn members(&self) -> Result<Vec<Member>, String> {
        let db = self.db();
        let mut stmt = db
            .prepare(
                "SELECT id, version, auto_update, players, last_seen, updater_state, updater_version, updater_at, cleared_at,
                        relay_ports, role, region, pinned_ip, ports, enabled, role_seen, protocol, link_up, link_protocol, link_at, link_flaps
                 FROM servers ORDER BY id",
            )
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
                    relay_ports: r.get(9)?,
                    last_seen: r.get(4)?,
                    updater: state.zip(version).map(|(state, version)| Updater {
                        state,
                        version,
                        at: r.get::<_, Option<i64>>(7).ok().flatten().unwrap_or(0),
                    }),
                    cleared: r.get(8)?,
                    role: Role::parse(&r.get::<_, String>(10)?).unwrap_or_default(),
                    region: r.get(11)?,
                    pinned_ip: r.get(12)?,
                    ports: r.get(13)?,
                    enabled: r.get(14)?,
                    role_seen: r.get::<_, Option<String>>(15)?.as_deref().and_then(Role::parse),
                    protocol: r.get(16)?,
                    link: match (r.get::<_, Option<bool>>(17)?, r.get::<_, Option<i64>>(19)?) {
                        (Some(up), Some(at)) => Some(LinkSeen {
                            up,
                            protocol: r.get(18)?,
                            flaps: r.get(20)?,
                            at,
                        }),
                        _ => None,
                    },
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

    /// The admin sets something for a member. Gives whether there's such a member.
    pub fn set(&self, id: &str, setting: &Setting) -> Result<bool, String> {
        let (column, value): (&str, rusqlite::types::Value) = match setting {
            Setting::Role(r) => ("role", r.name().to_owned().into()),
            Setting::Region(r) => {
                if r.as_deref().is_some_and(|r| !valid_region(r)) {
                    return Err("a region is 1-16 lower-case letters, digits and hyphens (such as eu or asia-ne)".into());
                }
                ("region", r.clone().into())
            }
            Setting::PinnedIp(ip) => ("pinned_ip", ip.map(|ip| ip.to_canonical().to_string()).into()),
            Setting::Ports(p) => {
                let kept = match p {
                    Some(p) => Some(port_range(p).ok_or("ports are a range such as 21032-21047, or one port")?),
                    None => None,
                };
                ("ports", kept.into())
            }
            Setting::Enabled(on) => ("enabled", i64::from(*on).into()),
        };
        self.db()
            .execute(&format!("UPDATE servers SET {column} = ?2 WHERE id = ?1"), params![id, value])
            .map(|n| n > 0)
            .map_err(|e| e.to_string())
    }

    /// The address a member's joins and heartbeats must come from, if the admin pinned one.
    pub fn pinned_ip(&self, id: &str) -> Result<Option<IpAddr>, String> {
        let kept: Option<Option<String>> = self
            .db()
            .query_row("SELECT pinned_ip FROM servers WHERE id = ?1", [id], |r| r.get(0))
            .optional()
            .map_err(|e| e.to_string())?;
        kept.flatten()
            .map(|ip| ip.parse().map_err(|_| format!("{id}'s pinned address {ip:?} isn't one")))
            .transpose()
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

/// Columns added to `servers` since the first release, for files made before them: what the admin
/// sets for a member, its relay ports in use, what it says it is and speaks, and how the
/// matchmaking server sees it, and how often its link has gone down.
const ADDED: [(&str, &str); 12] = [
    ("role", "TEXT NOT NULL DEFAULT 'none'"),
    ("region", "TEXT"),
    ("pinned_ip", "TEXT"),
    ("ports", "TEXT"),
    ("enabled", "INTEGER NOT NULL DEFAULT 0"),
    ("relay_ports", "INTEGER NOT NULL DEFAULT 0"),
    ("role_seen", "TEXT"),
    ("protocol", "INTEGER"),
    ("link_up", "INTEGER"),
    ("link_protocol", "INTEGER"),
    ("link_at", "INTEGER"),
    ("link_flaps", "INTEGER NOT NULL DEFAULT 0"),
];

fn add_columns(conn: &Connection) -> Result<(), String> {
    let have: Vec<String> = {
        let mut stmt = conn.prepare("SELECT name FROM pragma_table_info('servers')").map_err(|e| e.to_string())?;
        let rows = stmt.query_map([], |r| r.get(0)).map_err(|e| e.to_string())?;
        rows.collect::<Result<_, _>>().map_err(|e| e.to_string())?
    };
    for (name, kind) in ADDED {
        if !have.iter().any(|h| h == name) {
            conn.execute_batch(&format!("ALTER TABLE servers ADD COLUMN {name} {kind}")).map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

/// A region code: 1-16 lower-case letters, digits and hyphens (`eu`, `asia-ne`).
#[must_use]
pub fn valid_region(region: &str) -> bool {
    (1..=16).contains(&region.len()) && region.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// A port range, `21032-21047` or one port, as kept: `None` if it isn't one.
#[must_use]
pub fn port_range(text: &str) -> Option<String> {
    let port = |p: &str| p.trim().parse::<u16>().ok().filter(|&p| p > 0);
    let (first, last) = match text.split_once('-') {
        Some((a, b)) => (port(a)?, port(b)?),
        None => (port(text)?, port(text)?),
    };
    (first <= last).then(|| if first == last { first.to_string() } else { format!("{first}-{last}") })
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
            relay_ports: 0,
            updater: None,
            role_seen: None,
            protocol: None,
        }
    }

    #[test]
    fn what_a_member_says_it_is_and_the_matchmaking_servers_view_are_kept_apart_from_its_role() {
        let s = Store::memory().unwrap();
        let token = s.new_join_token().unwrap();
        for id in ["eu1", "seoul", "other"] {
            s.join(&token, id, None, 1).unwrap();
        }
        s.set("eu1", &Setting::Role(Role::Mm)).unwrap();
        s.set("seoul", &Setting::Role(Role::Relay)).unwrap();
        s.heartbeat(
            "seoul",
            &Report {
                role_seen: Some(Role::Mm),
                protocol: Some(2),
                ..report("0.2.0")
            },
            5,
        )
        .unwrap();
        let view = |id: &str, up, flaps| NodeView {
            id: id.into(),
            up,
            protocol: up.then_some(2),
            flaps,
        };
        assert_eq!(
            s.mm_view("eu1", &[view("seoul", true, 38), view("other", true, 0), view("eu1", true, 0), view("ghost", true, 0)], 7)
                .unwrap(),
            1,
            "relays only"
        );
        let members = s.members().unwrap();
        let get = |id: &str| members.iter().find(|m| m.id == id).unwrap().clone();
        let seoul = get("seoul");
        assert_eq!((seoul.role, seoul.role_seen, seoul.protocol), (Role::Relay, Some(Role::Mm), Some(2)));
        assert_eq!(
            seoul.link,
            Some(LinkSeen {
                up: true,
                protocol: Some(2),
                flaps: 38,
                at: 7
            })
        );
        assert_eq!((get("other").link, get("eu1").link), (None, None));
        s.mm_view("eu1", &[view("seoul", false, 39)], 9).unwrap();
        assert_eq!(
            s.members().unwrap().iter().find(|m| m.id == "seoul").unwrap().link,
            Some(LinkSeen {
                up: false,
                protocol: None,
                flaps: 39,
                at: 9
            })
        );
    }

    #[test]
    fn the_admin_sets_role_region_address_ports_and_the_switch() {
        let s = Store::memory().unwrap();
        let token = s.new_join_token().unwrap();
        s.join(&token, "seoul", None, 1).unwrap();
        let m = &s.members().unwrap()[0];
        assert_eq!(
            (m.role, &m.region, &m.pinned_ip, &m.ports, m.enabled),
            (Role::None, &None, &None, &None, false),
            "nothing until the admin says"
        );
        assert!(s.set("seoul", &Setting::Role(Role::Relay)).unwrap());
        assert!(s.set("seoul", &Setting::Region(Some("asia-ne".into()))).unwrap());
        assert!(s.set("seoul", &Setting::PinnedIp(Some("::ffff:198.51.100.7".parse().unwrap()))).unwrap());
        assert!(s.set("seoul", &Setting::Ports(Some(" 21032 - 21047".into()))).unwrap());
        assert!(s.set("seoul", &Setting::Enabled(true)).unwrap());
        assert!(!s.set("nobody", &Setting::Enabled(true)).unwrap());
        assert!(s.set("seoul", &Setting::Region(Some("Asia NE".into()))).is_err());
        assert!(s.set("seoul", &Setting::Ports(Some("21047-21032".into()))).is_err());
        assert!(s.set("seoul", &Setting::Ports(Some("0".into()))).is_err());
        let m = &s.members().unwrap()[0];
        assert_eq!(
            (m.role, m.region.as_deref(), m.pinned_ip.as_deref(), m.ports.as_deref(), m.enabled),
            (Role::Relay, Some("asia-ne"), Some("198.51.100.7"), Some("21032-21047"), true)
        );
        assert_eq!(s.pinned_ip("seoul").unwrap(), Some("198.51.100.7".parse().unwrap()));
        assert_eq!(s.pinned_ip("nobody").unwrap(), None);
        // A heartbeat changes none of it, and keeps the relay's ports in use.
        s.heartbeat(
            "seoul",
            &Report {
                relay_ports: 3,
                ..report("0.2.0")
            },
            5,
        )
        .unwrap();
        let m = &s.members().unwrap()[0];
        assert_eq!((m.role, m.enabled, m.relay_ports), (Role::Relay, true, 3));
        // Taken off again.
        s.set("seoul", &Setting::PinnedIp(None)).unwrap();
        s.set("seoul", &Setting::Region(None)).unwrap();
        assert_eq!(s.pinned_ip("seoul").unwrap(), None);
        assert_eq!(s.members().unwrap()[0].region, None);
        // A reset keeps them: it's the same member.
        s.reset_server("seoul").unwrap();
        s.join(&token, "seoul", None, 9).unwrap();
        assert_eq!(s.members().unwrap()[0].role, Role::Relay);
    }

    #[test]
    fn a_file_from_before_roles_gets_the_new_columns() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.db");
        {
            let old = Connection::open(&path).unwrap();
            old.execute_batch(
                "CREATE TABLE servers (
                   id TEXT PRIMARY KEY, secret_hash TEXT NOT NULL, joined_at INTEGER NOT NULL,
                   version TEXT NOT NULL DEFAULT '', auto_update INTEGER NOT NULL DEFAULT 0,
                   players INTEGER NOT NULL DEFAULT 0, last_seen INTEGER NOT NULL DEFAULT 0,
                   updater_state TEXT, updater_version TEXT, updater_at INTEGER, cleared_at INTEGER);
                 INSERT INTO servers (id, secret_hash, joined_at, version) VALUES ('eu1', 'h', 1, '0.1.12');",
            )
            .unwrap();
        }
        let s = Store::open(&path).unwrap();
        let m = &s.members().unwrap()[0];
        assert_eq!(
            (m.id.as_str(), m.version.as_str(), m.role, m.enabled, m.relay_ports),
            ("eu1", "0.1.12", Role::None, false, 0)
        );
        drop(s);
        // And opening it again changes nothing.
        let s = Store::open(&path).unwrap();
        assert!(s.set("eu1", &Setting::Role(Role::Mm)).unwrap());
    }

    #[test]
    fn port_ranges_and_regions() {
        assert_eq!(port_range("21032-21047").as_deref(), Some("21032-21047"));
        assert_eq!(port_range("21032").as_deref(), Some("21032"));
        assert_eq!(port_range("21032-21032").as_deref(), Some("21032"));
        for bad in ["", "x", "1-", "-1", "0-5", "5-4", "1-70000", "1-2-3"] {
            assert_eq!(port_range(bad), None, "{bad:?}");
        }
        assert!(valid_region("eu") && valid_region("asia-se"));
        assert!(!valid_region("") && !valid_region("EU") && !valid_region("a b") && !valid_region(&"a".repeat(17)));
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
        // However long a member has been silent, the token alone doesn't take it over.
        s.heartbeat("eu1", &report("0.2.0"), 100).unwrap();
        assert_eq!(s.join(&token, "eu1", None, 100 + 86_400 * 30), Err(JoinError::Taken));
        assert_eq!(s.server_for(&new).as_deref(), Some("eu1"), "its secret still works");
        // An admin's reset kills its secret and lets one join with the token through.
        assert!(!s.reset_server("nobody").unwrap());
        assert!(s.reset_server("eu1").unwrap());
        assert_eq!(s.server_for(&new), None, "the reset secret is dead");
        assert_eq!(s.server_for(""), None, "nothing is the reset member's secret");
        let again = s.join(&token, "eu1", None, 200).unwrap();
        assert_eq!(s.server_for(&again).as_deref(), Some("eu1"));
        assert_eq!(s.join(&token, "eu1", None, 201), Err(JoinError::Taken), "once");
        assert_eq!(s.members().unwrap()[0].version, "0.2.0", "the member is the same one");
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
