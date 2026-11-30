//! Progress brought over from another server: a player's statistics as the game held them while
//! it played there, found by their launcher and sent signed by their identity
//! (`POST /api/import-progress`, see `api`).
//!
//! The launcher reads them from the game's own memory, and it's open source: anyone can send any
//! numbers. So an import is taken on the server's terms, not the launcher's:
//! - once per account (an operator can undo one, which lets the player try again);
//! - only what a profile can hold: the rows the game itself could write (`stats`' limits), no
//!   challenge numbers (board 18: about friends there), no Career character above level 80 (the
//!   game's highest: 50, and 10 more for each of its three DLC packs) and no negative leaderboard
//!   number;
//! - the account's rows from before are kept with it, so undoing it puts them back;
//! - and the account is left off the leaderboard until it has played a ranked match here (the
//!   game's first op-0 write: what a match earned), so imported numbers alone don't rank.
//!
//! An import sets each row it brings (as the game's own op 2 would), and leaves the account's
//! other rows as they were.

use std::collections::HashSet;

use crosscom_identity::import::Row;
use rusqlite::params;
use rusqlite::OptionalExtension;

use crate::stats::Store;

/// The challenges' numbers: not brought over.
const CHALLENGE_BOARD: u8 = 18;
/// The Career characters' board, its level column, and the highest level: the game's level table
/// goes to 80 (a player's own cap is 50, and 10 more for each DLC pack the game has), and it
/// clamps a character it loads to that.
const CHARACTERS: u8 = 2;
const LEVEL: u8 = 4;
const MAX_LEVEL: i32 = 80;

/// One import, for an operator: the account, when, how many rows, and whether it has played here
/// since.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Import {
    pub pid: u32,
    pub time: i64,
    pub rows: u32,
    pub played: bool,
}

/// Why an import wasn't taken.
#[derive(Debug, PartialEq, Eq)]
pub enum Refused {
    /// The account has brought its progress over before.
    Already,
    /// Something no game could have written; the reason, for the player.
    Unlikely(String),
    /// More than an account may keep.
    TooMuch,
    Database,
}

fn i32_of(value: &[u8]) -> Option<i32> {
    Some(i32::from_le_bytes(value.try_into().ok()?))
}

/// The rows of `rows` an import takes, or why it takes none.
fn taken(rows: Vec<Row>) -> Result<Vec<Row>, Refused> {
    let rows: Vec<Row> = rows.into_iter().filter(|r| r.board != CHALLENGE_BOARD).collect();
    for row in &rows {
        if !row.valid() {
            return Err(Refused::Unlikely("a statistic isn't well formed".into()));
        }
        let int = (row.kind == 1).then(|| i32_of(&row.value)).flatten();
        if row.board == CHARACTERS && row.column == LEVEL && int.is_some_and(|l| !(0..=MAX_LEVEL).contains(&l)) {
            return Err(Refused::Unlikely(format!("a Career character is above level {MAX_LEVEL}")));
        }
        if row.kind == 1 && crate::leaderboard::ranked(row.board, &row.keys, row.column) && int.is_some_and(|n| n < 0) {
            return Err(Refused::Unlikely("a leaderboard number is negative".into()));
        }
    }
    if rows.is_empty() {
        return Err(Refused::Unlikely("there's nothing to bring over".into()));
    }
    Ok(rows)
}

fn keys_blob(keys: &[u32]) -> Vec<u8> {
    keys.iter().flat_map(|k| k.to_le_bytes()).collect()
}

fn keys_from_blob(blob: &[u8]) -> Vec<u32> {
    blob.chunks_exact(4).map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect()
}

