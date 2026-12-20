//! What `crosscom-coordinator status` shows the admin: the rollout, and each member with whether
//! it's up, what it is (and what it says it is, when that differs), its region, release, players
//! and relay ports in use, the relay link protocol it speaks, and for a relay node how the
//! matchmaking server last said it sees it.

use std::fmt::Write as _;

use serde_json::json;
use serde_json::Value;

use crate::rollout::Member;
use crate::rollout::Role;
use crate::rollout::Rollout;
use crate::rollout::FRESH;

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

/// The same status for programs: a stable JSON object with every counter, including zero
/// [`LinkSeen::flaps`](crate::rollout::LinkSeen), member freshness, per-server links and
/// updater failure state. Local admin output only; never served over HTTP.
#[must_use]
pub fn render_json(r: &Rollout, members: &[Member], releases: &[String], now: i64) -> String {
    let updater_failed = |m: &Member| {
        m.updater
            .as_ref()
            .is_some_and(|u| matches!(u.state.as_str(), "failed" | "rolled-back") && m.cleared != Some(u.at))
    };
    let servers: Vec<Value> = members
        .iter()
        .map(|m| {
            let link = m.link.map_or(Value::Null, |l| {
                json!({
                    "up": l.up,
                    "protocol": l.protocol,
                    "flaps": l.flaps,
                    "at": l.at,
                    "fresh": l.at != 0 && now - l.at <= FRESH,
                })
            });
            let updater = m.updater.as_ref().map_or(Value::Null, |u| {
                json!({
                    "state": u.state,
                    "version": u.version,
                    "at": u.at,
                    "cleared_at": m.cleared,
                    "failed": matches!(u.state.as_str(), "failed" | "rolled-back") && m.cleared != Some(u.at),
                })
            });
            json!({
                "id": m.id,
                "fresh": m.last_seen != 0 && m.fresh(now),
                "seen_seconds_ago": (m.last_seen != 0).then(|| (now - m.last_seen).max(0)),
                "last_seen": m.last_seen,
                "version": m.version,
                "auto_update": m.auto_update,
                "players": m.players,
                "relay_ports": m.relay_ports,
                "role": m.role.name(),
                "role_seen": m.role_seen.map(|r| r.name()),
                "region": m.region.as_deref(),
                "pinned_ip": m.pinned_ip.as_deref(),
                "ports": m.ports.as_deref(),
                "enabled": m.enabled,
                "protocol": m.protocol,
                "link": link,
                "link_flaps": m.link.map_or(0, |l| l.flaps),
                "updater": updater,
            })
        })
        .collect();
    let fresh = members.iter().filter(|m| m.last_seen != 0 && m.fresh(now)).count();
    let never_seen = members.iter().filter(|m| m.last_seen == 0).count();
    let stale = members.iter().filter(|m| m.last_seen != 0 && !m.fresh(now)).count();
    let link_flaps: u64 = members.iter().filter_map(|m| m.link.map(|l| l.flaps)).sum();
    let links_down = members.iter().filter(|m| m.link.is_some_and(|l| !l.up)).count();
    let updater_failures = members.iter().filter(|m| updater_failed(m)).count();
    let status = json!({
        "generated_at": now,
        "fresh_seconds": FRESH,
        "rollout": {
            "stage": r.stage.name(),
            "target": r.target.as_deref(),
            "previous": r.previous.as_deref(),
            "stage_since": r.stage_since,
            "paused": r.paused,
            "pinned": r.pinned,
            "rollback": r.rollback,
            "note": r.note,
        },
        "summary": {
            "servers": members.len(),
            "fresh": fresh,
            "stale": stale,
            "never_seen": never_seen,
            "link_flaps": link_flaps,
            "links_down": links_down,
            "updater_failures": updater_failures,
        },
        "servers": servers,
        "signed_releases": releases,
    });
    let mut out = serde_json::to_string_pretty(&status).unwrap_or_else(|_| "{}".to_owned());
    out.push('\n');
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

    #[test]
    fn json_has_rollout_members_freshness_link_flaps_and_updater_states() {
        let rollout = Rollout {
            target: Some("0.2.3".into()),
            previous: Some("0.2.2".into()),
            stage: crate::rollout::Stage::Rolling,
            paused: true,
            ..Rollout::default()
        };
        let mm = Member {
            last_seen: 990,
            protocol: Some(1),
            link: Some(LinkSeen {
                up: true,
                protocol: Some(1),
                flaps: 0,
                at: 995,
            }),
            updater: Some(crate::rollout::Updater {
                state: "ok".into(),
                version: "0.2.3".into(),
                at: 900,
            }),
            ..member("eu1", Role::Mm)
        };
        let relay = Member {
            last_seen: 1000 - FRESH - 50,
            link: Some(LinkSeen {
                up: true,
                protocol: Some(1),
                flaps: 3,
                at: 950,
            }),
            updater: Some(crate::rollout::Updater {
                state: "failed".into(),
                version: "0.2.3".into(),
                at: 900,
            }),
            ..member("sg1", Role::Relay)
        };
        let value: serde_json::Value = serde_json::from_str(&render_json(&rollout, &[mm, relay.clone()], &["0.2.2".into(), "0.2.3".into()], 1000)).unwrap();
        assert_eq!(value["generated_at"], 1000);
        assert_eq!(value["fresh_seconds"], FRESH);
        assert_eq!(value["rollout"]["stage"], "rolling");
        assert_eq!(value["rollout"]["target"], "0.2.3");
        assert_eq!(value["rollout"]["previous"], "0.2.2");
        assert_eq!(value["rollout"]["paused"], true);
        assert_eq!(value["summary"]["servers"], 2);
        assert_eq!(value["summary"]["fresh"], 1);
        assert_eq!(value["summary"]["stale"], 1);
        assert_eq!(value["summary"]["link_flaps"], 3);
        assert_eq!(value["summary"]["updater_failures"], 1);
        assert_eq!(value["signed_releases"][1], "0.2.3");
        let eu1 = &value["servers"][0];
        assert_eq!(eu1["id"], "eu1");
        assert_eq!(eu1["fresh"], true);
        assert_eq!(eu1["seen_seconds_ago"], 10);
        assert_eq!(eu1["link"]["flaps"], 0);
        assert_eq!(eu1["link_flaps"], 0);
        assert_eq!(eu1["updater"]["state"], "ok");
        assert_eq!(eu1["updater"]["failed"], false);
        let sg1 = &value["servers"][1];
        assert_eq!(sg1["fresh"], false);
        assert_eq!(sg1["seen_seconds_ago"], 230);
        assert_eq!(sg1["link"]["flaps"], 3);
        assert_eq!(sg1["updater"]["failed"], true);
        assert!(sg1["updater"]["cleared_at"].is_null());
        // A failure an admin let past (cleared_at == at) is not counted; a never-seen member is
        // reported separately and has a null age.
        let relay = Member {
            cleared: Some(900),
            updater: Some(crate::rollout::Updater {
                state: "failed".into(),
                version: "0.2.3".into(),
                at: 900,
            }),
            ..relay
        };
        let unseen = Member {
            last_seen: 0,
            link: None,
            ..member("new", Role::Relay)
        };
        let value: serde_json::Value = serde_json::from_str(&render_json(&Rollout::default(), &[relay, unseen], &[], 1000)).unwrap();
        assert_eq!(value["summary"]["updater_failures"], 0);
        assert_eq!(value["summary"]["never_seen"], 1);
        assert!(value["servers"][0]["updater"]["failed"] == false);
        assert!(value["servers"][1]["seen_seconds_ago"].is_null());
        assert!(value["servers"][1]["link"].is_null());
        assert_eq!(value["servers"][1]["link_flaps"], 0);
    }
}
