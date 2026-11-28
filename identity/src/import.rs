//! Progress brought over from another server: the rows the launcher found and the server keeps,
//! as both sides encode them for the identity's signature.
//!
//! A row is one stored statistic as the game's PlayerStatistics protocol has it: the value's type
//! (1 to 5: Int32, Int64, Float, String, Blob, as the protocol's send methods number them), the
//! board, the row's keys, the column and the value as encoded on the wire (a string or blob with
//! its u16 length first).

use crate::host_key;

/// The most rows an import carries (a whole profile is a few hundred).
pub const MAX_ROWS: usize = 4096;
/// The most keys a row has, and the longest value (as the server keeps them).
pub const MAX_KEYS: usize = 16;
pub const MAX_VALUE: usize = 1026;

/// One statistic.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Row {
    /// 1 Int32, 2 Int64, 3 Float, 4 String, 5 Blob.
    pub kind: u8,
    pub board: u8,
    pub keys: Vec<u32>,
    pub column: u8,
    /// As encoded on the wire.
    pub value: Vec<u8>,
}

impl Row {
    /// Whether it's well formed: a known type, a value of its type's size, not too many keys.
    #[must_use]
    pub fn valid(&self) -> bool {
        let size_ok = match self.kind {
            1 | 3 => self.value.len() == 4,
            2 => self.value.len() == 8,
            4 | 5 => self.value.len() >= 2 && self.value.len() <= MAX_VALUE && usize::from(u16::from_le_bytes([self.value[0], self.value[1]])) == self.value.len() - 2,
            _ => false,
        };
        size_ok && self.keys.len() <= MAX_KEYS
    }
}

/// The rows, encoded the one way both sides agree on: each row's type, board, key count, keys
/// (u32 LE), column, value length (u16 LE) and value, in the order given.
#[must_use]
pub fn encode(rows: &[Row]) -> Vec<u8> {
    let mut out = Vec::new();
    for row in rows {
        out.push(row.kind);
        out.push(row.board);
        #[allow(clippy::cast_possible_truncation)] // valid rows have at most MAX_KEYS
        out.push(row.keys.len() as u8);
        for key in &row.keys {
            out.extend_from_slice(&key.to_le_bytes());
        }
        out.push(row.column);
        #[allow(clippy::cast_possible_truncation)] // valid values are at most MAX_VALUE
        out.extend_from_slice(&(row.value.len() as u16).to_le_bytes());
        out.extend_from_slice(&row.value);
    }
    out
}

/// The rows `bytes` encodes ([`encode`]), if it's exactly that: every row valid, nothing left
/// over, at most [`MAX_ROWS`].
#[must_use]
pub fn decode(bytes: &[u8]) -> Option<Vec<Row>> {
    fn take<'a>(bytes: &'a [u8], at: &mut usize, n: usize) -> Option<&'a [u8]> {
        let piece = bytes.get(*at..at.checked_add(n)?)?;
        *at += n;
        Some(piece)
    }
    let mut rows = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        let head = take(bytes, &mut at, 3)?;
        let (kind, board, keys) = (head[0], head[1], usize::from(head[2]));
        if keys > MAX_KEYS {
            return None;
        }
        let keys = take(bytes, &mut at, 4 * keys)?
            .chunks_exact(4)
            .map(|k| u32::from_le_bytes([k[0], k[1], k[2], k[3]]))
            .collect();
        let column = take(bytes, &mut at, 1)?[0];
        let len = take(bytes, &mut at, 2)?;
        let len = usize::from(u16::from_le_bytes([len[0], len[1]]));
        let value = take(bytes, &mut at, len)?.to_vec();
        let row = Row { kind, board, keys, column, value };
        if !row.valid() || rows.len() == MAX_ROWS {
            return None;
        }
        rows.push(row);
    }
    Some(rows)
}

/// The rows' SHA-256, in hex.
#[must_use]
pub fn digest(rows: &[Row]) -> String {
    ring::digest::digest(&ring::digest::SHA256, &encode(rows))
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// What a player signs to bring `rows` into their account on `host`.
#[must_use]
pub fn message(host: &str, time: i64, rows: &[Row]) -> String {
    format!("cross-com/import-progress/v1\n{}\n{time}\n{}", host_key(host), digest(rows))
}

impl crate::Identity {
    /// What a server needs to take `rows` into this identity's account.
    #[must_use]
    pub fn sign_import(&self, host: &str, time: i64, rows: &[Row]) -> String {
        self.sign(&message(host, time, rows))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(kind: u8, value: Vec<u8>) -> Row {
        Row {
            kind,
            board: 2,
            keys: vec![0],
            column: 1,
            value,
        }
    }

    #[test]
    fn rows_are_checked_by_their_type() {
        assert!(row(1, vec![1, 0, 0, 0]).valid());
        assert!(!row(1, vec![1, 0, 0]).valid());
        assert!(row(2, vec![0; 8]).valid());
        assert!(row(4, vec![2, 0, b'a', 0]).valid());
        assert!(!row(4, vec![5, 0, b'a']).valid(), "length says more than there is");
        assert!(!row(9, vec![0; 4]).valid());
    }

    #[test]
    fn rows_decode_as_they_were_encoded_and_nothing_else_does() {
        let rows = vec![
            row(1, vec![1, 0, 0, 0]),
            row(4, vec![2, 0, b'a', 0]),
            Row {
                keys: vec![],
                ..row(2, vec![0; 8])
            },
        ];
        let bytes = encode(&rows);
        assert_eq!(decode(&bytes), Some(rows));
        assert_eq!(decode(&[]), Some(vec![]));
        assert_eq!(decode(&bytes[..bytes.len() - 1]), None, "cut short");
        let mut more = bytes.clone();
        more.push(1);
        assert_eq!(decode(&more), None, "something left over");
        assert_eq!(decode(&encode(&[row(1, vec![1, 0])])), None, "an Int32 of two bytes");
    }

    #[test]
    fn a_signature_covers_the_rows_and_the_server() {
        let id = crate::Identity::from_secret(&[3; 32]);
        let rows = vec![row(1, 412_337_i32.to_le_bytes().to_vec())];
        let signature = id.sign_import("play.example.org", 100, &rows);
        assert!(crate::verify(&id.global_id(), &message("PLAY.example.org:443", 100, &rows), &signature));
        let mut changed = rows.clone();
        changed[0].value = 999_999_i32.to_le_bytes().to_vec();
        assert!(!crate::verify(&id.global_id(), &message("play.example.org", 100, &changed), &signature));
        assert!(!crate::verify(&id.global_id(), &message("other.example.org", 100, &rows), &signature));
        assert!(!crate::verify(&id.global_id(), &crate::login_message("play.example.org", 100), &signature), "not a sign-in");
    }
}
