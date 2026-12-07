//! Which relay node a player's home is, by where it is: the matchmaking server's choice, from
//! `[relay_nodes]` (see `relay_link::settings`), before the plan's safety valve and health
//! checks (`plan`).
//!
//! In order:
//! 1. forced (testing aid, `[[relay_nodes.force]]`): by account name or address, whatever else
//!    holds, except that a player who can't use a remote node at all stays on `local` (`plan`);
//! 2. a home by address (`[[relay_nodes.homes]]`);
//! 3. the node naming the player's country (`countries`), by the registries' table (`geo`);
//! 4. the node naming the registry of the player's country (`registries`), unless it excepts the
//!    country (`except_countries`);
//! 5. the default (`default`, else `local`).

use std::collections::HashMap;
use std::fmt;
use std::net::IpAddr;

use super::plan::NodeId;
use crate::geo::Country;
use crate::proxy::Network;

/// Why a player's home is the node it is, for the log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Why {
    Forced,
    Home,
    Country(Country),
    Registry(Country, &'static str),
    Default(Option<Country>),
}

impl fmt::Display for Why {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Why::Forced => f.write_str("forced"),
            Why::Home => f.write_str("its address's home"),
            Why::Country(c) => write!(f, "country {c}"),
            Why::Registry(c, r) => write!(f, "country {c}, of {r}"),
            Why::Default(Some(c)) => write!(f, "country {c}: the default"),
            Why::Default(None) => f.write_str("no country: the default"),
        }
    }
}

/// A node's registries, and the countries of them it isn't the home of.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ByRegistry {
    registry: &'static str,
    node: NodeId,
    except: Vec<Country>,
}

/// The choice of a player's home node, as configured.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Choice {
    by_country: HashMap<Country, NodeId>,
    by_registry: Vec<ByRegistry>,
    default: NodeId,
    homes: Vec<(Network, NodeId)>,
    forced_addresses: Vec<(Network, NodeId)>,
    /// By account name, in lower case.
    forced_accounts: Vec<(String, NodeId)>,
}

impl Default for Choice {
    /// Everyone on `local`.
    fn default() -> Self {
        Choice {
            by_country: HashMap::new(),
            by_registry: Vec::new(),
            default: NodeId::Local,
            homes: Vec::new(),
            forced_addresses: Vec::new(),
            forced_accounts: Vec::new(),
        }
    }
}

/// A node named in the settings: `local`, or one of `ids`.
fn node(name: &str, ids: &[&str], what: &str) -> Result<NodeId, String> {
    let name = name.trim();
    if name.eq_ignore_ascii_case("local") {
        return Ok(NodeId::Local);
    }
    ids.iter()
        .find(|id| **id == name)
        .map(|id| NodeId::Remote((*id).to_owned()))
        .ok_or_else(|| format!("{what} names relay node {name:?}, which isn't listed (or \"local\")"))
}

/// A country code the table has addresses of.
fn country(code: &str, what: &str, known: &impl Fn(Country) -> bool) -> Result<Country, String> {
    let country = Country::parse(code).ok_or_else(|| format!("{what}: {code:?} isn't a two-letter country code"))?;
    if !known(country) {
        return Err(format!("{what}: the registries have no addresses for country {country} (the United Kingdom's is GB)"));
    }
    Ok(country)
}

/// One node's part of the choice, as configured.
pub struct NodeRules<'a> {
    pub id: &'a str,
    pub countries: &'a [String],
    pub registries: &'a [String],
    pub except_countries: &'a [String],
}

