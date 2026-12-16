//! What `crosscom-coordinator status` shows the admin: the rollout, and each member with whether
//! it's up, what it is (and what it says it is, when that differs), its region, release, players
//! and relay ports in use, the relay link protocol it speaks, and for a relay node how the
//! matchmaking server last said it sees it.

use std::fmt::Write as _;

use crate::rollout::Member;
use crate::rollout::Role;
use crate::rollout::Rollout;

/// The status, for the admin.
#[must_use]
pub fn render(r: &Rollout, members: &[Member], releases: &[String], now: i64) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "Rollout: {} to {} (before: {}){}{}{}",
        r.stage.name(),
        r.target.as_deref().unwrap_or("nothing"),
        r.previous.as_deref().unwrap_or("none"),
        if r.paused { ", PAUSED" } else { "" },
        if r.pinned { ", pinned" } else { "" },
        if r.rollback { ", rolling back" } else { "" }
    );
    if !r.note.is_empty() {
        let _ = writeln!(out, "Note: {}", r.note);
    }
    let _ = writeln!(out, "Servers: {}", members.len());
    for m in members {
        member(&mut out, m, now);
    }
    let _ = writeln!(
        out,
        "Note: enabled, region and ports above are inventory the coordinator keeps: changing them does not rewrite a matchmaking server's [relay_nodes] configuration."
    );
    let _ = writeln!(out, "Signed releases seen: {}", releases.join(", "));
    out
}

fn ago(now: i64, at: i64) -> String {
    format!("{}s ago", (now - at).max(0))
}

fn member(out: &mut String, m: &Member, now: i64) {
    let (up, seen) = if m.last_seen == 0 {
        ("never seen", "never".to_owned())
    } else if m.fresh(now) {
        ("up", ago(now, m.last_seen))
    } else {
        ("DOWN", ago(now, m.last_seen))
    };
    let role = match m.role_seen {
        Some(said) if said != m.role => format!("{} (it says {})", m.role.name(), said.name()),
        _ => m.role.name().to_owned(),
    };
    let _ = writeln!(
        out,
        "  {:<20} {:<10} {:<5} region {:<8} {:<12} players {:<3} relay ports in use {:<3} updates {:<3} seen {}{}",
        m.id,
        up,
        role,
        m.region.as_deref().unwrap_or("-"),
        if m.version.is_empty() { "-" } else { &m.version },
        m.players,
        m.relay_ports,
        if m.auto_update { "on" } else { "off" },
        seen,
        m.updater.as_ref().map(|u| format!("  updater: {} {}", u.state, u.version)).unwrap_or_default()
    );
    let mut more = format!(
        "  {:<20} pinned to {:<16} ports {:<12} {}",
        "",
        m.pinned_ip.as_deref().unwrap_or("-"),
        m.ports.as_deref().unwrap_or("-"),
        if m.enabled { "enabled" } else { "disabled" }
    );
    if let Some(p) = m.protocol {
        let _ = write!(more, "  link protocol {p}");
    }
    if m.role == Role::Relay {
        match m.link {
            Some(l) => {
                let _ = write!(
                    more,
                    "  matchmaking sees it {}{}{} ({})",
                    if l.up { "up" } else { "DOWN" },
                    l.protocol.map(|p| format!(", protocol {p}")).unwrap_or_default(),
                    if l.flaps > 0 { format!(", flaps {}", l.flaps) } else { String::new() },
                    ago(now, l.at)
                );
            }
            None => more.push_str("  matchmaking hasn't said how it sees it"),
        }
    }
    let _ = writeln!(out, "{}", more.trim_end());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rollout::LinkSeen;
    use crate::rollout::FRESH;

    fn member(id: &str, role: Role) -> Member {
        Member {
            id: id.into(),
            version: "0.2.0".into(),
            auto_update: true,
            players: 0,
            relay_ports: 0,
            last_seen: 1000,
            updater: None,
            cleared: None,
            role,
            region: None,
            pinned_ip: None,
            ports: None,
            enabled: true,
            role_seen: Some(role),
            protocol: None,
            link: None,
        }
    }

    #[test]
    fn each_member_shows_up_or_down_role_region_release_ports_and_the_link() {
        let mm = Member {
            players: 12,
            region: Some("eu".into()),
            protocol: Some(1),
            ..member("eu1", Role::Mm)
        };
        let relay = Member {
            relay_ports: 3,
            players: 4,
            region: Some("asia-ne".into()),
            protocol: Some(1),
            role_seen: Some(Role::None),
            link: Some(LinkSeen {
                up: true,
                protocol: Some(1),
                flaps: 38,
                at: 990,
            }),
            ..member("seoul", Role::Relay)
        };
        let gone = Member {
            last_seen: 1000 - FRESH - 1,
            ..member("sg1", Role::Relay)
        };
        let text = render(&Rollout::default(), &[mm, relay, gone], &[], 1000);
        let line = |id: &str| -> Vec<&str> {
            let mut lines = text.lines().skip_while(|l| !l.contains(id));
            vec![lines.next().unwrap(), lines.next().unwrap()]
        };
        let eu1 = line("eu1");
        assert!(
            eu1[0].contains(" up ") && eu1[0].contains("mm ") && eu1[0].contains("region eu ") && eu1[0].contains("players 12"),
            "{eu1:?}"
        );
        assert!(eu1[1].contains("link protocol 1") && !eu1[1].contains("matchmaking"), "{eu1:?}");
        let seoul = line("seoul");
        assert!(
            seoul[0].contains("relay (it says none)") && seoul[0].contains("asia-ne") && seoul[0].contains("relay ports in use 3"),
            "{seoul:?}"
        );
        assert!(seoul[1].contains("matchmaking sees it up, protocol 1, flaps 38 (10s ago)"), "{seoul:?}");
        assert!(text.contains("inventory the coordinator keeps") && text.contains("does not rewrite"), "{text}");
        let sg1 = line("sg1");
        assert!(sg1[0].contains("DOWN") && sg1[1].contains("matchmaking hasn't said"), "{sg1:?}");
        let steady = Member {
            link: Some(LinkSeen {
                up: true,
                protocol: Some(1),
                flaps: 0,
                at: 1000,
            }),
            ..member("kr1", Role::Relay)
        };
        let text = render(&Rollout::default(), &[steady], &[], 1000);
        assert!(!text.contains("flaps"), "none to show: {text}");
    }
}