impl Store {
    pub(crate) fn create_imports(db: &rusqlite::Connection) -> rusqlite::Result<()> {
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS imports (
                pid INTEGER PRIMARY KEY,
                time INTEGER NOT NULL,
                rows INTEGER NOT NULL,
                before BLOB NOT NULL,
                played INTEGER NOT NULL DEFAULT 0
            );",
        )
    }

    /// Brings `rows` into `pid`'s statistics at `time`, all or nothing: how many were taken, or
    /// why none were.
    pub fn import(&self, pid: u32, time: i64, rows: Vec<Row>) -> Result<usize, Refused> {
        let rows = taken(rows)?;
        let db_error = |_| Refused::Database;
        let mut db = self.lock();
        let tx = db.transaction().map_err(db_error)?;
        let already: Option<i64> = tx.query_row("SELECT time FROM imports WHERE pid = ?1", [pid], |r| r.get(0)).optional().map_err(db_error)?;
        if already.is_some() {
            return Err(Refused::Already);
        }
        let before = {
            let mut query = tx
                .prepare("SELECT type, board, keys, col, value FROM player_stats WHERE pid = ?1 ORDER BY type, board, keys, col")
                .map_err(db_error)?;
            let before = query
                .query_map([pid], |r| {
                    Ok(Row {
                        kind: r.get(0)?,
                        board: r.get(1)?,
                        keys: keys_from_blob(&r.get::<_, Vec<u8>>(2)?),
                        column: r.get(3)?,
                        value: r.get(4)?,
                    })
                })
                .map_err(db_error)?
                .collect::<rusqlite::Result<Vec<Row>>>()
                .map_err(db_error)?;
            crosscom_identity::import::encode(&before)
        };
        {
            let mut set = tx
                .prepare("INSERT OR REPLACE INTO player_stats (pid, type, board, keys, col, value) VALUES (?1, ?2, ?3, ?4, ?5, ?6)")
                .map_err(db_error)?;
            for row in &rows {
                set.execute(params![pid, row.kind, row.board, keys_blob(&row.keys), row.column, row.value])
                    .map_err(db_error)?;
            }
        }
        if !Self::within_limits(&tx, pid).map_err(db_error)? {
            return Err(Refused::TooMuch);
        }
        tx.execute(
            "INSERT INTO imports (pid, time, rows, before) VALUES (?1, ?2, ?3, ?4)",
            params![pid, time, rows.len(), before],
        )
        .map_err(db_error)?;
        tx.commit().map_err(db_error)?;
        Ok(rows.len())
    }

    /// Every import, newest first.
    pub fn imports(&self) -> rusqlite::Result<Vec<Import>> {
        let db = self.lock();
        let mut query = db.prepare("SELECT pid, time, rows, played FROM imports ORDER BY time DESC")?;
        let rows = query.query_map([], |r| {
            Ok(Import {
                pid: r.get(0)?,
                time: r.get(1)?,
                rows: r.get(2)?,
                played: r.get(3)?,
            })
        })?;
        rows.collect()
    }

    /// Undoes `pid`'s import: their statistics as they were before it (what they've played
    /// since goes too), and they may import again. Whether they had one.
    pub fn undo_import(&self, pid: u32) -> rusqlite::Result<bool> {
        let mut db = self.lock();
        let tx = db.transaction()?;
        let before: Option<Vec<u8>> = tx.query_row("SELECT before FROM imports WHERE pid = ?1", [pid], |r| r.get(0)).optional()?;
        let Some(before) = before else { return Ok(false) };
        tx.execute("DELETE FROM player_stats WHERE pid = ?1", [pid])?;
        {
            let mut set = tx.prepare("INSERT INTO player_stats (pid, type, board, keys, col, value) VALUES (?1, ?2, ?3, ?4, ?5, ?6)")?;
            for row in crosscom_identity::import::decode(&before).unwrap_or_default() {
                set.execute(params![pid, row.kind, row.board, keys_blob(&row.keys), row.column, row.value])?;
            }
        }
        tx.execute("DELETE FROM imports WHERE pid = ?1", [pid])?;
        tx.commit()?;
        Ok(true)
    }

    /// The accounts left off the leaderboard: those with an import that haven't played here since.
    pub fn unranked(&self) -> rusqlite::Result<HashSet<u32>> {
        let db = self.lock();
        let mut query = db.prepare_cached("SELECT pid FROM imports WHERE played = 0")?;
        let rows = query.query_map([], |r| r.get(0))?;
        rows.collect()
    }

    /// `pid` has played a match here (the game wrote what it earned).
    pub(crate) fn played(tx: &rusqlite::Transaction, pid: u32) -> rusqlite::Result<()> {
        tx.execute("UPDATE imports SET played = 1 WHERE pid = ?1 AND played = 0", [pid]).map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn int(board: u8, keys: Vec<u32>, column: u8, value: i32) -> Row {
        Row {
            kind: 1,
            board,
            keys,
            column,
            value: value.to_le_bytes().to_vec(),
        }
    }

    impl Store {
        /// Rows as if the game had written them.
        fn import_raw(&self, pid: u32, rows: &[Row]) {
            let db = self.lock();
            for row in rows {
                db.execute(
                    "INSERT OR REPLACE INTO player_stats (pid, type, board, keys, col, value) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![pid, row.kind, row.board, keys_blob(&row.keys), row.column, row.value],
                )
                .unwrap();
            }
        }

        /// A stored Int32.
        fn value(&self, pid: u32, board: u8, keys: &[u32], column: u8) -> Option<i32> {
            let db = self.lock();
            db.query_row(
                "SELECT value FROM player_stats WHERE pid = ?1 AND type = 1 AND board = ?2 AND keys = ?3 AND col = ?4",
                params![pid, board, keys_blob(keys), column],
                |r| r.get::<_, Vec<u8>>(0),
            )
            .optional()
            .unwrap()
            .and_then(|v| i32_of(&v))
        }
    }

    fn profile() -> Vec<Row> {
        vec![
            int(2, vec![0], 1, 412_337),
            int(2, vec![0], 3, 23),
            int(2, vec![0], 4, 34),
            int(10, vec![2], 2, 40),
            int(18, vec![1], 1, 7),
        ]
    }

    #[test]
    fn an_account_brings_its_progress_over_once_and_an_operator_can_undo_it() {
        let store = Store::in_memory().unwrap();
        // What the account had here: its own slot 1, and a level for slot 0 the import replaces.
        store.import_raw(5, &[int(2, vec![1], 1, 10), int(2, vec![0], 4, 1)]);
        assert_eq!(store.import(5, 100, profile()), Ok(4), "the challenge's number left out");
        assert_eq!(store.value(5, 2, &[0], 4), Some(34));
        assert_eq!(store.value(5, 2, &[0], 1), Some(412_337));
        assert_eq!(store.value(5, 2, &[1], 1), Some(10), "the rest kept");
        assert_eq!(store.value(5, 18, &[1], 1), None);
        assert_eq!(store.import(5, 200, profile()), Err(Refused::Already));
        assert_eq!(
            store.imports().unwrap(),
            vec![Import {
                pid: 5,
                time: 100,
                rows: 4,
                played: false
            }]
        );

        assert!(store.undo_import(5).unwrap());
        assert_eq!(store.value(5, 2, &[0], 4), Some(1), "as before");
        assert_eq!(store.value(5, 2, &[0], 1), None);
        assert_eq!(store.value(5, 2, &[1], 1), Some(10));
        assert!(!store.undo_import(5).unwrap());
        assert_eq!(store.import(5, 300, profile()), Ok(4), "may import again");
    }

    #[test]
    fn what_no_game_could_write_isnt_taken() {
        let store = Store::in_memory().unwrap();
        let mut high = profile();
        high[2] = int(2, vec![0], 4, 81);
        assert!(matches!(store.import(5, 1, high), Err(Refused::Unlikely(_))));
        let mut below_zero = profile();
        below_zero[2] = int(2, vec![0], 4, -1);
        assert!(matches!(store.import(5, 1, below_zero), Err(Refused::Unlikely(_))));
        let mut negative = profile();
        negative[3] = int(10, vec![2], 2, -1);
        assert!(matches!(store.import(5, 1, negative), Err(Refused::Unlikely(_))));
        assert!(matches!(store.import(5, 1, vec![int(18, vec![1], 1, 7)]), Err(Refused::Unlikely(_))), "nothing left");
        let many: Vec<Row> = (0..2000).flat_map(|k| (0..40).map(move |c| int(4, vec![k], c, 1))).collect();
        assert_eq!(store.import(5, 1, many), Err(Refused::TooMuch));
        assert_eq!(store.value(5, 2, &[0], 4), None, "nothing of a refused import is kept");
        assert!(store.imports().unwrap().is_empty());
    }

    #[test]
    fn a_character_up_to_the_games_highest_level_is_taken() {
        // 50 without DLC; each of the three packs adds 10.
        for (pid, level) in [(5, 50), (6, 51), (7, 60), (8, 80)] {
            let store = Store::in_memory().unwrap();
            let mut rows = profile();
            rows[2] = int(2, vec![0], 4, level);
            assert_eq!(store.import(pid, 1, rows), Ok(4), "level {level}");
            assert_eq!(store.value(pid, 2, &[0], 4), Some(level));
        }
        // Another board's column 4 isn't a level.
        let store = Store::in_memory().unwrap();
        let mut rows = profile();
        rows.push(int(10, vec![0], 4, 5000));
        assert_eq!(store.import(5, 1, rows), Ok(5));
    }

    #[test]
    fn an_import_is_unranked_until_a_match_is_played_here() {
        let store = Store::in_memory().unwrap();
        store.import(5, 1, profile()).unwrap();
        assert!(store.unranked().unwrap().contains(&5));
        store.played_a_match(5);
        assert!(store.unranked().unwrap().is_empty());
        assert!(store.imports().unwrap()[0].played);
    }
}