impl Choice {
    /// The choice from the settings, for the nodes `nodes` (`known` says which countries the
    /// table has).
    ///
    /// # Errors
    /// What's wrong, for the operator: an unknown node, country or registry; a country or
    /// registry two nodes claim; an address that isn't one.
    pub fn from_settings(
        nodes: &[NodeRules<'_>],
        default: Option<&str>,
        homes: &[crate::config::RelayHome],
        force: &[crate::config::RelayForce],
        known: impl Fn(Country) -> bool,
    ) -> Result<Choice, String> {
        let ids: Vec<&str> = nodes.iter().map(|n| n.id).collect();
        let mut choice = Choice {
            default: match default.map(str::trim).filter(|d| !d.is_empty()) {
                Some(d) => node(d, &ids, "relay_nodes.default")?,
                None => NodeId::Local,
            },
            ..Choice::default()
        };
        for rules in nodes {
            let here = NodeId::Remote(rules.id.to_owned());
            let what = format!("relay node {}", rules.id);
            for code in rules.countries {
                let c = country(code, &format!("{what}'s countries"), &known)?;
                if let Some(other) = choice.by_country.insert(c, here.clone()) {
                    return Err(format!("country {c} is in the countries of relay nodes {other} and {}", rules.id));
                }
            }
            let except = rules
                .except_countries
                .iter()
                .map(|code| country(code, &format!("{what}'s except_countries"), &known))
                .collect::<Result<Vec<_>, _>>()?;
            if !except.is_empty() && rules.registries.is_empty() {
                return Err(format!("{what} has except_countries but no registries to except them from"));
            }
            for name in rules.registries {
                let name = name.trim().to_ascii_lowercase();
                let registry = crate::geo::REGISTRIES
                    .iter()
                    .find(|r| **r == name)
                    .ok_or_else(|| format!("{what}'s registries: {name:?} isn't one of {}", crate::geo::REGISTRIES.join(", ")))?;
                if let Some(other) = choice.by_registry.iter().find(|b| b.registry == *registry) {
                    return Err(format!("registry {registry} is in the registries of relay nodes {} and {}", other.node, rules.id));
                }
                choice.by_registry.push(ByRegistry {
                    registry,
                    node: here.clone(),
                    except: except.clone(),
                });
            }
        }
        for home in homes {
            let network: Network = home.address.parse().map_err(|e| format!("relay_nodes.homes: {e}"))?;
            choice.homes.push((network, node(&home.node, &ids, "relay_nodes.homes")?));
        }
        for entry in force {
            let to = node(&entry.node, &ids, "relay_nodes.force")?;
            match (entry.account.as_deref().map(str::trim), entry.address.as_deref()) {
                (Some(account), None) if !account.is_empty() => choice.forced_accounts.push((account.to_lowercase(), to)),
                (None, Some(address)) => {
                    let network: Network = address.parse().map_err(|e| format!("relay_nodes.force: {e}"))?;
                    choice.forced_addresses.push((network, to));
                }
                _ => return Err("each of relay_nodes.force has one of account and address".into()),
            }
        }
        Ok(choice)
    }

    /// Whether a country's table is needed: some node takes countries or registries.
    #[must_use]
    pub fn by_place(&self) -> bool {
        !self.by_country.is_empty() || !self.by_registry.is_empty()
    }

    /// The node a player seen at `seen` is forced onto, if it is (its account's name, from
    /// `name`, asked only when an account is forced).
    pub fn forced(&self, seen: Option<IpAddr>, name: impl FnOnce() -> Option<String>) -> Option<NodeId> {
        if let Some(seen) = seen {
            if let Some((_, node)) = self.forced_addresses.iter().find(|(n, _)| n.contains(seen)) {
                return Some(node.clone());
            }
        }
        if self.forced_accounts.is_empty() {
            return None;
        }
        let name = name()?.to_lowercase();
        self.forced_accounts.iter().find(|(a, _)| *a == name).map(|(_, node)| node.clone())
    }

    /// The home a player seen at `seen` would have, by its address (2-5 of the module's notes),
    /// with `country` placing it.
    pub fn wanted_with(&self, seen: IpAddr, country: impl FnOnce(IpAddr) -> Option<Country>) -> (NodeId, Why) {
        if let Some((_, node)) = self.homes.iter().find(|(n, _)| n.contains(seen)) {
            return (node.clone(), Why::Home);
        }
        let place = if self.by_place() { country(seen) } else { None };
        let Some(c) = place else {
            return (self.default.clone(), Why::Default(None));
        };
        if let Some(node) = self.by_country.get(&c) {
            return (node.clone(), Why::Country(c));
        }
        if let Some(registry) = crate::geo::table().registry(c) {
            if let Some(b) = self.by_registry.iter().find(|b| b.registry == registry && !b.except.contains(&c)) {
                return (b.node.clone(), Why::Registry(c, registry));
            }
        }
        (self.default.clone(), Why::Default(Some(c)))
    }

    /// The home a player seen at `seen` would have, by the built-in table.
    pub fn wanted(&self, seen: IpAddr) -> (NodeId, Why) {
        self.wanted_with(seen, |ip| crate::geo::table().country(ip))
    }

    /// What's configured, a line each, for the log as the server starts.
    #[must_use]
    pub fn describe(&self) -> Vec<String> {
        let mut lines = Vec::new();
        let mut by_node: Vec<(String, Vec<String>)> = Vec::new();
        let mut add = |node: &NodeId, what: String| {
            let node = node.to_string();
            match by_node.iter_mut().find(|(n, _)| *n == node) {
                Some((_, list)) => list.push(what),
                None => by_node.push((node, vec![what])),
            }
        };
        let mut countries: Vec<(&Country, &NodeId)> = self.by_country.iter().collect();
        countries.sort_by_key(|(c, _)| **c);
        for (c, node) in countries {
            add(node, c.to_string());
        }
        for b in &self.by_registry {
            let except: Vec<String> = b.except.iter().map(ToString::to_string).collect();
            if except.is_empty() {
                add(&b.node, b.registry.to_owned());
            } else {
                add(&b.node, format!("{} but {}", b.registry, except.join(" ")));
            }
        }
        for (node, list) in by_node {
            lines.push(format!("Relay node {node} is the home of players in {}", list.join(", ")));
        }
        lines.push(format!("Relay node {} is the home of everyone else", self.default));
        for (network, node) in &self.homes {
            lines.push(format!("Relay node {node} is the home of players at {network}"));
        }
        for (network, node) in &self.forced_addresses {
            lines.push(format!("Testing: players at {network} are forced onto relay node {node}"));
        }
        for (account, node) in &self.forced_accounts {
            lines.push(format!("Testing: account {account} is forced onto relay node {node}"));
        }
        lines
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::RelayForce;
    use crate::config::RelayHome;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    fn c(code: &str) -> Country {
        Country::parse(code).unwrap()
    }

    fn remote(id: &str) -> NodeId {
        NodeId::Remote(id.to_owned())
    }

    fn strings(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    fn known(country: Country) -> bool {
        crate::geo::table().knows(country)
    }

    /// Seoul for KR, JP and APNIC but Australia and New Zealand; oceania for AU and NZ; na for
    /// ARIN and LACNIC; the rest (RIPE, AFRINIC) on the default.
    fn choice(default: Option<&str>, homes: &[RelayHome], force: &[RelayForce]) -> Result<Choice, String> {
        let (seoul_c, seoul_r, seoul_x) = (strings(&["KR", "jp"]), strings(&["APNIC"]), strings(&["AU", "NZ"]));
        let oceania_c = strings(&["AU", "NZ"]);
        let na_r = strings(&["arin", "lacnic"]);
        let none: Vec<String> = Vec::new();
        let nodes = [
            NodeRules {
                id: "seoul",
                countries: &seoul_c,
                registries: &seoul_r,
                except_countries: &seoul_x,
            },
            NodeRules {
                id: "oceania",
                countries: &oceania_c,
                registries: &none,
                except_countries: &none,
            },
            NodeRules {
                id: "na",
                countries: &none,
                registries: &na_r,
                except_countries: &none,
            },
        ];
        Choice::from_settings(&nodes, default, homes, force, known)
    }

    /// A table that places by a map of its own.
    fn placed<'a>(map: &'a [(&'a str, &'a str)]) -> impl Fn(IpAddr) -> Option<Country> + 'a {
        move |seen| map.iter().find(|(a, _)| ip(a) == seen).map(|(_, code)| c(code))
    }

    #[test]
    fn a_player_is_homed_by_its_country_then_its_registry_then_the_default() {
        let ch = choice(None, &[], &[]).unwrap();
        let map = [
            ("198.51.100.1", "KR"),
            ("198.51.100.2", "CN"),
            ("198.51.100.3", "AU"),
            ("198.51.100.4", "NZ"),
            ("198.51.100.5", "BR"),
            ("198.51.100.6", "DE"),
            ("198.51.100.7", "FJ"),
        ];
        let at = |a: &str| ch.wanted_with(ip(a), placed(&map));
        assert_eq!(at("198.51.100.1"), (remote("seoul"), Why::Country(c("KR"))));
        assert_eq!(at("198.51.100.2"), (remote("seoul"), Why::Registry(c("CN"), "apnic")), "APNIC's");
        assert_eq!(at("198.51.100.3"), (remote("oceania"), Why::Country(c("AU"))), "named by another node");
        assert_eq!(at("198.51.100.5"), (remote("na"), Why::Registry(c("BR"), "lacnic")));
        assert_eq!(at("198.51.100.6"), (NodeId::Local, Why::Default(Some(c("DE")))));
        assert_eq!(at("198.51.100.9"), (NodeId::Local, Why::Default(None)), "not in the table");
        // Fiji is APNIC's and not excepted: Seoul.
        assert_eq!(at("198.51.100.7").0, remote("seoul"));
        // An exception names no other node: the default.
        let ch = choice(Some("na"), &[], &[]).unwrap();
        let only_seoul = Choice {
            by_country: HashMap::new(),
            ..ch.clone()
        };
        assert_eq!(only_seoul.wanted_with(ip("198.51.100.4"), placed(&map)), (remote("na"), Why::Default(Some(c("NZ")))));
        assert_eq!(ch.wanted_with(ip("198.51.100.9"), placed(&map)).0, remote("na"), "a default of its own");
    }

    #[test]
    fn by_the_built_in_table() {
        let ch = choice(None, &[], &[]).unwrap();
        assert_eq!(ch.wanted(ip("1.11.200.1")), (remote("seoul"), Why::Country(c("KR"))));
        assert_eq!(ch.wanted(ip("1.0.1.9")), (remote("seoul"), Why::Registry(c("CN"), "apnic")));
        assert_eq!(ch.wanted(ip("1.0.0.1")).0, remote("oceania"));
        assert_eq!(ch.wanted(ip("45.4.0.1")).0, remote("na"));
        assert_eq!(ch.wanted(ip("2.28.100.1")).0, NodeId::Local);
        assert_eq!(ch.wanted(ip("2001:db8::1")), (NodeId::Local, Why::Default(None)), "IPv6");
        // Nothing by place: the table isn't even asked.
        let none = Choice::default();
        assert!(!none.by_place());
        assert_eq!(none.wanted_with(ip("1.11.200.1"), |_| panic!("asked")), (NodeId::Local, Why::Default(None)));
    }

    #[test]
    fn homes_by_address_come_before_countries_and_forcing_before_everything() {
        let homes = [RelayHome {
            address: "1.11.0.0/16".into(),
            node: "local".into(),
        }];
        let force = [
            RelayForce {
                account: Some("Bot-A".into()),
                address: None,
                node: "na".into(),
            },
            RelayForce {
                account: None,
                address: Some("203.0.113.7".into()),
                node: "seoul".into(),
            },
        ];
        let ch = choice(None, &homes, &force).unwrap();
        assert_eq!(ch.wanted(ip("1.11.200.1")), (NodeId::Local, Why::Home));
        assert_eq!(ch.wanted(ip("1.21.224.7")).0, remote("seoul"), "outside the home's network");
        assert_eq!(ch.forced(Some(ip("203.0.113.7")), || None), Some(remote("seoul")));
        assert_eq!(ch.forced(Some(ip("::ffff:203.0.113.7")), || None), Some(remote("seoul")));
        assert_eq!(ch.forced(Some(ip("203.0.113.8")), || Some("bot-a".into())), Some(remote("na")), "any case");
        assert_eq!(ch.forced(None, || Some("BOT-A".into())), Some(remote("na")));
        assert_eq!(ch.forced(Some(ip("203.0.113.8")), || Some("bot-b".into())), None);
        // Nobody forced by name: names aren't looked up.
        let ch = choice(None, &[], &force[1..]).unwrap();
        assert_eq!(ch.forced(Some(ip("203.0.113.8")), || panic!("looked up")), None);
        let lines = choice(None, &homes, &force).unwrap().describe();
        assert!(lines.iter().any(|l| l == "Relay node seoul is the home of players in JP, KR, apnic but AU NZ"), "{lines:?}");
        assert!(lines.iter().any(|l| l.contains("account bot-a is forced onto relay node na")), "{lines:?}");
    }

    #[test]
    fn settings_that_cant_be_chosen_by_are_refused() {
        let one = |countries: &[&str], registries: &[&str], except: &[&str]| {
            let (countries, registries, except) = (strings(countries), strings(registries), strings(except));
            let nodes = [NodeRules {
                id: "seoul",
                countries: &countries,
                registries: &registries,
                except_countries: &except,
            }];
            Choice::from_settings(&nodes, None, &[], &[], known)
        };
        assert!(one(&["KR"], &["apnic"], &["AU"]).is_ok());
        assert!(one(&["UK"], &[], &[]).is_err(), "GB");
        assert!(one(&["KOR"], &[], &[]).is_err());
        assert!(one(&["KR", "kr"], &[], &[]).is_err(), "twice");
        assert!(one(&[], &["asia"], &[]).is_err(), "not a registry");
        assert!(one(&[], &["apnic", "APNIC"], &[]).is_err(), "twice");
        assert!(one(&[], &[], &["AU"]).is_err(), "an exception from nothing");
        assert!(one(&[], &["apnic"], &["XX"]).is_err());
        assert!(choice(Some("tokyo"), &[], &[]).is_err(), "an unknown default");
        assert_eq!(choice(Some("LOCAL"), &[], &[]).unwrap().default, NodeId::Local);
        let home = |address: &str, node: &str| {
            choice(
                None,
                &[RelayHome {
                    address: address.into(),
                    node: node.into(),
                }],
                &[],
            )
        };
        assert!(home("203.0.113.0/24", "na").is_ok());
        assert!(home("203.0.113.0/33", "na").is_err());
        assert!(home("somewhere", "na").is_err());
        assert!(home("203.0.113.0/24", "tokyo").is_err());
        let force = |account: Option<&str>, address: Option<&str>| {
            choice(
                None,
                &[],
                &[RelayForce {
                    account: account.map(Into::into),
                    address: address.map(Into::into),
                    node: "seoul".into(),
                }],
            )
        };
        assert!(force(Some("bot"), None).is_ok());
        assert!(force(None, Some("203.0.113.9")).is_ok());
        assert!(force(None, None).is_err());
        assert!(force(Some("bot"), Some("203.0.113.9")).is_err(), "one or the other");
        assert!(force(Some(" "), None).is_err());
        // Two nodes claiming one country or registry.
        let (kr, apnic, none) = (strings(&["KR"]), strings(&["apnic"]), Vec::new());
        let rules = |id| NodeRules {
            id,
            countries: &kr,
            registries: &none,
            except_countries: &none,
        };
        assert!(Choice::from_settings(&[rules("a"), rules("b")], None, &[], &[], known).is_err());
        let rules = |id| NodeRules {
            id,
            countries: &none,
            registries: &apnic,
            except_countries: &none,
        };
        assert!(Choice::from_settings(&[rules("a"), rules("b")], None, &[], &[], known).is_err());
    }
}
