//! The link server: its rules against a node made of `link::Link` by hand, with a clock moved by
//! hand; then on loopback with the real relay node (`relay_node.rs`) and two players' sockets.

use std::net::Ipv4Addr;

use quazal::rmc::types::StationURL;

use super::*;
use crate::link::Key;
use crate::link::PortActivity;
use crate::link::SnapOwner;
use crate::relay::plan::RECLAIM_AFTER;
use crate::sessions::Sessions;

const KEY: [u8; link::KEY_LEN] = [0x5a; link::KEY_LEN];
const NODE_IP: &str = "198.51.100.200";
const PORTS: (u16, u16) = (30000, 30003);

fn ip(s: &str) -> IpAddr {
    s.parse().unwrap()
}

fn logger() -> Logger {
    Logger::root(slog::Discard, slog::o!())
}

/// A plan of its own for each test (never the server's), with a relay of its own if `local`.
fn plan(local: bool) -> (&'static Plan, Arc<Sessions>) {
    let sessions = Arc::new(Sessions::default());
    let relay = local.then(|| crate::relay::loopback_for_tests(&sessions, 2));
    let plan: &'static Plan = Box::leak(Box::new(Plan::new(relay, Arc::clone(&sessions), false, logger())));
    (plan, sessions)
}

fn node_at() -> SocketAddr {
    SocketAddr::new(ip(NODE_IP), 40000)
}

fn conf(ports: Option<Vec<u16>>) -> NodeConf {
    NodeConf::new("sg1", ip(NODE_IP), ports, KEY, Some("Singapore".into()))
}

fn node_link(epoch: u64) -> Link {
    Link::new(Key::new(&KEY).unwrap(), "sg1", Side::Node, epoch)
}

fn hello() -> Op {
    Op::Hello {
        version: "test".into(),
        ports: vec![PORTS],
        public_ip: ip(NODE_IP),
    }
}

fn activity(ports: Vec<PortActivity>) -> Op {
    Op::Activity { ports, totals: None }
}

/// Feeds a node's datagrams to MM until neither has more to say: the ops the node got.
fn deliver(core: &Core, node: &mut Link, datagrams: Vec<Vec<u8>>, now: Instant) -> Vec<Op> {
    let mut got = Vec::new();
    let mut queue = datagrams;
    while !queue.is_empty() {
        let mut next = Vec::new();
        for datagram in queue {
            for (to, back) in core.receive(&datagram, node_at(), now) {
                assert_eq!(to, node_at(), "answered where it came from");
                let Ok(received) = node.receive(&back) else { continue };
                got.extend(received.ops);
                next.extend(received.reply);
            }
        }
        queue = next;
    }
    got
}

fn say(core: &Core, node: &mut Link, ops: Vec<Op>, now: Instant) -> Vec<Op> {
    let datagrams = node.send(ops, now).unwrap();
    deliver(core, node, datagrams, now)
}

/// What MM's datagrams in `out` carry, as the node takes them; its acks go back to MM.
fn take(core: &Core, node: &mut Link, out: Out, now: Instant) -> Vec<Op> {
    let mut got = Vec::new();
    for (_, datagram) in out {
        let Ok(received) = node.receive(&datagram) else { continue };
        got.extend(received.ops);
        if let Some(reply) = received.reply {
            got.extend(deliver(core, node, vec![reply], now));
        }
    }
    got
}

fn snapshot_of(ops: &[Op]) -> Option<Vec<SnapOwner>> {
    let mut parts = link::SnapshotParts::default();
    let mut table = None;
    for op in ops {
        if let Op::Snapshot { id, part, of, owners } = op.clone() {
            table = parts.add(id, part, of, owners).or(table);
        }
    }
    table
}

/// MM with node sg1 registered at `t0`.
fn linked(t0: Instant) -> (&'static Plan, Core, Link) {
    let (plan, _) = plan(false);
    let core = Core::new(plan, vec![conf(None)], 1_000, &logger());
    let mut node = node_link(2_000);
    let got = say(&core, &mut node, vec![hello()], t0);
    assert_eq!(got.len(), 1, "a snapshot, and no reset for a node that never heard MM: {got:?}");
    assert_eq!(snapshot_of(&got), Some(Vec::new()));
    assert_eq!(core.pending("sg1"), 0, "acked");
    (plan, core, node)
}

#[test]
fn a_node_is_registered_on_its_hello_and_sent_its_table() {
    let t0 = Instant::now();
    let (plan, core, _) = linked(t0);
    let nodes = plan.nodes();
    assert!(nodes.is_up("sg1", t0));
    assert_eq!(nodes.get("sg1").unwrap().ports(), &(PORTS.0..=PORTS.1).collect::<Vec<_>>()[..]);
    assert_eq!(core.node_epoch("sg1"), Some(2_000));
}

#[test]
fn a_node_that_isnt_what_it_is_configured_as_is_refused() {
    let t0 = Instant::now();
    let (plan, _) = plan(false);
    let core = Core::new(plan, vec![conf(Some(vec![30000, 30001]))], 1_000, &logger());
    // Other ports than configured.
    let mut node = node_link(2_000);
    say(&core, &mut node, vec![hello()], t0);
    assert!(plan.nodes().is_empty());
    // Another public address.
    let wrong = Op::Hello {
        version: "test".into(),
        ports: vec![(30000, 30001)],
        public_ip: ip("198.51.100.201"),
    };
    say(&core, &mut node, vec![wrong], t0);
    assert!(plan.nodes().is_empty());
    // Too many ports, or ports twice.
    for ports in [vec![(1, 300)], vec![(30000, 30001), (30001, 30001)]] {
        let odd = Op::Hello {
            version: "test".into(),
            ports,
            public_ip: ip(NODE_IP),
        };
        say(&core, &mut node, vec![odd], t0);
        assert!(plan.nodes().is_empty());
    }
    // From another address, or with another key: not even answered.
    let datagram = node_link(3_000).send(vec![hello()], t0).unwrap().remove(0);
    assert!(core.receive(&datagram, "198.51.100.9:40000".parse().unwrap(), t0).is_empty());
    let mut forger = Link::new(Key::new(&[1; 32]).unwrap(), "sg1", Side::Node, 3_000);
    let datagram = forger.send(vec![hello()], t0).unwrap().remove(0);
    assert!(core.receive(&datagram, node_at(), t0).is_empty());
    // As configured: in.
    let right = Op::Hello {
        version: "test".into(),
        ports: vec![(30000, 30001)],
        public_ip: ip(NODE_IP),
    };
    say(&core, &mut node, vec![right], t0);
    assert!(plan.nodes().is_up("sg1", t0));
}

