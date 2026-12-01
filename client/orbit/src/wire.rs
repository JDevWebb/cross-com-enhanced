//! What a packet between two players' games is, as far as its first bytes say. Two kinds go
//! between them: short probes while the games find each other (14 bytes, starting `a5`, then 0
//! for a probe sent and 1 for its answer), and messages (starting `d5 03`, with the length of
//! what follows the 9-byte head at bytes 4 to 7, little-endian) whose content is encrypted. What
//! a message says can't be read here, so a connection's end is told by which game stops
//! sending first (see `peers.rs`).

/// A packet's kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    /// A probe (`answer`: the reply to one).
    Probe { answer: bool },
    /// A message, of `size` bytes in all.
    Message { size: usize },
    /// Something else (the relay's hello, a piece of a large packet, another kind).
    Other,
}

const PROBE_SIZE: usize = 14;
const MESSAGE_HEAD: usize = 9;

/// What `packet` (its first bytes; `size` in all) is.
pub(crate) fn kind(packet: &[u8], size: usize) -> Kind {
    match packet {
        [0xa5, b @ (0 | 1), ..] if size == PROBE_SIZE => Kind::Probe { answer: *b == 1 },
        [0xd5, 0x03, _, _, a, b, c, d, ..] if u32::from_le_bytes([*a, *b, *c, *d]) as usize + MESSAGE_HEAD == size => Kind::Message { size },
        _ => Kind::Other,
    }
}

/// How many of each kind went one way, and the messages' bytes.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Counts {
    pub(crate) probes: u32,
    pub(crate) messages: u32,
    pub(crate) bytes: u64,
    pub(crate) other: u32,
}

impl Counts {
    pub(crate) fn add(&mut self, kind: Kind) {
        match kind {
            Kind::Probe { .. } => self.probes += 1,
            Kind::Message { size } => {
                self.messages += 1;
                self.bytes += size as u64;
            }
            Kind::Other => self.other += 1,
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// `23 messages (4120 bytes), 2 probes`: the kinds there were.
    pub(crate) fn describe(&self) -> String {
        let mut parts = Vec::new();
        if self.messages > 0 {
            parts.push(format!("{} messages ({} bytes)", self.messages, self.bytes));
        }
        for (n, what) in [(self.probes, "probes"), (self.other, "other")] {
            if n > 0 {
                parts.push(format!("{n} {what}"));
            }
        }
        if parts.is_empty() {
            "nothing".into()
        } else {
            parts.join(", ")
        }
    }

    /// `5m 830b`: short, for a second of a timeline.
    pub(crate) fn short(&self) -> String {
        let mut s = Vec::new();
        if self.messages > 0 {
            s.push(format!("{}m {}b", self.messages, self.bytes));
        }
        if self.probes > 0 {
            s.push(format!("{}p", self.probes));
        }
        if self.other > 0 {
            s.push(format!("{}o", self.other));
        }
        if s.is_empty() {
            "-".into()
        } else {
            s.join(" ")
        }
    }
}

/// The first bytes of a packet, in hex, for the log.
pub(crate) fn hex(packet: &[u8], n: usize) -> String {
    packet.iter().take(n).map(|b| format!("{b:02x}")).collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A message of `body` bytes after its head.
    fn message(body: u32) -> Vec<u8> {
        let mut p = vec![0xd5, 0x03, 0x54, 0x01];
        p.extend_from_slice(&body.to_le_bytes());
        p.resize(MESSAGE_HEAD + body as usize, 0x5a);
        p
    }

    #[test]
    fn tells_the_kinds_apart() {
        let probe = [0xa5, 0x00, 0xe8, 0xaa, 0xaa, 0x3a, 0xa2, 0x75, 0x02, 0, 0, 0, 0, 0];
        assert_eq!(kind(&probe, 14), Kind::Probe { answer: false });
        let mut answer = probe;
        answer[1] = 1;
        assert_eq!(kind(&answer, 14), Kind::Probe { answer: true });
        assert_eq!(kind(&probe, 20), Kind::Other, "a probe is 14 bytes");
        let m = message(11);
        assert_eq!(kind(&m[..12], 20), Kind::Message { size: 20 }, "from its first bytes");
        assert_eq!(kind(&m[..12], 21), Kind::Other, "its length doesn't fit");
        assert_eq!(kind(&crosscom_client_net::keep::hello(), 12), Kind::Other, "the relay's hello");
        assert_eq!(kind(&[], 0), Kind::Other);
    }

    #[test]
    fn counts_say_what_there_was() {
        let mut c = Counts::default();
        assert_eq!(c.describe(), "nothing");
        assert_eq!(c.short(), "-");
        c.add(Kind::Probe { answer: false });
        c.add(Kind::Message { size: 20 });
        c.add(Kind::Message { size: 16 });
        assert_eq!(c.describe(), "2 messages (36 bytes), 1 probes");
        assert_eq!(c.short(), "2m 36b 1p");
    }
}
