//! Large packets between players, sent in pieces. Some connections drop any UDP packet too big
//! to cross them whole: Cloudflare's WARP loses a packet that has to be split on the way (over
//! about 1250 bytes leaving a player on it, 1400 reaching one), and the game sends packets of up
//! to about 1750 bytes in a match. A player on such a connection lost them, so one joining a
//! match they hosted waited at "Spawning" for good.
//!
//! So a packet to another player larger than [`MAX_DATAGRAM`] is sent as numbered pieces no
//! larger, and the other player's client puts it back together before its game reads it. Pieces
//! go between players only (and through the server's relay, which passes them on as they
//! are): every client the server lets in (0.1.4 or newer) does this.

use std::collections::HashMap;
use std::net::SocketAddrV4;
use std::time::Duration;
use std::time::Instant;

/// The largest packet sent to another player whole: a larger one goes in pieces this size or
/// smaller.
pub const MAX_DATAGRAM: usize = 1200;

/// What starts a piece: no packet of the game's starts so and is this short and consistent.
const MAGIC: [u8; 4] = [0xC7, 0x0C, 0x5D, 0xA1];
/// Magic, the packet's number (u16), the piece's index and the count (u8 each), and the packet's
/// whole length (u16), little-endian.
const HEADER: usize = 10;
/// The most of the packet one piece carries.
const PIECE: usize = MAX_DATAGRAM - HEADER;
/// The largest UDP payload over IPv4.
const MAX_TOTAL: usize = 65_507;
/// How long the pieces of a packet are waited for once the first came.
const HOLD: Duration = Duration::from_secs(2);
/// The most packets waited for at once (anyone can send to the game's socket).
const MAX_WAITING: usize = 32;

/// `data` in pieces, if it's too large to send whole; each piece is a packet of its own.
#[must_use]
pub fn split(number: u16, data: &[u8]) -> Option<Vec<Vec<u8>>> {
    if data.len() <= MAX_DATAGRAM || data.len() > MAX_TOTAL {
        return None;
    }
    let count = data.len().div_ceil(PIECE);
    let total = u16::try_from(data.len()).ok()?;
    let count_byte = u8::try_from(count).ok()?;
    Some(
        data.chunks(PIECE)
            .zip(0u8..)
            .map(|(chunk, index)| {
                let mut piece = Vec::with_capacity(HEADER + chunk.len());
                piece.extend_from_slice(&MAGIC);
                piece.extend_from_slice(&number.to_le_bytes());
                piece.push(index);
                piece.push(count_byte);
                piece.extend_from_slice(&total.to_le_bytes());
                piece.extend_from_slice(chunk);
                piece
            })
            .collect(),
    )
}

/// Whether `packet` starts as a piece does (a quick look, before the address is read).
#[must_use]
pub fn might_be_piece(packet: &[u8]) -> bool {
    packet.len() > HEADER && packet[..4] == MAGIC
}

/// A piece, read from a packet that is one: the packet's number, the piece's index, the count,
/// the packet's length, and what it carries.
fn piece(packet: &[u8]) -> Option<(u16, usize, usize, usize, &[u8])> {
    if packet.len() <= HEADER || packet[..4] != MAGIC {
        return None;
    }
    let number = u16::from_le_bytes([packet[4], packet[5]]);
    let (index, count) = (usize::from(packet[6]), usize::from(packet[7]));
    let total = usize::from(u16::from_le_bytes([packet[8], packet[9]]));
    let carried = &packet[HEADER..];
    // Exactly what `split` makes, or it isn't a piece.
    let consistent =
        total > MAX_DATAGRAM && count == total.div_ceil(PIECE) && index < count && carried.len() == if index + 1 == count { total - PIECE * (count - 1) } else { PIECE };
    consistent.then_some((number, index, count, total, carried))
}

/// What came in.
#[derive(Debug, PartialEq, Eq)]
pub enum Arrived {
    /// A packet of the game's, as it is.
    NotAPiece,
    /// A piece of a packet not yet complete: the game has nothing to read yet.
    Held,
    /// The last piece of a packet: the whole packet.
    Whole(Vec<u8>),
}

struct Waiting {
    first: Instant,
    total: usize,
    pieces: Vec<Option<Vec<u8>>>,
}

/// Puts packets that came in pieces back together.
#[derive(Default)]
pub struct Joiner {
    waiting: HashMap<(SocketAddrV4, u16), Waiting>,
}

