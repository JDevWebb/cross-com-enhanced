//! Who sent a request, when the coordinator sits behind a reverse proxy (Caddy giving it HTTPS):
//! the connection's own address, or, from a proxy named with `--trusted-proxies`, the client's
//! address as that proxy gives it in `X-Forwarded-For`. The same rules as the game server's
//! `trusted_proxies`:
//!
//! - From any address not named, the header is the client's own word and is ignored, so nobody
//!   can claim another address to get around the join limit or a member's pinned address.
//! - The client is the header's rightmost entry, the one the proxy itself added (entries left of
//!   it came from the client and could say anything).
//! - A trusted proxy's request with no header is the proxy's own (a member on the same machine
//!   reaching the coordinator straight, as eu1's own server does over loopback). One whose last
//!   entry isn't an address is refused rather than taken as the proxy's.

use std::net::IpAddr;
use std::net::SocketAddr;
use std::str::FromStr;

use axum::http::HeaderMap;

/// An address, or a network of them (`172.31.80.0/24`, `fd00::/8`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Network {
    address: IpAddr,
    prefix: u8,
}

impl FromStr for Network {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        let s = s.trim();
        let bad = || format!("{s:?} isn't an IP address or network (such as 127.0.0.1 or 172.31.80.0/24)");
        let (address, prefix) = match s.split_once('/') {
            Some((a, p)) => (a.parse::<IpAddr>().map_err(|_| bad())?, Some(p.parse::<u8>().map_err(|_| bad())?)),
            None => (s.parse::<IpAddr>().map_err(|_| bad())?, None),
        };
        let address = address.to_canonical();
        let bits = if address.is_ipv4() { 32 } else { 128 };
        let prefix = prefix.unwrap_or(bits);
        if prefix > bits {
            return Err(bad());
        }
        Ok(Self { address, prefix })
    }
}

impl Network {
    #[must_use]
    pub fn contains(&self, address: IpAddr) -> bool {
        let bits = |a: IpAddr| match a {
            IpAddr::V4(v4) => (u128::from(u32::from(v4)), 32),
            IpAddr::V6(v6) => (u128::from(v6), 128),
        };
        let (mine, width) = bits(self.address);
        let (theirs, their_width) = bits(address.to_canonical());
        if width != their_width {
            return false;
        }
        let shift = width - u32::from(self.prefix);
        shift >= width || (mine >> shift) == (theirs >> shift)
    }
}

impl std::fmt::Display for Network {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let bits = if self.address.is_ipv4() { 32 } else { 128 };
        if self.prefix == bits {
            write!(f, "{}", self.address)
        } else {
            write!(f, "{}/{}", self.address, self.prefix)
        }
    }
}

/// The proxies whose `X-Forwarded-For` is believed; none by default.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Trusted(Vec<Network>);

impl Trusted {
    /// Reads a list of addresses and networks, split by commas or spaces
    /// (`127.0.0.1,::1`).
    pub fn parse(list: &str) -> Result<Self, String> {
        list.split([',', ' '])
            .filter(|s| !s.is_empty())
            .map(|s| s.parse().map_err(|e| format!("--trusted-proxies: {e}")))
            .collect::<Result<_, _>>()
            .map(Self)
    }

    #[must_use]
    pub fn trusts(&self, address: IpAddr) -> bool {
        self.0.iter().any(|n| n.contains(address))
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl std::fmt::Display for Trusted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let all: Vec<String> = self.0.iter().map(ToString::to_string).collect();
        f.write_str(&all.join(", "))
    }
}

/// Who sent a request that came from `peer` with `headers`: `None` when a trusted proxy's
/// `X-Forwarded-For` ends in something that isn't an address.
#[must_use]
pub fn client(peer: IpAddr, headers: &HeaderMap, trusted: &Trusted) -> Option<IpAddr> {
    let peer = peer.to_canonical();
    if !trusted.trusts(peer) {
        return Some(peer);
    }
    let last = headers
        .get_all("x-forwarded-for")
        .iter()
        .flat_map(|v| v.to_str().unwrap_or("?").split(','))
        .map(str::trim)
        .next_back();
    match last {
        None => Some(peer),
        Some(entry) => parse_address(entry).map(|a| a.to_canonical()),
    }
}

/// An `X-Forwarded-For` entry: an address, perhaps with a port (`[2001:db8::1]:443`).
fn parse_address(entry: &str) -> Option<IpAddr> {
    entry
        .parse::<IpAddr>()
        .ok()
        .or_else(|| entry.parse::<SocketAddr>().ok().map(|a| a.ip()))
        .or_else(|| entry.strip_prefix('[')?.strip_suffix(']')?.parse().ok())
}

#[cfg(test)]
mod tests {
    use axum::http::HeaderValue;

    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    fn headers(values: &[&str]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for v in values {
            h.append("x-forwarded-for", HeaderValue::from_str(v).unwrap());
        }
        h
    }

    #[test]
    fn reads_addresses_and_networks() {
        let t = Trusted::parse("127.0.0.1, ::1,172.31.80.0/24").unwrap();
        assert!(t.trusts(ip("127.0.0.1")) && t.trusts(ip("::1")) && t.trusts(ip("172.31.80.9")));
        assert!(t.trusts(ip("::ffff:127.0.0.1")), "an IPv4 address seen on an IPv6 socket");
        assert!(!t.trusts(ip("127.0.0.2")) && !t.trusts(ip("172.31.81.9")));
        assert!(Trusted::parse("caddy").is_err());
        assert!(Trusted::parse("10.0.0.0/33").is_err());
        assert!(Trusted::parse("").unwrap().is_empty());
        assert_eq!(t.to_string(), "127.0.0.1, ::1, 172.31.80.0/24");
        assert!("0.0.0.0/0".parse::<Network>().unwrap().contains(ip("198.51.100.1")));
    }

    #[test]
    fn believes_only_a_trusted_proxy_and_takes_the_entry_it_added() {
        let t = Trusted::parse("127.0.0.1").unwrap();
        let from = |peer: &str, h: &[&str]| client(ip(peer), &headers(h), &t);
        assert_eq!(from("127.0.0.1", &["198.51.100.7"]), Some(ip("198.51.100.7")));
        assert_eq!(
            from("127.0.0.1", &["10.9.9.9, 198.51.100.7"]),
            Some(ip("198.51.100.7")),
            "the client's own entry is ignored"
        );
        assert_eq!(from("127.0.0.1", &["10.9.9.9", "198.51.100.7"]), Some(ip("198.51.100.7")));
        assert_eq!(from("127.0.0.1", &["[2001:db8::7]:5000"]), Some(ip("2001:db8::7")));
        assert_eq!(from("127.0.0.1", &["::ffff:198.51.100.7"]), Some(ip("198.51.100.7")));
        assert_eq!(from("127.0.0.1", &[]), Some(ip("127.0.0.1")), "straight from this machine");
        assert_eq!(from("127.0.0.1", &["198.51.100.7, unknown"]), None, "not taken as the proxy's own");
        // From anyone else, the header is ignored.
        assert_eq!(from("203.0.113.9", &["127.0.0.1"]), Some(ip("203.0.113.9")));
        assert_eq!(
            client(ip("127.0.0.1"), &headers(&["198.51.100.7"]), &Trusted::default()),
            Some(ip("127.0.0.1")),
            "none trusted unless named"
        );
    }
}