#[test]
fn a_node_is_up_while_it_reports_and_down_after_its_silence() {
    let t0 = Instant::now();
    let (plan, core, mut node) = linked(t0);
    let s = |n: u64| t0 + Duration::from_secs(n);
    let flaps = || core.health(s(0)).into_iter().map(|h| h.flaps).collect::<Vec<_>>();
    assert!(plan.nodes().is_up("sg1", s(29)));
    assert!(!plan.nodes().is_up("sg1", s(30)));
    say(&core, &mut node, vec![activity(Vec::new())], s(10));
    assert!(plan.nodes().is_up("sg1", s(39)));
    // The reports due at 13, 16 and 19 s are lost; the node doesn't flap.
    assert!(core.tick(s(20)).is_empty());
    assert_eq!(flaps(), vec![0]);
    // Down: nothing is sent to it, not even its periodic snapshot.
    assert!(core.tick(s(100)).is_empty());
    assert!(!plan.nodes().is_up("sg1", s(100)));
    assert_eq!(flaps(), vec![1], "going down is counted once");
    assert!(core.tick(s(140)).is_empty());
    assert_eq!(flaps(), vec![1], "staying down isn't another flap");
    // Back: up again, and its next tick sends the snapshot that's due.
    say(&core, &mut node, vec![activity(Vec::new())], s(141));
    let got = take(&core, &mut node, core.tick(s(141)), s(141));
    assert!(snapshot_of(&got).is_some());
    assert_eq!(flaps(), vec![1], "coming back isn't a flap");
    assert!(core.tick(s(180)).is_empty());
    assert_eq!(flaps(), vec![2], "the next loss is");
}

#[test]
fn pushes_are_resent_until_acked_and_a_lost_one_is_mended_by_a_snapshot() {
    let t0 = Instant::now();
    let (plan, core, mut node) = linked(t0);
    let ms = |n: u64| t0 + Duration::from_millis(n);
    let ops = {
        let mut nodes = plan.nodes();
        let remote = nodes.get_mut("sg1").unwrap();
        assert_eq!(remote.introduce(1, 2, ip("203.0.113.2")), Some(PORTS.0));
        remote.take_ops()
    };
    // Sent at once, and lost.
    assert_eq!(core.push("sg1", ops.clone(), t0).len(), 1);
    assert_eq!(core.pending("sg1"), 1);
    assert!(core.tick(ms(199)).is_empty());
    let resent = core.tick(ms(200));
    assert_eq!(resent.len(), 1);
    assert_eq!(take(&core, &mut node, resent, ms(200)), ops);
    assert_eq!(core.pending("sg1"), 0);

    // Lost every time: given up on after 5 s, and the node is sent its whole table instead.
    let ops = {
        let mut nodes = plan.nodes();
        let remote = nodes.get_mut("sg1").unwrap();
        remote.introduce(3, 4, ip("203.0.113.4"));
        remote.take_ops()
    };
    core.push("sg1", ops, ms(1_000));
    for at in [1_200, 1_400, 1_800, 2_600, 4_200] {
        assert_eq!(core.tick(ms(at)).len(), 1, "a resend at {at}");
    }
    let mended = core.tick(ms(6_000));
    let got = take(&core, &mut node, mended, ms(6_000));
    let mut table = snapshot_of(&got).expect("a snapshot");
    table.sort_by_key(|o| o.port);
    assert_eq!(table.iter().map(|o| (o.port, o.gen, o.pid)).collect::<Vec<_>>(), vec![(30000, 1, 1), (30001, 1, 3)]);
    assert_eq!(table[1].peers.len(), 1);
    assert!(table[1].peers.iter().all(|p| p.hold_left_s <= 600));
    assert_eq!(core.pending("sg1"), 0);

    // And every minute anyway.
    say(&core, &mut node, vec![activity(Vec::new())], ms(60_000));
    assert!(core.tick(ms(65_000)).is_empty());
    let got = take(&core, &mut node, core.tick(ms(66_000)), ms(66_000));
    assert!(snapshot_of(&got).is_some());
}

#[test]
fn after_mm_restarts_the_node_is_reset_first_then_registered_again() {
    let t0 = Instant::now();
    let (_, old, mut node) = linked(t0);
    drop(old);
    // The new MM, with a later epoch and an empty plan, hears the node's report first.
    let (plan, _) = plan(false);
    let core = Core::new(plan, vec![conf(None)], 1_001, &logger());
    let report = node.send_once(vec![activity(Vec::new())]).unwrap().remove(0);
    let out = core.receive(&report, node_at(), t0);
    assert!(plan.nodes().is_empty(), "not before its hello");
    // Told again only after a second.
    let again = node.send_once(vec![activity(Vec::new())]).unwrap().remove(0);
    assert_eq!(core.receive(&again, node_at(), t0 + Duration::from_millis(10)).len(), 1, "only its ack");
    let mut got = Vec::new();
    let mut change = None;
    for (_, datagram) in out {
        if let Ok(received) = node.receive(&datagram) {
            change = change.or(Some(received.change));
            got.extend(received.ops);
        }
    }
    assert_eq!(change, Some(PeerChange::Restarted));
    assert_eq!(got, vec![Op::Reset]);
    // The node says hello to the new MM: registered, and its (empty) table without a reset.
    let got = say(&core, &mut node, vec![hello()], t0 + Duration::from_millis(20));
    assert_eq!(snapshot_of(&got), Some(Vec::new()));
    assert!(!got.contains(&Op::Reset));
    assert!(plan.nodes().is_up("sg1", t0 + Duration::from_millis(20)));
}

