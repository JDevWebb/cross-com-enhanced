//! The matchmaking server's (MM's) end of the relay link: the relay nodes listed in
//! `[relay_nodes]` open a link to it, and it tells them whom to forward between.
//!
//! Off unless `relay_nodes.link` is set: a server without it opens no port and its relay is only
//! its own, as before. With it, the server listens for the nodes' links on that UDP port and:
//! - knows a datagram's node by the address it comes from (the node's configured `address`) and
//!   its key (`link.rs` refuses anything not sealed with it, replayed or from an old epoch);
//! - registers a node in the plan (`relay::plan`) on its `Hello`, when the address and ports it
//!   says it has are those configured, and answers with a `Snapshot` of the node's table (with a
//!   `Reset` first if the node still has a table from before this server restarted);
//! - counts a node as up while it's heard (any datagram, its activity reports every 3 s), and
//!   down after [`plan::HEALTHY_FOR`] of silence;
//! - links with a node of another release as long as they share a link protocol (`link.rs`); a
//!   node with none in common is refused and down at once (its players stay on this server's own
//!   relay), it's told why ([`NOTICE_EVERY`] at most), and both ends log it;
//! - takes the node's reports: `Activity` (its ports' idle times, so a port is given to another
//!   player only once its own has been quiet long enough), `Relayed` (two players reached each
//!   other through it: relayed from now on, and noted for the connection records), `Nak` (it
//!   kept a port for a player still in a match) and `Adopted` (a packet that beat its
//!   introduction, counted);
//! - sends what the plan decides for a node at once, on the thread that decided it, before that
//!   thread answers its player (`Plan::set_push`), and resends it until acked;
//! - sends each node a snapshot every [`SNAPSHOT_EVERY`] too, and soon after a push was never
//!   acked, so a lost datagram is mended.
//!
//! Its epoch (see `link.rs`) is kept in `relay-link-mm.epoch` beside the database: a node that
//! hears a new one forgets its table, so after a restart this server sends first.
//!
//! The log names nodes, their addresses and accounts, never players' addresses.

use std::net::IpAddr;
use std::net::SocketAddr;
use std::net::UdpSocket;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::sync::Mutex;
use std::thread::JoinHandle;
use std::time::Duration;
use std::time::Instant;

use slog::debug;
use slog::info;
use slog::warn;
use slog::Logger;

use crate::config::Config;
use crate::link;
use crate::link::Link;
use crate::link::Op;
use crate::link::PeerChange;
use crate::link::Side;
use crate::link::Totals;
use crate::relay::choice::Choice;
use crate::relay::choice::NodeRules;
use crate::relay::plan;
use crate::relay::plan::NodeId;
use crate::relay::plan::Plan;

/// MM's epoch file, beside the database.
const EPOCH_FILE: &str = "relay-link-mm.epoch";
/// How often each node up is sent its whole table, in case an op was lost for good.
pub const SNAPSHOT_EVERY: Duration = Duration::from_secs(60);
/// How soon a node still talking to an older epoch of this server is told again.
const RESYNC_AFTER: Duration = Duration::from_secs(1);
/// How often a node's counters are logged, when they moved.
const STATUS_EVERY: Duration = Duration::from_secs(10 * 60);
/// How long the link's socket waits for a datagram before the timers are looked at.
const WAKE_EVERY: Duration = Duration::from_millis(250);
/// The longest region note.
const MAX_REGION: usize = 64;
/// How often a node refused for its link protocol is told which this server speaks.
pub const NOTICE_EVERY: Duration = Duration::from_secs(5);

/// A node as configured.
#[derive(Clone)]
pub struct NodeConf {
    pub id: String,
    /// Where players reach its ports, and where its link comes from.
    pub address: IpAddr,
    /// Its ports, if configured; else those it says it has.
    pub ports: Option<Vec<u16>>,
    key: [u8; link::KEY_LEN],
    pub region: Option<String>,
}

impl NodeConf {
    pub fn new(id: &str, address: IpAddr, ports: Option<Vec<u16>>, key: [u8; link::KEY_LEN], region: Option<String>) -> NodeConf {
        NodeConf {
            id: id.to_owned(),
            address,
            ports,
            key,
            region,
        }
    }

    /// The id and, if there is one, the region, for the log.
    fn name(&self) -> String {
        match &self.region {
            Some(region) => format!("{} ({region})", self.id),
            None => self.id.clone(),
        }
    }
}

