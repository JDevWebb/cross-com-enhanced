//! Which country an IPv4 address was given to, by the regional internet registries' public
//! statistics: for choosing the relay node near a player (`relay::choice`).
//!
//! The table (`data/ipv4-countries.bin`) is built into the server from the NRO's combined
//! delegated statistics by `scripts/ipv4-countries.py`, which says how to make it again and
//! describes its format; its header names the statistics' date. Nothing is fetched as the server
//! runs. It's read the first time a relay node is chosen, and takes about 1 MB then.
//!
//! A country here is where a block of addresses was registered, which is where its holder is,
//! not always where its users are (a VPN's or a cloud's addresses, a carrier's spread over
//! borders). Good enough to pick a continent's relay; the operator's per-address homes
//! (`[[relay_nodes.homes]]`) correct the rest. IPv6 isn't in it: those players get the default.

use std::fmt;
use std::net::IpAddr;
use std::sync::OnceLock;

/// The table as built in.
const TABLE: &[u8] = include_bytes!("../data/ipv4-countries.bin");
const MAGIC: &str = "crosscom-ipv4-countries 1";

/// A country, by its ISO 3166 code (`KR`), as the registries name it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Country([u8; 2]);

impl Country {
    /// `code`, two letters in either case.
    #[must_use]
    pub fn parse(code: &str) -> Option<Country> {
        match code.trim().as_bytes() {
            &[a, b] if a.is_ascii_alphabetic() && b.is_ascii_alphabetic() => Some(Country([a.to_ascii_uppercase(), b.to_ascii_uppercase()])),
            _ => None,
        }
    }
}

impl fmt::Display for Country {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}{}", char::from(self.0[0]), char::from(self.0[1]))
    }
}

/// The registries, by the names the statistics give them.
pub const REGISTRIES: [&str; 5] = ["afrinic", "apnic", "arin", "lacnic", "ripencc"];

/// The countries of IPv4 addresses.
pub struct Table {
    /// Where each run starts, in blocks of 256 addresses, rising.
    starts: Vec<u32>,
    /// Each run's country: an index into `countries`, plus one; 0 is none.
    of: Vec<u8>,
    /// Each country, and the registry that gave it the most addresses (an index into
    /// [`REGISTRIES`]).
    countries: Vec<(Country, u8)>,
    /// Where the statistics came from, and their date.
    pub source: String,
}

impl Table {
    /// Reads a table in the format `scripts/ipv4-countries.py` writes.
    ///
    /// # Errors
    /// It isn't one.
    pub fn parse(bytes: &[u8]) -> Result<Table, String> {
        let end = bytes.windows(2).position(|w| w == b"\n\n").ok_or("no header")?;
        let header = std::str::from_utf8(&bytes[..end]).map_err(|_| "the header isn't text")?;
        let mut lines = header.lines();
        if lines.next() != Some(MAGIC) {
            return Err("not a table of IPv4 countries (or of another version)".into());
        }
        let source = lines.next().and_then(|l| l.strip_prefix("source: ")).ok_or("no source")?.to_owned();
        let list = lines.next().and_then(|l| l.strip_prefix("countries: ")).ok_or("no countries")?;
        let mut countries = Vec::new();
        for entry in list.split(' ') {
            let (code, registry) = entry.split_once(':').ok_or_else(|| format!("country {entry:?}"))?;
            let country = Country::parse(code).ok_or_else(|| format!("country {code:?}"))?;
            let registry = REGISTRIES.iter().position(|r| *r == registry).ok_or_else(|| format!("registry {registry:?}"))?;
            countries.push((country, u8::try_from(registry).unwrap_or(0)));
        }
        if countries.len() > 255 {
            return Err("too many countries".into());
        }
        let mut starts = Vec::new();
        let mut of = Vec::new();
        let mut body = &bytes[end + 2..];
        let mut at: u32 = 0;
        while !body.is_empty() {
            let mut delta: u32 = 0;
            let mut shift = 0;
            loop {
                let (&byte, rest) = body.split_first().ok_or("a run cut short")?;
                body = rest;
                if shift > 21 {
                    return Err("a run's start is too large".into());
                }
                delta |= u32::from(byte & 0x7f) << shift;
                shift += 7;
                if byte & 0x80 == 0 {
                    break;
                }
            }
            let (&country, rest) = body.split_first().ok_or("a run with no country")?;
            body = rest;
            if usize::from(country) > countries.len() {
                return Err(format!("a run of country {country}, past the list"));
            }
            at = at.checked_add(delta).filter(|&a| a < 1 << 24).ok_or("a run past the end of IPv4")?;
            if !starts.is_empty() && delta == 0 {
                return Err("two runs start at one address".into());
            }
            starts.push(at);
            of.push(country);
        }
        Ok(Table { starts, of, countries, source })
    }

    /// The country `ip` was given to, if it's an IPv4 address the table has one for.
    #[must_use]
    pub fn country(&self, ip: IpAddr) -> Option<Country> {
        let IpAddr::V4(v4) = ip.to_canonical() else { return None };
        let block = u32::from(v4) >> 8;
        let i = self.starts.partition_point(|&s| s <= block).checked_sub(1)?;
        let k = usize::from(self.of[i]).checked_sub(1)?;
        Some(self.countries[k].0)
    }

    /// The registry that gave `country` the most addresses (one of [`REGISTRIES`]).
    #[must_use]
    pub fn registry(&self, country: Country) -> Option<&'static str> {
        self.countries.iter().find(|(c, _)| *c == country).map(|(_, r)| REGISTRIES[usize::from(*r)])
    }

    /// Whether the table has addresses of `country`.
    #[must_use]
    pub fn knows(&self, country: Country) -> bool {
        self.countries.iter().any(|(c, _)| *c == country)
    }

    /// How many runs of addresses it has.
    #[cfg(test)]
    pub fn runs(&self) -> usize {
        self.starts.len()
    }
}