#[test]
fn a_restarted_node_gets_its_table_again() {
    let t0 = Instant::now();
    let (plan, core, mut node) = linked(t0);
    let ops = {
        let mut nodes = plan.nodes();
        let remote = nodes.get_mut("sg1").unwrap();
        remote.introduce(1, 2, ip("203.0.113.2"));
        remote.introduce(2, 1, ip("203.0.113.1"));
        remote.take_ops()
    };
    let out = core.push("sg1", ops, t0);
    take(&core, &mut node, out, t0);
    // Pushed while it restarts: left for the snapshot.
    let ops = {
        let mut nodes = plan.nodes();
        let remote = nodes.get_mut("sg1").unwrap();
        remote.introduce(1, 5, ip("203.0.113.5"));
        remote.take_ops()
    };
    core.push("sg1", ops, t0);
    let mut node = node_link(2_001);
    let got = say(&core, &mut node, vec![hello()], t0);
    assert!(!got.contains(&Op::Reset));
    let mut table = snapshot_of(&got).unwrap();
    table.sort_by_key(|o| o.port);
    assert_eq!(table.iter().map(|o| (o.port, o.pid, o.peers.len())).collect::<Vec<_>>(), vec![(30000, 1, 2), (30001, 2, 1)]);
    assert_eq!(core.pending("sg1"), 0, "what went to the node before its restart isn't resent");
    assert_eq!(core.node_epoch("sg1"), Some(2_001));
}

/// A log whose lines are kept, to see what it said.
#[derive(Clone, Default)]
struct Said(Arc<Mutex<Vec<String>>>);

impl slog::Drain for Said {
    type Ok = ();
    type Err = slog::Never;

    fn log(&self, record: &slog::Record<'_>, _: &slog::OwnedKVList) -> Result<(), slog::Never> {
        self.0.lock().unwrap().push(record.msg().to_string());
        Ok(())
    }
}

impl Said {
    fn logger(&self) -> Logger {
        Logger::root(self.clone(), slog::o!())
    }

    fn lines(&self, containing: &str) -> Vec<String> {
        self.0.lock().unwrap().iter().filter(|l| l.contains(containing)).cloned().collect()
    }
}

#[test]
fn a_node_of_another_release_links_while_they_share_a_protocol() {
    let t0 = Instant::now();
    let (plan, _) = plan(false);
    let core = Core::new(plan, vec![conf(None)], 1_000, &logger());
    // A node a release ahead, whose link protocol is one ahead too (it still speaks this one).
    let mut node = node_link(2_000).with_protocols(link::PROTOCOL, link::PROTOCOL + 1);
    let newer = Op::Hello {
        version: "99.0.0".into(),
        ports: vec![PORTS],
        public_ip: ip(NODE_IP),
    };
    let got = say(&core, &mut node, vec![newer], t0);
    assert_eq!(snapshot_of(&got), Some(Vec::new()), "registered and sent its table");
    assert!(plan.nodes().is_up("sg1", t0));
    assert_eq!(node.agreed(), Some(link::PROTOCOL), "this server's");
}

/// A node with no link protocol in common: refused, down at once, its players on this server's
/// own relay, and both ends say why.
#[test]
fn a_node_with_no_protocol_in_common_is_refused_and_its_players_stay_local() {
    let t0 = Instant::now();
    let said = Said::default();
    let (plan, sessions) = plan(true);
    let core = Core::new(plan, vec![conf(None)], 1_000, &said.logger());
    let mut node = node_link(2_000);
    say(&core, &mut node, vec![hello()], t0);
    assert!(plan.nodes().is_up("sg1", t0));
    let health = |now| core.health(now).into_iter().map(|h| (h.id, h.up, h.protocol)).collect::<Vec<_>>();
    assert_eq!(health(t0), vec![("sg1".to_owned(), true, Some(link::PROTOCOL))], "as the coordinator is told");
    let template: StationURL = "udp:/address=203.0.113.1;port=3074;PID=1;RVCID=5".parse().unwrap();
    let (a, b) = (0x7e57_0d01, 0x7e57_0d02);
    sessions.set_urls(a, "prudp:/address=203.0.113.1;port=3074".parse().unwrap(), vec![template.clone()]);
    plan.pin(a, NodeId::Remote("sg1".into()));
    let viewer = ip("203.0.113.2");
    assert_eq!(plan.url(a, b, viewer, viewer, &template).unwrap().node, NodeId::Remote("sg1".into()));

    // The node restarts on a release two protocols ahead.
    let far = link::PROTOCOL + 2;
    let mut node = node_link(2_001).with_protocols(far, far);
    let hello_again = node.send(vec![hello()], t0).unwrap().remove(0);
    let out = core.receive(&hello_again, node_at(), t0);
    assert!(!plan.nodes().is_up("sg1", t0), "down at once, not after its silence");
    assert_eq!(health(t0), vec![("sg1".to_owned(), false, None)]);
    assert_eq!(core.health(t0)[0].flaps, 1, "going down for the wrong protocol is counted");
    assert_eq!(plan.url(a, b, viewer, viewer, &template).unwrap().node, NodeId::Local, "this server's own relay");
    // It's told which protocols this server speaks, so it can say so too.
    assert_eq!(out.len(), 1);
    assert_eq!(
        node.receive(&out[0].1).unwrap_err(),
        link::Reject::Protocol {
            oldest: link::OLDEST_PROTOCOL,
            newest: link::PROTOCOL
        }
    );
    // Said once, and told again only every few seconds.
    let again = node.send(vec![hello()], t0).unwrap().remove(0);
    assert!(core.receive(&again, node_at(), t0 + Duration::from_secs(1)).is_empty());
    let later = node.send(vec![hello()], t0).unwrap().remove(0);
    assert_eq!(core.receive(&later, node_at(), t0 + NOTICE_EVERY).len(), 1);
    let lines = said.lines("speaks relay link protocol");
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].contains(&format!("protocol {far} and")) && lines[0].contains("own relay"), "{}", lines[0]);
    assert_eq!(said.lines("down: it can't link").len(), 1);
}