/// The link's settings, from `[relay_nodes]`.
pub struct Settings {
    pub listen: SocketAddr,
    pub nodes: Vec<NodeConf>,
    pub epoch_file: PathBuf,
    /// Which node is whose home.
    pub choice: Choice,
}

/// The link's settings, checked; `None` when there's no link (the default).
///
/// # Errors
/// What's wrong, for the operator.
pub fn settings(config: &Config) -> Result<Option<Settings>, String> {
    let section = &config.relay_nodes;
    let Some(link) = section.link.as_deref().map(str::trim).filter(|l| !l.is_empty()) else {
        if !section.nodes.is_empty() {
            return Err("relay_nodes lists nodes but has no link: set relay_nodes.link (such as \"0.0.0.0:21049\")".into());
        }
        return Ok(None);
    };
    let listen: SocketAddr = link
        .parse()
        .map_err(|_| format!("relay_nodes.link {link:?} is an IP address and port to listen on, such as 0.0.0.0:21049"))?;
    if listen.port() == 0 {
        return Err("relay_nodes.link needs a port, not 0".into());
    }
    let relay_ports = config.relay_ports()?;
    if [config.auth_port, config.secure_port].contains(&listen.port()) || relay_ports.contains(&listen.port()) {
        return Err("relay_nodes.link's port can't be auth_port, secure_port or a relay port".into());
    }
    if section.nodes.is_empty() {
        return Err("relay_nodes.link is set but no node is listed ([[relay_nodes.nodes]])".into());
    }
    let mut nodes: Vec<NodeConf> = Vec::new();
    for entry in &section.nodes {
        let id = entry.id.trim();
        if !crate::federation::id_ok(id) || id.len() > link::MAX_NODE_ID || id.eq_ignore_ascii_case("local") {
            return Err(format!(
                "relay node id {id:?} must be 1-{} letters, digits and hyphens, and not \"local\"",
                link::MAX_NODE_ID
            ));
        }
        if nodes.iter().any(|n| n.id == id) {
            return Err(format!("relay node {id} is listed twice"));
        }
        let address: IpAddr = entry
            .address
            .trim()
            .parse()
            .map_err(|_| format!("relay node {id}'s address is its public IP address, not {:?}", entry.address))?;
        if address.is_unspecified() {
            return Err(format!("relay node {id}'s address is its public IP address, not {address}"));
        }
        let ports = match entry.ports.as_deref() {
            None => None,
            Some(ports) => {
                let ports = crate::relay::ports_from(Some(ports), 0).map_err(|e| format!("relay node {id}'s ports: {e}"))?;
                if ports.is_empty() {
                    return Err(format!("relay node {id}'s ports can't be off"));
                }
                Some(ports)
            }
        };
        let key = match (&entry.key, &entry.key_file) {
            (Some(key), None) => crate::relay_node::key_from(key.as_bytes()).ok_or_else(|| format!("relay node {id}'s key is 64 hex digits"))?,
            (None, Some(file)) => crate::relay_node::read_key(&config.data_dir().join(file))?,
            _ => return Err(format!("relay node {id} needs one of key_file and key: the same key as the node's")),
        };
        let region = entry.region.as_deref().map(str::trim).filter(|r| !r.is_empty());
        if region.is_some_and(|r| r.len() > MAX_REGION) {
            return Err(format!("relay node {id}'s region is a short note, at most {MAX_REGION} characters"));
        }
        nodes.push(NodeConf::new(id, address, ports, key, region.map(str::to_owned)));
    }
    let rules: Vec<NodeRules<'_>> = section
        .nodes
        .iter()
        .map(|entry| NodeRules {
            id: entry.id.trim(),
            countries: &entry.countries,
            registries: &entry.registries,
            except_countries: &entry.except_countries,
        })
        .collect();
    let choice = Choice::from_settings(&rules, section.default.as_deref(), &section.homes, &section.force, |c| crate::geo::table().knows(c))?;
    Ok(Some(Settings {
        listen,
        nodes,
        epoch_file: config.data_dir().join(EPOCH_FILE),
        choice,
    }))
}

/// What a node did since its counters were last logged.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Counts {
    relayed: u64,
    adopted: u64,
    naks: u64,
    /// Pushes never acked.
    expired: u64,
    /// Datagrams from its address refused.
    rejects: u64,
}