/// The table built into the server, read the first time it's asked for.
///
/// # Panics
/// The built-in table is broken (its tests catch that).
#[must_use]
pub fn table() -> &'static Table {
    static READ: OnceLock<Table> = OnceLock::new();
    READ.get_or_init(|| Table::parse(TABLE).expect("the built-in table of IPv4 countries"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    fn country(s: &str) -> Option<Country> {
        Country::parse(s)
    }

    /// A table of three countries: AU from 1.0.0.0, none from 1.0.1.0, KR from 1.0.4.0 to
    /// 1.0.255.255, none after.
    fn small() -> Table {
        let mut bytes = b"crosscom-ipv4-countries 1\nsource: test\ncountries: AU:apnic KR:apnic US:arin\n\n".to_vec();
        // 1.0.0.0 is block 65536 (0x10000): LEB128 0x80 0x80 0x04.
        bytes.extend([0x80, 0x80, 0x04, 1]);
        bytes.extend([1, 0]);
        bytes.extend([3, 2]);
        bytes.extend([0xfc, 0x01, 0]);
        Table::parse(&bytes).unwrap()
    }

    #[test]
    fn a_run_lasts_until_the_next_one() {
        let t = small();
        assert_eq!(t.runs(), 4);
        assert_eq!(t.country(ip("0.255.255.255")), None, "before the first run");
        assert_eq!(t.country(ip("1.0.0.0")), country("AU"), "its first address");
        assert_eq!(t.country(ip("1.0.0.255")), country("AU"), "its last");
        assert_eq!(t.country(ip("1.0.1.0")), None, "a gap");
        assert_eq!(t.country(ip("1.0.3.255")), None);
        assert_eq!(t.country(ip("1.0.4.0")), country("KR"));
        assert_eq!(t.country(ip("1.0.255.255")), country("KR"));
        assert_eq!(t.country(ip("1.1.0.0")), None, "past the last country");
        assert_eq!(t.country(ip("255.255.255.255")), None);
        assert_eq!(t.country(ip("::ffff:1.0.4.9")), country("KR"), "as a dual-stack socket names it");
        assert_eq!(t.country(ip("2001:db8::1")), None, "no IPv6");
        assert_eq!(t.registry(country("US").unwrap()), Some("arin"));
        assert!(t.knows(country("au").unwrap()));
        assert!(!t.knows(country("GB").unwrap()));
        assert_eq!(t.source, "test");
    }

    #[test]
    fn a_broken_table_is_refused() {
        let header = b"crosscom-ipv4-countries 1\nsource: test\ncountries: AU:apnic\n\n".to_vec();
        let with = |body: &[u8]| {
            let mut bytes = header.clone();
            bytes.extend(body);
            Table::parse(&bytes)
        };
        assert!(with(&[1, 1]).is_ok());
        assert!(with(&[1, 2]).is_err(), "a country past the list");
        assert!(with(&[1]).is_err(), "no country");
        assert!(with(&[0x81]).is_err(), "a start cut short");
        assert!(with(&[1, 1, 0, 1]).is_err(), "two runs at one start");
        assert!(with(&[0xff, 0xff, 0xff, 0x7f, 1]).is_err(), "past IPv4");
        assert!(Table::parse(b"crosscom-ipv4-countries 2\nsource: x\ncountries: AU:apnic\n\n").is_err(), "another version");
        assert!(
            Table::parse(b"crosscom-ipv4-countries 1\nsource: x\ncountries: AU:nobody\n\n").is_err(),
            "an unknown registry"
        );
        assert!(Table::parse(b"no header").is_err());
    }

    #[test]
    fn codes_are_two_letters_in_either_case() {
        assert_eq!(country("kr"), country("KR"));
        assert_eq!(country(" jp ").unwrap().to_string(), "JP");
        assert_eq!(country("KOR"), None);
        assert_eq!(country("K1"), None);
        assert_eq!(country(""), None);
    }

    /// The table built in: whole, in order, and right for blocks picked from the statistics it
    /// was made from (each the first of its country there).
    #[test]
    fn the_built_in_table_places_addresses_by_the_registries() {
        let t = table();
        assert!(t.runs() > 100_000, "{} runs", t.runs());
        assert!(t.starts.windows(2).all(|w| w[0] < w[1]), "rising");
        assert!(t.source.contains("nro-delegated-stats serial "), "{}", t.source);
        for (address, code) in [
            ("1.0.0.1", "AU"),
            ("1.0.1.9", "CN"),
            ("1.0.16.1", "JP"),
            ("1.11.200.1", "KR"),
            ("1.21.224.7", "SG"),
            ("1.178.0.1", "US"),
            ("2.28.100.1", "DE"),
            ("23.167.244.1", "BR"),
            ("45.4.0.1", "CL"),
            ("223.255.255.9", "AU"),
        ] {
            assert_eq!(t.country(ip(address)), country(code), "{address}");
        }
        // Space nobody was given: the IANA's own.
        for address in ["0.0.0.1", "10.1.2.3", "127.0.0.1", "224.0.0.1", "250.1.1.1"] {
            assert_eq!(t.country(ip(address)), None, "{address}");
        }
        for (code, registry) in [("KR", "apnic"), ("US", "arin"), ("BR", "lacnic"), ("DE", "ripencc"), ("ZA", "afrinic")] {
            assert_eq!(t.registry(country(code).unwrap()), Some(registry), "{code}");
        }
    }
}