/// The real node and MM's link, on loopback, a protocol apart and two apart.
#[test]
fn the_real_node_and_mm_link_a_protocol_apart_but_not_two() {
    for (ahead, links) in [(1, true), (2, false)] {
        let (mm_said, node_said) = (Said::default(), Said::default());
        let dir = tempfile::tempdir().unwrap();
        let mm_socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = UdpSocket::bind("127.0.0.1:0").unwrap();
        let numbers = vec![port.local_addr().unwrap().port()];
        let mut settings = crate::relay_node::Settings::loopback("t5", mm_socket.local_addr().unwrap(), KEY, dir.path(), numbers.clone());
        let newest = link::PROTOCOL + ahead;
        settings.protocols = (newest - 1, newest);
        let (plan, _) = plan(true);
        let conf = NodeConf::new("t5", IpAddr::V4(Ipv4Addr::LOCALHOST), Some(numbers), KEY, None);
        let mm = start_on(&mm_said.logger(), plan, vec![conf], mm_socket, 1_000).unwrap();
        let link = UdpSocket::bind("127.0.0.1:0").unwrap();
        let node = crate::relay_node::start(&node_said.logger(), &settings, vec![port], link, 5_000).unwrap();
        if links {
            // MM can call the node up before the node has logged that it linked.
            wait("the node a protocol ahead to be up and say so", || {
                plan.nodes().is_up("t5", Instant::now()) && !node_said.lines("Linked to MM").is_empty()
            });
            assert!(node_said.lines("Linked to MM").iter().any(|l| l.contains(&format!("protocol {}", link::PROTOCOL))));
        } else {
            wait("both ends to say why they don't link", || {
                !mm_said.lines("speaks relay link protocol").is_empty() && !node_said.lines("speaks relay link protocol").is_empty()
            });
            assert!(plan.nodes().is_empty(), "never used");
            assert!(node_said.lines("Update the older of the two").len() == 1);
        }
        node.stop();
        mm.stop();
    }
}

#[test]
fn reports_of_relayed_pairs_refusals_and_activity_reach_the_plan() {
    let t0 = Instant::now();
    let (plan, core, mut node) = linked(t0);
    {
        let mut nodes = plan.nodes();
        let remote = nodes.get_mut("sg1").unwrap();
        remote.introduce(1, 2, ip("203.0.113.2"));
        remote.introduce(2, 1, ip("203.0.113.1"));
        remote.take_ops();
    }
    say(
        &core,
        &mut node,
        vec![
            Op::Relayed {
                a: 2,
                b: 1,
                ports: vec![30001, 30000],
            },
            // Players it has no ports for here: a node can't have them relayed.
            Op::Relayed { a: 7, b: 8, ports: vec![30002] },
            Op::Adopted {
                port: 30000,
                peer_pid: 2,
                early_ms: 12,
            },
        ],
        t0,
    );
    assert_eq!(plan.carrier(1, 2), Some(NodeId::Remote("sg1".into())));
    assert_eq!(plan.carrier(7, 8), None);

    // A refusal: the port is held for the node's player, listed in snapshots at the refused gen,
    // and not given to the next player.
    say(
        &core,
        &mut node,
        vec![Op::Nak {
            port: 30000,
            gen: 1,
            why: "in use".into(),
        }],
        t0,
    );
    {
        let mut nodes = plan.nodes();
        let remote = nodes.get_mut("sg1").unwrap();
        assert!(remote.held(30000));
        assert_eq!(remote.port_of(1), None);
        assert_eq!(remote.introduce(9, 2, ip("203.0.113.2")), Some(30002));
        remote.take_ops();
        // An older gen's activity keeps a held port held; another port's old gen doesn't count.
        remote.report_idle(30000, 0, Duration::ZERO);
        assert!(remote.held(30000));
    }
    say(&core, &mut node, vec![activity(Vec::new())], t0 + SNAPSHOT_EVERY);
    let got = take(&core, &mut node, core.tick(t0 + SNAPSHOT_EVERY), t0 + SNAPSHOT_EVERY);
    let table = snapshot_of(&got).unwrap();
    let held = table.iter().find(|o| o.port == 30000).unwrap();
    assert_eq!((held.pid, held.gen), (plan::HELD, 1));

    // Activity reports keep a port's player from being reclaimed.
    {
        let mut nodes = plan.nodes();
        let remote = nodes.get_mut("sg1").unwrap();
        remote.make_quiet(30001, RECLAIM_AFTER + Duration::from_secs(1));
    }
    say(
        &core,
        &mut node,
        vec![activity(vec![PortActivity {
            port: 30001,
            gen: 1,
            idle_ms: 0,
            fwd_pkts: 10,
            drops: link::Drops::default(),
        }])],
        t0,
    );
    let mut nodes = plan.nodes();
    let remote = nodes.get_mut("sg1").unwrap();
    assert_eq!(remote.introduce(20, 21, ip("203.0.113.21")), Some(30003), "the last free one");
    assert_eq!(remote.introduce(22, 21, ip("203.0.113.21")), None, "2's port is in use, by the report");
    drop(nodes);
    plan.gone(2);
    assert_eq!(plan.carrier(1, 2), None, "forgotten as either signs out");
}