/// One node's end of the link.
struct Peer {
    conf: NodeConf,
    link: Link,
    /// Where its link comes from: the address its datagrams are answered at.
    at: Option<SocketAddr>,
    /// Its last `Hello` was taken: it's in the plan.
    registered: bool,
    /// The link protocols it last spoke, when none is one this server speaks (logged once), and
    /// when it was last told so.
    refused: Option<(u16, u16)>,
    notice_at: Option<Instant>,
    /// Up, as last logged.
    up: bool,
    /// How many times it's gone down since this server started.
    flaps: u64,
    /// When it was last sent a `Reset` or a snapshot, and a snapshot.
    synced_at: Option<Instant>,
    snapshot_at: Option<Instant>,
    /// The last snapshot's id: they rise within this server's epoch.
    snapshot_id: u64,
    counts: Counts,
    /// Its totals, as it last reported them, and as last logged.
    totals: Totals,
    logged_totals: Totals,
    status_at: Instant,
}

/// Datagrams to send, and where.
pub type Out = Vec<(SocketAddr, Vec<u8>)>;

/// MM's end of every node's link, without a socket: each call is given the time and returns
/// what to send.
pub struct Core {
    plan: &'static Plan,
    epoch: u64,
    peers: Mutex<Vec<Peer>>,
    logger: Logger,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// `ranges` as ports, if they're a sane set: no more than a relay may have, none twice.
fn ports_of(ranges: &[(u16, u16)]) -> Option<Vec<u16>> {
    let mut ports: Vec<u16> = Vec::new();
    for &(first, last) in ranges {
        if ports.len() + usize::from(last - first) + 1 > crate::relay::MAX_PORTS {
            return None;
        }
        ports.extend(first..=last);
    }
    let mut sorted = ports.clone();
    sorted.sort_unstable();
    sorted.dedup();
    (sorted.len() == ports.len()).then_some(ports)
}

impl Core {
    /// The link's end for each of `nodes`, at `epoch` (see `link::next_epoch`), for `plan`.
    pub fn new(plan: &'static Plan, nodes: Vec<NodeConf>, epoch: u64, logger: &Logger) -> Core {
        let now = Instant::now();
        let peers = nodes
            .into_iter()
            .map(|conf| Peer {
                link: Link::new(link::Key::new(&conf.key).expect("32 bytes"), &conf.id, Side::Mm, epoch),
                conf,
                at: None,
                registered: false,
                refused: None,
                notice_at: None,
                up: false,
                flaps: 0,
                synced_at: None,
                snapshot_at: None,
                snapshot_id: 0,
                counts: Counts::default(),
                totals: Totals::default(),
                logged_totals: Totals::default(),
                status_at: now,
            })
            .collect();
        Core {
            plan,
            epoch,
            peers: Mutex::new(peers),
            logger: logger.new(slog::o!("service" => "relay link")),
        }
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    /// A datagram that came to the link's port from `from`.
    pub fn receive(&self, datagram: &[u8], from: SocketAddr, now: Instant) -> Out {
        let ip = from.ip().to_canonical();
        let mut peers = lock(&self.peers);
        let mut accepted = None;
        let mut refused = None;
        // A node by its address; of several there (one machine, or tests), the one whose key it is.
        for (k, peer) in peers.iter_mut().enumerate() {
            if peer.conf.address.to_canonical() != ip {
                continue;
            }
            match peer.link.receive(datagram) {
                Ok(received) => {
                    accepted = Some((k, received));
                    break;
                }
                Err(why) => refused = Some((k, why)),
            }
        }
        let Some((k, received)) = accepted else {
            match refused {
                Some((k, link::Reject::Protocol { oldest, newest })) => return self.wrong_protocol(&mut peers[k], (oldest, newest), from, now),
                Some((k, why)) => {
                    let peer = &mut peers[k];
                    peer.counts.rejects += 1;
                    debug!(self.logger, "Relay node {}: link datagram refused: {why:?}", peer.conf.id);
                }
                None => debug!(self.logger, "Link datagram from {ip}, which is no relay node's address: dropped"),
            }
            return Vec::new();
        };
        let peer = &mut peers[k];
        let mut out = Vec::new();
        if peer.refused.take().is_some() {
            info!(self.logger, "Relay node {} speaks a relay link protocol this server does too now", peer.conf.name());
        }
        if peer.at != Some(from) {
            debug!(self.logger, "Relay node {}'s link comes from {from}", peer.conf.id);
            peer.at = Some(from);
        }
        if let Some(reply) = received.reply {
            out.push((from, reply));
        }
        match received.change {
            PeerChange::First => info!(
                self.logger,
                "Relay node {} linked (relay link protocol {})",
                peer.conf.name(),
                peer.link.agreed().unwrap_or(link::PROTOCOL)
            ),
            PeerChange::Restarted => {
                info!(self.logger, "Relay node {} restarted: it's sent its table again", peer.conf.name());
                // What it was sent before is gone with it: the snapshot it gets covers it.
                peer.link.forget_pending();
            }
            PeerChange::Same => {}
        }
        if received.skipped > 0 {
            debug!(self.logger, "Relay node {}: {} op(s) skipped", peer.conf.id, received.skipped);
        }
        let mut hello = false;
        for op in received.ops {
            match op {
                Op::Hello { version, ports, public_ip } => hello |= self.hello(peer, &version, &ports, public_ip),
                op if peer.registered => self.report(peer, op),
                _ => {}
            }
        }
        if peer.registered {
            self.plan.nodes().heard(&peer.conf.id, now);
            if !peer.up {
                peer.up = true;
                info!(self.logger, "Relay node {} up", peer.conf.name());
            }
        }
        // It still has a table from before this server restarted, or hasn't heard it yet: it's
        // told first. A hello (a restart of its own, or the link back after a break) gets the
        // table at once.
        let stale = received.peer_epoch != self.epoch;
        let reset = stale && received.peer_epoch != 0;
        let due = peer.synced_at.is_none_or(|at| now.saturating_duration_since(at) >= RESYNC_AFTER);
        if (hello && peer.registered) || (reset && due) {
            out.extend(self.sync(peer, reset, now));
        }
        out
    }

    /// An authentic datagram from a node that speaks no link protocol this server does: it's
    /// down (its players go to this server's own relay), the log says why once, and the node is
    /// told which protocols this server speaks, so its own log says it too.
    fn wrong_protocol(&self, peer: &mut Peer, theirs: (u16, u16), from: SocketAddr, now: Instant) -> Out {
        peer.counts.rejects += 1;
        if peer.refused != Some(theirs) {
            peer.refused = Some(theirs);
            let ours = peer.link.protocols();
            warn!(
                self.logger,
                "Relay node {} speaks relay link protocol {} and this server (release {}) speaks {}: it isn't used, and its players stay on this server's own relay. Update the older of the two",
                peer.conf.name(),
                crate::relay_node::span(theirs.0, theirs.1),
                crate::clients::RELEASE,
                crate::relay_node::span(ours.0, ours.1)
            );
        }
        if peer.registered || peer.up {
            if peer.up {
                peer.flaps += 1;
            }
            peer.registered = false;
            peer.up = false;
            self.plan.nodes().down(&peer.conf.id);
            warn!(self.logger, "Relay node {} down: it can't link", peer.conf.name());
        }
        if peer.notice_at.is_some_and(|at| now.saturating_duration_since(at) < NOTICE_EVERY) {
            return Vec::new();
        }
        peer.notice_at = Some(now);
        vec![(from, peer.link.notice())]
    }

    /// A node's hello: registered if it is what it's configured as.
    fn hello(&self, peer: &mut Peer, version: &str, ranges: &[(u16, u16)], public_ip: IpAddr) -> bool {
        let id = &peer.conf.id;
        let Some(ports) = ports_of(ranges) else {
            warn!(self.logger, "Relay node {id} says it has more ports than a relay may, or some twice: not used");
            peer.registered = false;
            return false;
        };
        if public_ip.to_canonical() != peer.conf.address.to_canonical() {
            warn!(
                self.logger,
                "Relay node {id} says its public address is {public_ip}, not {} as configured: not used", peer.conf.address
            );
            peer.registered = false;
            return false;
        }
        if peer.conf.ports.as_ref().is_some_and(|configured| *configured != ports) {
            warn!(
                self.logger,
                "Relay node {id} has ports {}-{} ({}), not those configured: not used",
                ports[0],
                ports[ports.len() - 1],
                ports.len()
            );
            peer.registered = false;
            return false;
        }
        info!(
            self.logger,
            "Relay node {} says hello: release {version:?}, UDP {}-{} ({} ports) at {}",
            peer.conf.name(),
            ports[0],
            ports[ports.len() - 1],
            ports.len(),
            peer.conf.address
        );
        self.plan.nodes().register(id, peer.conf.address, ports);
        peer.registered = true;
        true
    }

    /// One of a registered node's reports.
    fn report(&self, peer: &mut Peer, op: Op) {
        let id = peer.conf.id.clone();
        match op {
            Op::Activity { ports, totals } => {
                if let Some(totals) = totals {
                    peer.totals = totals;
                }
                let mut nodes = self.plan.nodes();
                if let Some(remote) = nodes.get_mut(&id) {
                    for port in ports {
                        remote.report_idle(port.port, port.gen, Duration::from_millis(port.idle_ms));
                    }
                }
            }
            Op::Relayed { a, b, ports } => {
                // Only between players it was told of: a node can't have others relayed.
                let known = self.plan.nodes().get(&id).is_some_and(|r| r.port_of(a).is_some() && r.port_of(b).is_some());
                if !known {
                    debug!(self.logger, "Relay node {id} relayed {a:#x} and {b:#x}, which it has no ports for here: ignored");
                    return;
                }
                peer.counts.relayed += 1;
                info!(self.logger, "Relay node {id} carries {a:#x}'s game to {b:#x}'s (ports {ports:?})");
                self.plan.needs(&self.logger, a, b, &format!("reached each other through relay node {id}"));
                self.plan.relayed_by(a, b, NodeId::Remote(id));
            }
            Op::Nak { port, gen, why } => {
                peer.counts.naks += 1;
                info!(
                    self.logger,
                    "Relay node {id} kept port {port} for its player in a match ({why:?}): its reassignment {gen} is undone, the port held"
                );
                if let Some(remote) = self.plan.nodes().get_mut(&id) {
                    remote.refused(port, gen);
                }
            }
            Op::Adopted { port, peer_pid, early_ms } => {
                peer.counts.adopted += 1;
                debug!(
                    self.logger,
                    "Relay node {id}: {peer_pid:#x}'s packets to port {port} came {early_ms} ms before its introduction"
                );
            }
            // Its hello is taken above; MM's own ops never come from a node (`link` skips them).
            _ => {}
        }
    }

    /// Sends a node its whole table (when it's registered), after a `Reset` with `reset`.
    fn sync(&self, peer: &mut Peer, reset: bool, now: Instant) -> Out {
        let mut ops = Vec::new();
        if reset {
            ops.push(Op::Reset);
        }
        if peer.registered {
            let owners = {
                let mut nodes = self.plan.nodes();
                nodes.get_mut(&peer.conf.id).map(|remote| {
                    // The table has everything queued for it.
                    remote.needs_snapshot = false;
                    let _ = remote.take_ops();
                    remote.snapshot()
                })
            };
            if let Some(owners) = owners {
                peer.snapshot_id += 1;
                match link::snapshot_ops(peer.snapshot_id, &owners, peer.link.budget()) {
                    Ok(parts) => ops.extend(parts),
                    Err(e) => warn!(self.logger, "Relay node {}'s table couldn't be sent: {e:?}", peer.conf.id),
                }
                peer.snapshot_at = Some(now);
            }
        }
        peer.synced_at = Some(now);
        self.send(peer, ops, now)
    }

    fn send(&self, peer: &mut Peer, ops: Vec<Op>, now: Instant) -> Out {
        let Some(to) = peer.at else { return Vec::new() };
        if ops.is_empty() {
            return Vec::new();
        }
        match peer.link.send(ops, now) {
            Ok(datagrams) => datagrams.into_iter().map(|d| (to, d)).collect(),
            Err(e) => {
                warn!(self.logger, "Relay node {}: ops couldn't be sent ({e:?}); its table goes next", peer.conf.id);
                if let Some(remote) = self.plan.nodes().get_mut(&peer.conf.id) {
                    remote.needs_snapshot = true;
                }
                Vec::new()
            }
        }
    }

    /// What the plan decided for node `id`: sent at once, and resent until acked.
    pub fn push(&self, id: &str, ops: Vec<Op>, now: Instant) -> Out {
        let mut peers = lock(&self.peers);
        let Some(peer) = peers.iter_mut().find(|p| p.conf.id == id) else {
            return Vec::new();
        };
        if peer.at.is_none() {
            return Vec::new();
        }
        self.send(peer, ops, now)
    }

    /// Resends, snapshots, health and the counters, as they fall due.
    pub fn tick(&self, now: Instant) -> Out {
        let mut out = Vec::new();
        let mut peers = lock(&self.peers);
        for peer in peers.iter_mut() {
            let Some(to) = peer.at else { continue };
            let poll = peer.link.poll(now);
            out.extend(poll.resend.into_iter().map(|d| (to, d)));
            let lost = !poll.expired.is_empty();
            if lost {
                peer.counts.expired += poll.expired.len() as u64;
                debug!(self.logger, "Relay node {}: {} push(es) never acked", peer.conf.id, poll.expired.len());
            }
            let (up, needs) = {
                let nodes = self.plan.nodes();
                let remote = nodes.get(&peer.conf.id);
                (
                    peer.registered && nodes.is_up(&peer.conf.id, now),
                    (remote.is_some_and(|r| r.needs_snapshot), remote.map_or(0, plan::Remote::pinned)),
                )
            };
            let (needs_snapshot, pinned) = needs;
            if peer.up && !up {
                peer.up = false;
                peer.flaps += 1;
                warn!(
                    self.logger,
                    "Relay node {} down: silent for {} s; {pinned} pinned player(s) can't be reached at their relay URL there until their games ask again, and new pairs go elsewhere",
                    peer.conf.name(),
                    plan::HEALTHY_FOR.as_secs()
                );
            }
            if !up {
                continue;
            }
            let periodic = peer.snapshot_at.is_none_or(|at| now.saturating_duration_since(at) >= SNAPSHOT_EVERY);
            if lost || needs_snapshot || periodic {
                out.extend(self.sync(peer, false, now));
            }
            if now.saturating_duration_since(peer.status_at) >= STATUS_EVERY {
                self.status(peer, now);
            }
        }
        out
    }

    /// Logs a node's counters, if they moved.
    fn status(&self, peer: &mut Peer, now: Instant) {
        peer.status_at = now;
        let counts = std::mem::take(&mut peer.counts);
        let forwarded = peer.totals.fwd_pkts.saturating_sub(peer.logged_totals.fwd_pkts);
        if counts == Counts::default() && forwarded == 0 {
            return;
        }
        peer.logged_totals = peer.totals;
        let in_use = self.plan.nodes().get(&peer.conf.id).map_or(0, plan::Remote::in_use);
        info!(
            self.logger,
            "Relay node {}: {in_use} port(s) in use; in the last {} min {forwarded} packets forwarded, {} pair(s) relayed, {} early packet(s) adopted, {} reassignment(s) refused, {} push(es) never acked, {} link datagram(s) refused",
            peer.conf.id,
            STATUS_EVERY.as_secs() / 60,
            counts.relayed,
            counts.adopted,
            counts.naks,
            counts.expired,
            counts.rejects
        );
    }

    /// How each node is, for the coordinator's admin: linked and heard lately, and on which link
    /// protocol.
    pub fn health(&self, now: Instant) -> Vec<crate::federation::NodeHealth> {
        let peers = lock(&self.peers);
        let nodes = self.plan.nodes();
        peers
            .iter()
            .map(|peer| {
                let up = peer.registered && nodes.is_up(&peer.conf.id, now);
                crate::federation::NodeHealth {
                    id: peer.conf.id.clone(),
                    up,
                    protocol: if up { peer.link.agreed() } else { None },
                    flaps: peer.flaps,
                }
            })
            .collect()
    }

    /// When [`Core::tick`] next has a resend to make.
    pub fn next_wake(&self) -> Option<Instant> {
        lock(&self.peers).iter().filter_map(|p| p.link.next_wake()).min()
    }

    /// Datagrams to node `id` waiting for its ack.
    #[cfg(test)]
    pub fn pending(&self, id: &str) -> usize {
        lock(&self.peers).iter().find(|p| p.conf.id == id).map_or(0, |p| p.link.pending())
    }

    /// How many snapshots node `id` has been sent.
    #[cfg(test)]
    pub fn snapshots(&self, id: &str) -> u64 {
        lock(&self.peers).iter().find(|p| p.conf.id == id).map_or(0, |p| p.snapshot_id)
    }

    /// Node `id`'s epoch, once heard.
    #[cfg(test)]
    pub fn node_epoch(&self, id: &str) -> Option<u64> {
        lock(&self.peers).iter().find(|p| p.conf.id == id).and_then(|p| p.link.peer_epoch())
    }
}

/// Sends on the link's socket, from any thread.
struct Sender {
    socket: UdpSocket,
    /// Datagrams still to lose on purpose (tests of resends).
    lose: AtomicUsize,
}

impl Sender {
    fn send(&self, out: Out) {
        for (to, datagram) in out {
            if self.lose.load(Ordering::Relaxed) > 0 {
                self.lose.fetch_sub(1, Ordering::Relaxed);
                continue;
            }
            // A UDP send doesn't wait on the other end: at most on a full send buffer, which a
            // few datagrams a second never fill.
            let _ = self.socket.send_to(&datagram, to);
        }
    }
}

/// The link, served until stopped.
pub struct Running {
    pub core: Arc<Core>,
    #[cfg_attr(not(test), allow(dead_code))] // Reached by tests only; the push hook has its own.
    sender: Arc<Sender>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Running {
    /// Stops the link's thread and waits for it (the socket closes with the last user).
    #[cfg_attr(not(test), allow(dead_code))] // The server's link runs as long as the server.
    pub fn stop(mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }

    /// Loses the next `n` datagrams sent, as a bad network would.
    #[cfg(test)]
    pub fn lose(&self, n: usize) {
        self.sender.lose.store(n, Ordering::Relaxed);
    }
}

/// Serves the link on `socket` for `plan`'s nodes, and hands the plan its push hook.
///
/// # Errors
/// The socket couldn't be set up or the thread started.
pub fn start_on(logger: &Logger, plan: &'static Plan, nodes: Vec<NodeConf>, socket: UdpSocket, epoch: u64) -> std::io::Result<Running> {
    socket.set_read_timeout(Some(WAKE_EVERY))?;
    let core = Arc::new(Core::new(plan, nodes, epoch, logger));
    let sender = Arc::new(Sender {
        socket: socket.try_clone()?,
        lose: AtomicUsize::new(0),
    });
    let stop = Arc::new(AtomicBool::new(false));
    {
        let core = Arc::clone(&core);
        let sender = Arc::clone(&sender);
        plan.set_push(move |id, ops| sender.send(core.push(id, ops, Instant::now())));
    }
    let thread = {
        let core = Arc::clone(&core);
        let sender = Arc::clone(&sender);
        let stop = Arc::clone(&stop);
        std::thread::Builder::new().name("relay link".into()).spawn(move || serve(&core, &sender, &socket, &stop))?
    };
    Ok(Running {
        core,
        sender,
        stop,
        thread: Some(thread),
    })
}

fn serve(core: &Core, sender: &Sender, socket: &UdpSocket, stop: &AtomicBool) {
    let mut buf = vec![0u8; link::MAX_DATAGRAM + 1];
    while !stop.load(Ordering::Relaxed) {
        let now = Instant::now();
        sender.send(core.tick(now));
        let wake = core.next_wake().map_or(WAKE_EVERY, |at| at.saturating_duration_since(now));
        let _ = socket.set_read_timeout(Some(wake.clamp(Duration::from_millis(1), WAKE_EVERY)));
        // Timed out, or a node's address saying it couldn't be reached: the timers go on.
        if let Ok((n, from)) = socket.recv_from(&mut buf) {
            sender.send(core.receive(&buf[..n], from, Instant::now()));
        }
    }
}

/// Starts the link from its settings, for the server's plan.
///
/// # Errors
/// What went wrong, for the log.
pub fn start(logger: &Logger, plan: &'static Plan, settings: Settings) -> Result<Running, String> {
    let epoch = crate::relay_node::boot_epoch(&settings.epoch_file)?;
    let socket = UdpSocket::bind(settings.listen).map_err(|e| format!("the relay link's port {} couldn't be opened: {e}", settings.listen))?;
    let names: Vec<String> = settings.nodes.iter().map(NodeConf::name).collect();
    for line in settings.choice.describe() {
        info!(logger, "{line}");
    }
    if settings.choice.by_place() {
        info!(logger, "Players' countries from the registries' statistics: {}", crate::geo::table().source);
    }
    plan.set_choice(settings.choice);
    let running = start_on(logger, plan, settings.nodes, socket, epoch).map_err(|e| format!("the relay link couldn't start: {e}"))?;
    info!(
        logger,
        "Relay link on UDP {} (epoch {}), for relay node(s) {}",
        settings.listen,
        running.core.epoch(),
        names.join(", ")
    );
    Ok(running)
}

#[cfg(test)]
mod tests;