impl Joiner {
    /// Takes a packet from `from`.
    pub fn take(&mut self, from: SocketAddrV4, packet: &[u8], now: Instant) -> Arrived {
        let Some((number, index, count, total, carried)) = piece(packet) else {
            return Arrived::NotAPiece;
        };
        self.waiting.retain(|_, w| now.duration_since(w.first) < HOLD);
        let key = (from, number);
        if !self.waiting.contains_key(&key) && self.waiting.len() >= MAX_WAITING {
            return Arrived::Held;
        }
        let w = self.waiting.entry(key).or_insert_with(|| Waiting {
            first: now,
            total,
            pieces: vec![None; count],
        });
        if w.total != total || w.pieces.len() != count {
            // Another packet under the same number (the sender's numbers came round): start again.
            *w = Waiting {
                first: now,
                total,
                pieces: vec![None; count],
            };
        }
        w.pieces[index] = Some(carried.to_vec());
        if w.pieces.iter().any(Option::is_none) {
            return Arrived::Held;
        }
        let w = self.waiting.remove(&key).expect("just found");
        Arrived::Whole(w.pieces.into_iter().flatten().flatten().collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn data(n: usize) -> Vec<u8> {
        (0..n).map(|i| (i * 7 % 251) as u8).collect()
    }

    fn at(s: &str) -> SocketAddrV4 {
        s.parse().unwrap()
    }

    #[test]
    fn small_packets_go_whole() {
        assert_eq!(split(1, &data(MAX_DATAGRAM)), None);
        assert_eq!(split(1, &data(10)), None);
    }

    #[test]
    fn a_large_packet_goes_in_pieces_and_comes_back() {
        let original = data(1751);
        let pieces = split(7, &original).unwrap();
        assert_eq!(pieces.len(), 2);
        assert!(pieces.iter().all(|p| p.len() <= MAX_DATAGRAM));
        let mut j = Joiner::default();
        let now = Instant::now();
        let from = at("2.28.137.33:21032");
        assert_eq!(j.take(from, &pieces[1], now), Arrived::Held, "out of order");
        assert_eq!(j.take(from, &pieces[0], now), Arrived::Whole(original));
        assert!(j.waiting.is_empty());
    }

    #[test]
    fn the_largest_packet_comes_back() {
        let original = data(MAX_TOTAL);
        let pieces = split(1, &original).unwrap();
        let mut j = Joiner::default();
        let now = Instant::now();
        let last = pieces.len() - 1;
        for p in &pieces[..last] {
            assert_eq!(j.take(at("1.2.3.4:5"), p, now), Arrived::Held);
        }
        assert_eq!(j.take(at("1.2.3.4:5"), &pieces[last], now), Arrived::Whole(original));
    }

    #[test]
    fn senders_and_numbers_are_kept_apart() {
        let (a, b) = (data(2000), data(3000));
        let (pa, pb) = (split(1, &a).unwrap(), split(1, &b).unwrap());
        let mut j = Joiner::default();
        let now = Instant::now();
        assert_eq!(j.take(at("1.1.1.1:1"), &pa[0], now), Arrived::Held);
        assert_eq!(j.take(at("2.2.2.2:2"), &pb[0], now), Arrived::Held);
        assert_eq!(j.take(at("2.2.2.2:2"), &pb[1], now), Arrived::Held);
        assert_eq!(j.take(at("1.1.1.1:1"), &pa[1], now), Arrived::Whole(a));
        assert_eq!(j.take(at("2.2.2.2:2"), &pb[2], now), Arrived::Whole(b));
    }

    #[test]
    fn a_lost_piece_is_given_up_on() {
        let pieces = split(3, &data(2000)).unwrap();
        let mut j = Joiner::default();
        let now = Instant::now();
        assert_eq!(j.take(at("1.1.1.1:1"), &pieces[0], now), Arrived::Held);
        let later = now + HOLD + Duration::from_millis(1);
        assert_eq!(j.take(at("1.1.1.1:1"), &pieces[1], later), Arrived::Held, "the first piece was dropped");
        assert_eq!(j.waiting.len(), 1);
    }

    #[test]
    fn the_games_own_packets_and_strangers_junk_are_not_pieces() {
        let mut j = Joiner::default();
        let now = Instant::now();
        assert_eq!(j.take(at("1.1.1.1:1"), &data(1751), now), Arrived::NotAPiece);
        assert_eq!(j.take(at("1.1.1.1:1"), &[], now), Arrived::NotAPiece);
        let mut bad = split(1, &data(2000)).unwrap().remove(0);
        bad.pop();
        assert_eq!(j.take(at("1.1.1.1:1"), &bad, now), Arrived::NotAPiece, "a piece's length is exact");
        let mut bad = split(1, &data(2000)).unwrap().remove(0);
        bad[7] = 9;
        assert_eq!(j.take(at("1.1.1.1:1"), &bad, now), Arrived::NotAPiece, "the count fits the length");
    }

    #[test]
    fn waiting_is_bounded() {
        let mut j = Joiner::default();
        let now = Instant::now();
        for n in 0..100u16 {
            let p = split(n, &data(2000)).unwrap();
            j.take(at("1.1.1.1:1"), &p[0], now);
        }
        assert_eq!(j.waiting.len(), MAX_WAITING);
    }
}