#[test]
fn settings_are_off_by_default_and_checked() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("sg1.key"), [7u8; 32]).unwrap();
    let database = dir.path().join("crosscom.db");
    let config = |section: &str| -> Result<Config, String> {
        let text = format!("database = {:?}\n{section}", database.to_str().unwrap());
        toml::from_str::<Config>(&text).map_err(|e| e.to_string())?.with_env(|_| None)
    };
    assert!(settings(&config("").unwrap()).unwrap().is_none(), "off by default");
    let good = "[relay_nodes]\nlink = \"0.0.0.0:21049\"\n[[relay_nodes.nodes]]\nid = \"sg1\"\naddress = \"203.0.113.10\"\nports = \"21032-21047\"\nkey_file = \"sg1.key\"\nregion = \"Singapore\"\n[[relay_nodes.nodes]]\nid = \"seoul\"\naddress = \"198.51.100.20\"\nkey = \"0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a\"\n";
    let s = settings(&config(good).unwrap()).unwrap().unwrap();
    assert_eq!(s.listen, "0.0.0.0:21049".parse().unwrap());
    assert_eq!(s.nodes.len(), 2);
    assert_eq!(s.nodes[0].ports.as_ref().map(Vec::len), Some(16));
    assert_eq!((s.nodes[0].key, s.nodes[1].key), ([7; 32], [10; 32]));
    assert_eq!(s.nodes[1].ports, None);
    assert_eq!(s.epoch_file, dir.path().join(EPOCH_FILE));
    // Each of these keeps the server from starting.
    for (bad, why) in [
        ("[relay_nodes]\n[[relay_nodes.nodes]]\nid = \"a\"\naddress = \"203.0.113.10\"\nkey_file = \"sg1.key\"\n", "nodes but no link"),
        ("[relay_nodes]\nlink = \"0.0.0.0:21049\"\n", "a link but no nodes"),
        ("[relay_nodes]\nlink = \"mm:21049\"\n[[relay_nodes.nodes]]\nid = \"a\"\naddress = \"203.0.113.10\"\nkey_file = \"sg1.key\"\n", "a name"),
        ("[relay_nodes]\nlink = \"0.0.0.0:21031\"\n[[relay_nodes.nodes]]\nid = \"a\"\naddress = \"203.0.113.10\"\nkey_file = \"sg1.key\"\n", "the secure port"),
        ("[relay_nodes]\nlink = \"0.0.0.0:21032\"\n[[relay_nodes.nodes]]\nid = \"a\"\naddress = \"203.0.113.10\"\nkey_file = \"sg1.key\"\n", "a relay port"),
        ("[relay_nodes]\nlink = \"0.0.0.0:21049\"\n[[relay_nodes.nodes]]\nid = \"local\"\naddress = \"203.0.113.10\"\nkey_file = \"sg1.key\"\n", "local"),
        ("[relay_nodes]\nlink = \"0.0.0.0:21049\"\n[[relay_nodes.nodes]]\nid = \"a b\"\naddress = \"203.0.113.10\"\nkey_file = \"sg1.key\"\n", "an id with a space"),
        ("[relay_nodes]\nlink = \"0.0.0.0:21049\"\n[[relay_nodes.nodes]]\nid = \"a\"\naddress = \"relay.example\"\nkey_file = \"sg1.key\"\n", "a node's name"),
        ("[relay_nodes]\nlink = \"0.0.0.0:21049\"\n[[relay_nodes.nodes]]\nid = \"a\"\naddress = \"203.0.113.10\"\n", "no key"),
        ("[relay_nodes]\nlink = \"0.0.0.0:21049\"\n[[relay_nodes.nodes]]\nid = \"a\"\naddress = \"203.0.113.10\"\nkey_file = \"missing.key\"\n", "a missing key"),
        ("[relay_nodes]\nlink = \"0.0.0.0:21049\"\n[[relay_nodes.nodes]]\nid = \"a\"\naddress = \"203.0.113.10\"\nkey = \"short\"\n", "a short key"),
        ("[relay_nodes]\nlink = \"0.0.0.0:21049\"\n[[relay_nodes.nodes]]\nid = \"a\"\naddress = \"203.0.113.10\"\nkey_file = \"sg1.key\"\nports = \"off\"\n", "no ports"),
        ("[relay_nodes]\nlink = \"0.0.0.0:21049\"\n[[relay_nodes.nodes]]\nid = \"a\"\naddress = \"203.0.113.10\"\nkey_file = \"sg1.key\"\n[[relay_nodes.nodes]]\nid = \"a\"\naddress = \"203.0.113.11\"\nkey_file = \"sg1.key\"\n", "an id twice"),
        ("[relay_nodes]\nlink = \"0.0.0.0:21049\"\n[[relay_nodes.nodes]]\nid = \"a\"\naddress = \"203.0.113.10\"\nkey_file = \"sg1.key\"\nsecret = 1\n", "an unknown setting"),
    ] {
        assert!(config(bad).is_err(), "{why}");
    }
    // A relay node ignores the section.
    std::fs::write(dir.path().join("relay-link.key"), [7u8; 32]).unwrap();
    let relay = "role = \"relay\"\npublic_address = \"203.0.113.10\"\n[relay_role]\nmm_address = \"198.51.100.1:21049\"\n[relay_nodes]\nlink = \"0.0.0.0:21049\"\n";
    assert!(config(relay).is_ok());
    // The key never prints.
    let entry = config(good).unwrap().relay_nodes.nodes[1].clone();
    assert!(!format!("{entry:?}").contains("0a0a"));

    // Whose home each node is.
    let homes = "[relay_nodes]\nlink = \"0.0.0.0:21049\"\ndefault = \"local\"\n[[relay_nodes.homes]]\naddress = \"203.0.113.0/24\"\nnode = \"seoul\"\n[[relay_nodes.force]]\naccount = \"bot-a\"\nnode = \"seoul\"\n[[relay_nodes.nodes]]\nid = \"seoul\"\naddress = \"198.51.100.20\"\nkey_file = \"sg1.key\"\ncountries = [\"KR\", \"JP\"]\nregistries = [\"apnic\"]\nexcept_countries = [\"AU\"]\n";
    let s = settings(&config(homes).unwrap()).unwrap().unwrap();
    assert_eq!(s.choice.wanted(ip("203.0.113.9")).0, NodeId::Remote("seoul".into()));
    assert_eq!(s.choice.wanted(ip("1.0.1.9")).0, NodeId::Remote("seoul".into()), "China, APNIC's");
    assert_eq!(s.choice.wanted(ip("1.0.0.1")).0, NodeId::Local, "Australia, excepted");
    assert_eq!(s.choice.forced(None, || Some("bot-a".into())), Some(NodeId::Remote("seoul".into())));
    for (from, to, why) in [
        ("\"JP\"", "\"UK\"", "no such country"),
        ("\"apnic\"", "\"asia\"", "no such registry"),
        ("default = \"local\"", "default = \"tokyo\"", "an unknown default"),
        ("address = \"203.0.113.0/24\"", "address = \"somewhere\"", "a home that isn't an address"),
        ("account = \"bot-a\"", "account = \"bot-a\"\naddress = \"203.0.113.1\"", "a force by both"),
    ] {
        assert!(config(&homes.replace(from, to)).is_err(), "{why}");
    }
    // Forced from the environment, as a test rig sets it.
    let text = format!("database = {:?}\n{homes}", database.to_str().unwrap());
    let env = |name: &str| (name == "CROSSCOM_RELAY_FORCE").then(|| "bot-b=seoul, 203.0.113.7=local".to_owned());
    let from_env = toml::from_str::<Config>(&text).unwrap().with_env(env).unwrap();
    let s = settings(&from_env).unwrap().unwrap();
    assert_eq!(s.choice.forced(None, || Some("BOT-B".into())), Some(NodeId::Remote("seoul".into())));
    assert_eq!(s.choice.forced(Some(ip("203.0.113.7")), || None), Some(NodeId::Local));
    let bad = |name: &str| (name == "CROSSCOM_RELAY_FORCE").then(|| "bot-b".to_owned());
    assert!(toml::from_str::<Config>(&text).unwrap().with_env(bad).is_err(), "no node");
    let unknown = |name: &str| (name == "CROSSCOM_RELAY_FORCE").then(|| "bot-b=tokyo".to_owned());
    assert!(toml::from_str::<Config>(&text).unwrap().with_env(unknown).is_err(), "an unknown node");
}

