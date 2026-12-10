//! The address list a game announces to the other when a match loads, and what the game that
//! receives it dials: the list is a message of URL texts, and for a player the pair reaches
//! through a relay it is rewritten to hold the relay's route, so the dial goes where the pair's
//! lobby link already runs.
//!
//! The message: a `u16` length, the message id (0x29), a count, then per URL a big-endian `u32`
//! length (counting the NUL), the text and the NUL; after the last URL one more byte. Only the
//! texts matter here, and the rewrite keeps the total size: the URLs become one URL that spans
//! all of them.

use std::net::SocketAddrV4;

/// The message id of a list of addresses.
const ID: u8 = 0x29;
/// The most URLs and the longest one the game sends.
const MOST: u8 = 8;
const LONGEST: usize = 0x100;

/// What to write, and about whom.
#[derive(Debug, PartialEq, Eq)]
pub struct Rewritten {
    /// The player's connection ID.
    pub rvcid: u32,
    /// Bytes to write over the message from offset 3 (the count) on.
    pub patch: Vec<u8>,
    /// The URL the game would have dialled, as text.
    pub was: String,
    /// The route the URL was set to.
    pub route: SocketAddrV4,
}

/// `url` with its `address=` and `port=` values set to `route`; none if it has neither.
fn with_route(url: &str, route: SocketAddrV4) -> Option<String> {
    let mut seen = (false, false);
    let parts: Vec<String> = url
        .split(';')
        .map(|part| {
            if let Some(at) = part.find("address=") {
                seen.0 = true;
                format!("{}address={}", &part[..at], route.ip())
            } else if part.starts_with("port=") {
                seen.1 = true;
                format!("port={}", route.port())
            } else {
                part.to_owned()
            }
        })
        .collect();
    (seen.0 && seen.1).then(|| parts.join(";"))
}

/// The connection ID in a URL (`RVCID=` and decimal digits).
fn rvcid_of(url: &str) -> Option<u32> {
    url.split(';').find_map(|part| part.strip_prefix("RVCID=")).and_then(|v| v.parse().ok())
}

/// The URLs of the message `msg` (bytes from its start) and the span they take (their lengths and
/// texts), when it is an address list that is whole and well formed.
fn parse(msg: &[u8]) -> Option<(Vec<&str>, usize)> {
    if msg.len() < 9 || msg[2] != ID || msg[3] == 0 || msg[3] > MOST {
        return None;
    }
    let mut at = 4;
    let mut urls = Vec::new();
    for _ in 0..msg[3] {
        let len = u32::from_be_bytes(msg.get(at..at + 4)?.try_into().ok()?) as usize;
        if len == 0 || len > LONGEST {
            return None;
        }
        let text = msg.get(at + 4..at + 4 + len)?;
        if *text.last()? != 0 || text[..len - 1].contains(&0) {
            return None;
        }
        urls.push(std::str::from_utf8(&text[..len - 1]).ok()?);
        at += 4 + len;
    }
    // The trailing byte has to be there too.
    (at < msg.len()).then_some((urls, at - 4))
}

/// The connection ID in the address list `msg` (the longest URL that has one), and how many URLs
/// it holds.
pub fn identify(msg: &[u8]) -> Option<(u32, u8)> {
    let (urls, _) = parse(msg)?;
    let id = urls.iter().filter_map(|u| rvcid_of(u).map(|id| (id, u.len()))).max_by_key(|(_, len)| *len)?.0;
    Some((id, msg[3]))
}