/// Waits (at most 10 s) for `done`.
fn wait(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < deadline, "waited too long: {what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// MM's link and a real relay node, on loopback.
struct Rig {
    plan: &'static Plan,
    sessions: Arc<Sessions>,
    mm_socket: UdpSocket,
    link: Option<Running>,
    node: Option<crate::relay_node::Running>,
    settings: crate::relay_node::Settings,
    ports: Vec<UdpSocket>,
    numbers: Vec<u16>,
    dir: tempfile::TempDir,
}

impl Rig {
    fn new(ports: usize, local: bool) -> Rig {
        let dir = tempfile::tempdir().unwrap();
        let mm_socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        let sockets: Vec<UdpSocket> = (0..ports).map(|_| UdpSocket::bind("127.0.0.1:0").unwrap()).collect();
        let numbers: Vec<u16> = sockets.iter().map(|s| s.local_addr().unwrap().port()).collect();
        let settings = crate::relay_node::Settings::loopback("t5", mm_socket.local_addr().unwrap(), KEY, dir.path(), numbers.clone());
        let (plan, sessions) = plan(local);
        let mut rig = Rig {
            plan,
            sessions,
            mm_socket,
            link: None,
            node: None,
            settings,
            ports: sockets,
            numbers,
            dir,
        };
        rig.start_mm(plan, false);
        rig.start_node();
        rig
    }

    fn core(&self) -> &Core {
        &self.link.as_ref().unwrap().core
    }

    /// MM, for `plan`; with `running_node`, waits until the node running is linked to it again.
    fn start_mm(&mut self, plan: &'static Plan, running_node: bool) {
        self.plan = plan;
        let epoch = crate::relay_node::boot_epoch(&self.dir.path().join(EPOCH_FILE)).unwrap();
        let conf = NodeConf::new("t5", IpAddr::V4(Ipv4Addr::LOCALHOST), Some(self.numbers.clone()), KEY, None);
        self.link = Some(start_on(&logger(), plan, vec![conf], self.mm_socket.try_clone().unwrap(), epoch).unwrap());
        if running_node {
            // MM can't speak first to a node it hasn't heard since its restart: the node's next
            // report (every 5 s) is answered with a reset, and the node says hello again.
            wait("the node to say hello to the new MM", || plan.nodes().is_up("t5", Instant::now()));
            wait("its snapshot to be acked", || self.core().pending("t5") == 0);
        }
    }

    fn start_node(&mut self) {
        let epoch = crate::relay_node::boot_epoch(&self.settings.epoch_file).unwrap();
        let sockets = self.ports.iter().map(|s| s.try_clone().unwrap()).collect();
        let link = UdpSocket::bind("127.0.0.1:0").unwrap();
        self.node = Some(crate::relay_node::start(&logger(), &self.settings, sockets, link, epoch).unwrap());
        wait("the node to be up and given its table", || {
            self.core().node_epoch("t5") == Some(epoch) && self.plan.nodes().is_up("t5", Instant::now()) && self.core().pending("t5") == 0
        });
    }

    fn node(&self) -> &crate::relay_node::Running {
        self.node.as_ref().unwrap()
    }

    /// `a` and `b` may send to each other's ports on the node, pushed as the plan does.
    fn introduce(&self, a: u32, a_seen: &str, b: u32, b_seen: &str) {
        {
            let mut nodes = self.plan.nodes();
            let remote = nodes.get_mut("t5").unwrap();
            assert!(remote.introduce(a, b, ip(b_seen)).is_some());
            assert!(remote.introduce(b, a, ip(a_seen)).is_some());
        }
        self.plan.push_queued();
    }

    fn port_of(&self, pid: u32) -> SocketAddr {
        let port = self.plan.nodes().get("t5").unwrap().port_of(pid).unwrap();
        SocketAddr::from((Ipv4Addr::LOCALHOST, port))
    }

    fn index_of(&self, pid: u32) -> usize {
        let port = self.port_of(pid).port();
        self.numbers.iter().position(|&p| p == port).unwrap()
    }

    fn acked(&self) {
        wait("MM's pushes to be acked", || self.core().pending("t5") == 0);
    }
}

fn player(at: &str) -> Option<UdpSocket> {
    let socket = UdpSocket::bind(at).ok()?;
    socket.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    Some(socket)
}

fn receive(socket: &UdpSocket) -> (Vec<u8>, SocketAddr) {
    let mut buf = [0u8; 64];
    let (n, from) = socket.recv_from(&mut buf).expect("a forwarded packet");
    (buf[..n].to_vec(), from)
}

const PA: u32 = 0x7e57_0a01;
const PB: u32 = 0x7e57_0a02;

/// Player A's game sends first (to B's port: dropped, but the node learns where A's packets come
/// from), then B's: B's goes to A, and from then on both ways. Each packet's arrival at the node
/// is waited for, as each port has a thread of its own.
fn games_reach_each_other(rig: &Rig, a: &UdpSocket, b: &UdpSocket, round: &str) {
    let (to_a, to_b) = (rig.port_of(PA), rig.port_of(PB));
    a.send_to(format!("a-{round}").as_bytes(), to_b).unwrap();
    let i = rig.index_of(PB);
    wait("A's first packet to reach the node", || rig.node().knows(i, PA));
    b.send_to(format!("b-{round}").as_bytes(), to_a).unwrap();
    assert_eq!(receive(a), (format!("b-{round}").into_bytes(), to_b), "from B's port, {round}");
    a.send_to(format!("a2-{round}").as_bytes(), to_b).unwrap();
    assert_eq!(receive(b), (format!("a2-{round}").into_bytes(), to_a), "A's first never went, {round}");
}

/// Two games through the node: a lost push (resent), the node restarting mid-match, a port kept
/// for its match against a reassignment from a stale report (and a snapshot after), and MM
/// restarting.
#[test]
fn two_games_through_a_node_and_everything_that_can_go_wrong() {
    // Each on an address of its own (all of 127/8 is this machine's on Linux).
    let (Some(a), Some(b)) = (player("127.0.0.2:0"), player("127.0.0.3:0")) else {
        eprintln!("skipped: needs 127.0.0.2 and .3 on loopback");
        return;
    };
    let mut rig = Rig::new(2, false);

    // The push is lost: it's resent within a fraction of a second.
    rig.link.as_ref().unwrap().lose(usize::MAX);
    rig.introduce(PA, "127.0.0.2", PB, "127.0.0.3");
    assert!(rig.core().pending("t5") >= 1, "sent as it was decided, before the caller went on");
    std::thread::sleep(Duration::from_millis(50));
    rig.link.as_ref().unwrap().lose(0);
    rig.acked();
    games_reach_each_other(&rig, &a, &b, "first");
    wait("MM to hear the pair was relayed", || rig.plan.carrier(PA, PB) == Some(NodeId::Remote("t5".into())));

    // The node restarts mid-match: it's sent its table, and after one packet each way the games
    // reach each other again.
    rig.node.take().unwrap().stop();
    rig.start_node();
    games_reach_each_other(&rig, &a, &b, "after the node's restart");

    // A stale report has MM give A's port to another player: the node keeps it for A's match.
    let port_a = rig.port_of(PA).port();
    {
        let mut nodes = rig.plan.nodes();
        let remote = nodes.get_mut("t5").unwrap();
        remote.make_quiet(port_a, RECLAIM_AFTER + Duration::from_secs(1));
        assert_eq!(remote.introduce(0x7e57_0a03, 0x7e57_0a04, ip("203.0.113.4")), Some(port_a));
    }
    rig.plan.push_queued();
    wait("the node's refusal", || rig.plan.nodes().get("t5").unwrap().held(port_a));
    // Its next snapshot lists the port as held: the node keeps A on it.
    let sent = rig.core().snapshots("t5");
    rig.plan.nodes().get_mut("t5").unwrap().needs_snapshot = true;
    wait("the snapshot", || rig.core().snapshots("t5") > sent);
    rig.acked();
    b.send_to(b"b-held", SocketAddr::from((Ipv4Addr::LOCALHOST, port_a))).unwrap();
    assert_eq!(receive(&a).0, b"b-held".to_vec(), "A's match goes on");

    // MM restarts, with a new plan: the node forgets its table and is given the new one; the
    // games reach each other once they're introduced again.
    rig.link.take().unwrap().stop();
    let (plan, _) = plan(false);
    rig.start_mm(plan, true);
    assert!(rig.plan.nodes().get("t5").unwrap().port_of(PA).is_none());
    rig.introduce(PA, "127.0.0.2", PB, "127.0.0.3");
    rig.acked();
    games_reach_each_other(&rig, &a, &b, "after MM's restart");

    rig.node.take().unwrap().stop();
    rig.link.take().unwrap().stop();
}

/// Through the plan as the game services ask it: a pinned player's URL is on the node, its ops
/// leave before the URL is handed back, and a pair the node has no room for goes to `local`.
#[test]
fn urls_on_a_node_are_pushed_first_and_a_full_node_falls_back_to_local() {
    let rig = Rig::new(2, true);
    let template: StationURL = "udp:/address=203.0.113.1;port=3074;PID=1;RVCID=5".parse().unwrap();
    let (a, b, c, d) = (0x7e57_0b01, 0x7e57_0b02, 0x7e57_0b03, 0x7e57_0b04);
    for (pid, at) in [(a, "203.0.113.1"), (c, "203.0.113.3")] {
        rig.sessions
            .set_urls(pid, format!("prudp:/address={at};port=3074").parse().unwrap(), vec![template.clone()]);
        rig.plan.pin(pid, NodeId::Remote("t5".into()));
    }
    // Nothing gets out, so whatever is waiting for an ack was sent as `url` ran.
    rig.link.as_ref().unwrap().lose(usize::MAX);
    let viewer = ip("203.0.113.2");
    let url = rig.plan.url(a, b, viewer, viewer, &template).unwrap();
    assert!(rig.core().pending("t5") >= 1, "pushed before the URL came back");
    assert_eq!(url.node, NodeId::Remote("t5".into()));
    assert_eq!((url.url.address.as_str(), url.url.port), ("127.0.0.1", rig.numbers[0]));
    rig.link.as_ref().unwrap().lose(0);
    rig.acked();
    // The node has one port left; c and d need two.
    let url = rig.plan.url(c, d, ip("203.0.113.4"), ip("203.0.113.4"), &template).unwrap();
    assert_eq!(url.node, NodeId::Local);
}

/// The node choice end to end: a player forced onto the node is told its relay URL there by the
/// address echo (and the node is told first); one with no home on a node is told the server's
/// own; when the two meet, in a session the first hosts, both are carried by the host's node,
/// and the conflict is counted for the connection records.
#[test]
fn the_echo_homes_a_player_on_its_node_and_a_conflicting_pair_goes_to_the_hosts() {
    let rig = Rig::new(2, true);
    let (host, member) = (0x7e57_0c01, 0x7e57_0c02);
    let (host_at, member_at) = ("203.0.113.31", "203.0.113.32");
    let force = [crate::config::RelayForce {
        account: None,
        address: Some(host_at.into()),
        node: "t5".into(),
    }];
    let rules = [crate::relay::choice::NodeRules {
        id: "t5",
        countries: &[],
        registries: &[],
        except_countries: &[],
    }];
    rig.plan.set_choice(Choice::from_settings(&rules, None, &[], &force, |_| true).unwrap());
    let template = |at: &str, pid: u32| -> StationURL { format!("udp:/address={at};port=3074;PID={pid};RVCID=5").parse().unwrap() };
    for (pid, at) in [(host, host_at), (member, member_at)] {
        rig.sessions
            .set_urls(pid, format!("prudp:/address={at};port=3074").parse().unwrap(), vec![template(at, pid)]);
    }
    // Their routers are symmetric: the relay carries them, from the echo on.
    rig.sessions.said_nat(host, "symmetric");
    rig.sessions.said_nat(member, "symmetric");
    rig.link.as_ref().unwrap().lose(usize::MAX);
    let echoed = rig.plan.echo(SocketAddr::new(ip(host_at), 3074)).unwrap();
    assert!(rig.core().pending("t5") >= 1, "the node told before the echo is answered");
    rig.link.as_ref().unwrap().lose(0);
    assert_eq!(echoed, SocketAddr::from((Ipv4Addr::LOCALHOST, rig.numbers[0])), "its port on the node");
    assert_eq!(rig.plan.echo(SocketAddr::new(ip(host_at), 3074)), Some(echoed), "the same each time it asks");
    let local = rig.plan.echo(SocketAddr::new(ip(member_at), 3074)).unwrap();
    assert_ne!(local.ip(), IpAddr::V4(Ipv4Addr::LOCALHOST), "the server's own relay");
    rig.acked();
    // They meet in the host's lobby: the member's URL for the host is on the host's node too.
    let key = rig.sessions.create(host, 1, &[(3, 6), (7, 1)]).unwrap();
    rig.sessions.join(member, key).unwrap();
    assert!(!rig.plan.conflicted(host, member));
    let url = rig.plan.url(member, host, ip(host_at), ip(host_at), &template(member_at, member)).unwrap();
    assert_eq!(url.node, NodeId::Remote("t5".into()));
    assert_eq!((url.url.address.as_str(), url.url.port), ("127.0.0.1", rig.numbers[1]));
    assert!(rig.plan.conflicted(host, member), "counted for the records");
    rig.acked();
}

/// The path is the pair's: a player the relay must carry is relayed with each player it plays,
/// and those players keep playing each other directly.
#[test]
fn only_the_pair_that_needs_the_relay_is_relayed() {
    let rig = Rig::new(2, true);
    let (a, b, c) = (0x7e57_0d01, 0x7e57_0d02, 0x7e57_0d03);
    for (pid, at) in [(a, "203.0.113.41"), (b, "203.0.113.42"), (c, "203.0.113.43")] {
        rig.sessions.set_urls(
            pid,
            format!("prudp:/address={at};port=3074").parse().unwrap(),
            vec![format!("udp:/address={at};port=3074;PID={pid};RVCID=5").parse().unwrap()],
        );
    }
    assert!(!rig.plan.pair_relayed(a, b), "two ordinary players play directly");
    assert!(!rig.plan.pair_relayed(b, c));
    rig.sessions.said_nat(a, "symmetric");
    assert!(rig.plan.pair_relayed(a, b), "the player whose router needs it");
    assert!(rig.plan.pair_relayed(c, a), "with every player it plays");
    assert!(!rig.plan.pair_relayed(b, c), "the others play each other directly");
    // A join of two others failed: those two only.
    let d = 0x7e57_0d04;
    rig.sessions.set_urls(
        d,
        "prudp:/address=203.0.113.44;port=3074".parse().unwrap(),
        vec!["udp:/address=203.0.113.44;port=3074;PID=1;RVCID=5".parse().unwrap()],
    );
    // A player the echo gave a relay URL stays relayed whatever address it is seen at.
    rig.plan.pin(d, NodeId::Local);
    assert!(rig.plan.pair_relayed(d, b));
    assert!(rig.plan.pair_relayed(d, c));
    rig.plan.gone(d);
    rig.plan.needs(&logger(), b, c, "couldn't keep a join");
    assert!(rig.plan.pair_relayed(c, b));
    assert!(!rig.plan.pair_relayed(b, d), "nor is b relayed with the rest");
    assert!(!rig.plan.pair_relayed(c, d));
}