/// The rewrite of the message `msg` (bytes from its start), if the server names a route for the
/// player it is about and the new URL fits. `route_of` gives the route for a connection ID.
pub fn rewrite(msg: &[u8], route_of: impl Fn(u32) -> Option<SocketAddrV4>) -> Option<Rewritten> {
    let (urls, span) = parse(msg)?;
    // The longest URL with a connection ID (it keeps the most of what the game announced).
    let (rvcid, with_id) = urls.iter().filter_map(|u| Some((rvcid_of(u)?, *u))).max_by_key(|(_, u)| u.len())?;
    let route = route_of(rvcid)?;
    let new = with_route(with_id, route)?;
    if new == with_id && urls.len() == 1 {
        return None;
    }
    // One URL spanning all the old ones: its length, then the text, the NUL and zeros.
    if new.len() + 1 > span - 4 {
        return None;
    }
    let mut patch = Vec::with_capacity(span + 1);
    patch.push(1);
    patch.extend_from_slice(&u32::try_from(span - 4).ok()?.to_be_bytes());
    patch.extend_from_slice(new.as_bytes());
    patch.resize(1 + 4 + (span - 4), 0);
    Some(Rewritten {
        rvcid,
        patch,
        was: urls.join(" + "),
        route,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(urls: &[&str]) -> Vec<u8> {
        let mut m = vec![0, 0, ID, u8::try_from(urls.len()).unwrap()];
        for u in urls {
            m.extend_from_slice(&u32::try_from(u.len() + 1).unwrap().to_be_bytes());
            m.extend_from_slice(u.as_bytes());
            m.push(0);
        }
        m.push(0x7f); // the trailing byte
        let len = u16::try_from(m.len()).unwrap();
        m[..2].copy_from_slice(&len.to_le_bytes());
        m
    }

    fn route(id: u32) -> Option<SocketAddrV4> {
        (id == 984_263_343).then(|| "139.180.170.19:21033".parse().unwrap())
    }

    /// What the game reads of `msg` after `patch` is written at offset 3.
    fn applied(msg: &[u8], r: &Rewritten) -> Vec<u8> {
        let mut m = msg.to_vec();
        m[3..3 + r.patch.len()].copy_from_slice(&r.patch);
        m
    }

    #[test]
    fn two_announced_addresses_become_the_route() {
        let msg = message(&[
            "udp:/address=10.99.0.2;port=2346;RVCID=984263343",
            "udp:/address=141.164.50.35;port=21032;PID=1048577;RVCID=984263343",
        ]);
        let r = rewrite(&msg, route).unwrap();
        assert_eq!(r.rvcid, 984_263_343);
        let out = applied(&msg, &r);
        assert_eq!(out.len(), msg.len(), "the size stays");
        assert_eq!(out[3], 1, "one URL");
        let len = u32::from_be_bytes(out[4..8].try_into().unwrap()) as usize;
        let text = &out[8..8 + len];
        let end = text.iter().position(|&b| b == 0).unwrap();
        assert_eq!(
            std::str::from_utf8(&text[..end]).unwrap(),
            "udp:/address=139.180.170.19;port=21033;PID=1048577;RVCID=984263343"
        );
        assert!(text[end..].iter().all(|&b| b == 0));
        assert_eq!(*out.last().unwrap(), 0x7f, "the trailing byte is where it was");
        assert_eq!(out[8 + len], 0x7f);
    }

    #[test]
    fn nothing_is_changed_without_a_route_or_a_good_message() {
        let msg = message(&["udp:/address=10.99.0.2;port=2346;RVCID=5"]);
        assert_eq!(rewrite(&msg, route), None, "no route for that player");
        let mut other = message(&["udp:/address=1.2.3.4;port=1;RVCID=984263343"]);
        other[2] = 0x2a;
        assert_eq!(rewrite(&other, route), None, "not an address list");
        let mut cut = message(&["udp:/address=1.2.3.4;port=1;RVCID=984263343"]);
        cut.truncate(12);
        assert_eq!(rewrite(&cut, route), None, "cut short");
        let mut nonul = message(&["udp:/address=1.2.3.4;port=1;RVCID=984263343"]);
        let at = nonul.len() - 2;
        nonul[at] = b'x';
        assert_eq!(rewrite(&nonul, route), None, "no NUL");
        let without = message(&["udp:/address=1.2.3.4;port=1"]);
        assert_eq!(rewrite(&without, route), None, "no connection ID");
    }

    #[test]
    fn a_route_that_does_not_fit_is_not_written() {
        let msg = message(&["udp:/address=1.2.3.4;port=1;RVCID=984263343"]);
        // The route text is longer than the one URL: left alone.
        assert_eq!(rewrite(&msg, route), None);
    }

    #[test]
    fn a_url_already_at_the_route_is_left() {
        let msg = message(&["udp:/address=139.180.170.19;port=21033;PID=1048577;RVCID=984263343"]);
        assert_eq!(rewrite(&msg, route), None);
    }

    #[test]
    fn a_single_url_that_fits_is_set_to_the_route() {
        let msg = message(&["udp:/address=141.164.150.135;port=21032;PID=1048577;RVCID=984263343"]);
        let r = rewrite(&msg, route).unwrap();
        let out = applied(&msg, &r);
        let len = u32::from_be_bytes(out[4..8].try_into().unwrap()) as usize;
        let end = out[8..8 + len].iter().position(|&b| b == 0).unwrap();
        assert_eq!(
            std::str::from_utf8(&out[8..8 + end]).unwrap(),
            "udp:/address=139.180.170.19;port=21033;PID=1048577;RVCID=984263343"
        );
    }
}
