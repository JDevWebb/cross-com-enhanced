//! The relay link: how the matchmaking server (MM) and a relay-only node talk.
//!
//! MM tells each node whom to forward between (owners, peers and their addresses), and the node
//! reports back what it sees. Both run over one UDP flow that the node opens to MM. This module
//! is the protocol only: the datagram format, its authentication, replay protection, the ops and
//! the ack and resend bookkeeping. It opens no socket and starts no thread; the time is always
//! passed in, so every rule here can be tested by moving a clock by hand.
//!
//! A datagram is:
//!
//! ```text
//! version (1 byte) | JSON envelope | MAC (16 bytes)
//! ```
//!
//! - The envelope: `node` (the node's id), `from` (`"mm"` or `"node"`), `proto` and `proto_min`
//!   (the newest and oldest link protocol the sender speaks, see below), `epoch` (the sender's
//!   boot epoch), `peer_epoch` (the receiver's epoch as the sender last saw it, 0 if unknown),
//!   `seq` (the sender's counter in its epoch, from 1), `ack` and `ack_bits` (what the sender has
//!   received from the other side), and `ops`.
//! - The MAC is HMAC-SHA256 with the link's own 32-byte key, over the version byte and the JSON,
//!   cut to its first 16 bytes. Each node has its own key, so a node that leaks its key can forge
//!   only its own link.
//! - A datagram is at most [`MAX_DATAGRAM`] bytes, so it never needs IP fragmentation. A batch of
//!   ops that doesn't fit in one goes in several ([`Link::send`]); a table too big for one op is
//!   cut in parts ([`snapshot_ops`], [`SnapshotParts`]).
//!
//! Decisions where the design left a choice:
//! - **`ack` is the highest seq received, not the highest contiguous one**, and bit `i` of
//!   `ack_bits` is seq `ack - 1 - i`. A sender gives up on a datagram after [`GIVE_UP`], so a gap
//!   can stay open for ever; a contiguous counter would then stop moving and nothing past its
//!   64 bits could be acked again. The same 64-seq window is also the replay window.
//! - **A resend is a new datagram with a new seq** (and fresh acks), not the old bytes again. An
//!   ack of any seq the ops went out under settles them. The receiver may so apply the same ops
//!   twice, which is safe: ops are upserts and deletes, guarded by the port's `gen`.
//! - **Datagrams whose ops are all `Ping`, or that have no ops, are neither tracked nor acked**,
//!   so acks never ask for acks. Every other datagram is acked at once by an ops-less datagram
//!   ([`Received::reply`]). A duplicate or replayed datagram gets no answer.
//! - **Resends** go when a datagram is 200, 400, 800, 1600 and 3200 ms old ([`RESEND_AT`]);
//!   at 5 s ([`GIVE_UP`]) its ops are handed back as expired, for the next snapshot to cover.
//! - **Acks count only when `peer_epoch` is our own epoch**, so a late ack from before our
//!   restart can't settle the new epoch's datagrams with the same seqs.
//! - **One key for both directions**, so a datagram must also say it comes from the other side
//!   and name this link's node: a captured datagram sent back to its sender is refused.
//! - **Ops are decoded one by one.** An op this build doesn't know, one that breaks a bound, or
//!   one the wrong side sent is skipped and counted ([`Received::skipped`]); the rest of the
//!   datagram still counts. So MM can learn a new op before every node has.
//! - `Hello` carries its ports as ranges (`[first, last]`), as 256 ports listed one by one
//!   don't fit in a datagram; its epoch is the envelope's. A `Snapshot` has an `id`, so the
//!   parts of two snapshots never mix, and one owner's peers may be spread over several parts.
//! - No `sent_at` on the wire yet: nothing here has a wall clock, and the field can be added
//!   later without breaking older readers.
//! - `gen` doesn't wrap: four billion reassignments of one port won't happen.
//!
//! **The link protocol** is a number of its own, apart from the release: it goes up only when
//! what the ops mean changes in a way an older end would get wrong, so MM and its nodes may run
//! different releases. Each end speaks the protocols from [`OLDEST_PROTOCOL`] to [`PROTOCOL`] (the
//! current one and, once there is one, the one before), and says so in every datagram. Two ends
//! link while those ranges meet, whichever end is newer: a node updated before its MM (the
//! rollout's order) is one protocol ahead and still links. Ends whose ranges don't meet refuse
//! each other's datagrams ([`Reject::Protocol`]); MM then uses its own relay for that node's
//! players. An envelope that doesn't say speaks protocol 1.

// Each end of the link uses only its half of this, and some of it only tests reach.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::net::IpAddr;
use std::time::Duration;
use std::time::Instant;

use ring::hmac;
use serde::Deserialize;
use serde::Serialize;

/// The format of everything after the first byte.
pub const VERSION: u8 = 1;
/// The link protocol this build speaks (see the module's notes): raised when what the ops mean
/// changes.
pub const PROTOCOL: u16 = 1;
/// The oldest link protocol this build still speaks: when [`PROTOCOL`] is raised, the one before
/// it, so a node and MM one release apart keep working.
pub const OLDEST_PROTOCOL: u16 = 1;
// The current protocol and at most the one before.
const _: () = assert!(OLDEST_PROTOCOL <= PROTOCOL && PROTOCOL <= OLDEST_PROTOCOL + 1);
/// The largest datagram either side sends or takes: under every path's MTU, with room to spare.
pub const MAX_DATAGRAM: usize = 1200;
/// The bytes of HMAC-SHA256 that are sent.
pub const MAC_LEN: usize = 16;
/// The link key's length.
pub const KEY_LEN: usize = 32;
/// The longest node id.
pub const MAX_NODE_ID: usize = 32;
/// How many seqs below the highest one received are still taken (once each).
pub const WINDOW: u64 = 64;
/// When an unacked datagram is resent, by its age.
pub const RESEND_AT: [Duration; 5] = [
    Duration::from_millis(200),
    Duration::from_millis(400),
    Duration::from_millis(800),
    Duration::from_millis(1600),
    Duration::from_millis(3200),
];
/// When an unacked datagram's ops are given up on.
pub const GIVE_UP: Duration = Duration::from_secs(5);
/// The most datagrams waiting for an ack; past it the oldest are given up on at once.
pub const MAX_PENDING: usize = 4096;
/// The longest hold a `Peer` op may ask for, in seconds.
pub const MAX_HOLD_S: u32 = 3600;
/// The most parts a snapshot may have (256 ports of 32 peers fit in about 400).
pub const MAX_SNAPSHOT_PARTS: u32 = 1024;
/// The most peers one owner has on a port, as the relay keeps.
pub const MAX_PEERS: usize = 32;
/// The longest free text in an op (`Nak`'s reason, `Hello`'s version).
const MAX_TEXT: usize = 64;

/// The smallest datagram: the version, `{}` and the MAC.
const MIN_DATAGRAM: usize = 1 + 2 + MAC_LEN;

/// A boot epoch: the time in milliseconds, but always above the last one used (kept in the data
/// folder by the caller), so it rises even if the clock goes back.
pub fn next_epoch(now_ms: u64, last: u64) -> u64 {
    now_ms.max(last.saturating_add(1))
}

/// Which end of the link.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Side {
    Mm,
    Node,
}

impl Side {
    pub fn other(self) -> Side {
        match self {
            Side::Mm => Side::Node,
            Side::Node => Side::Mm,
        }
    }
}

/// A link's key. It never prints.
pub struct Key(hmac::Key);

impl Key {
    /// The key from its 32 bytes; `None` for any other length.
    pub fn new(bytes: &[u8]) -> Option<Key> {
        (bytes.len() == KEY_LEN).then(|| Key(hmac::Key::new(hmac::HMAC_SHA256, bytes)))
    }

    fn mac(&self, data: &[u8]) -> [u8; MAC_LEN] {
        let tag = hmac::sign(&self.0, data);
        let mut mac = [0; MAC_LEN];
        mac.copy_from_slice(&tag.as_ref()[..MAC_LEN]);
        mac
    }

    /// Whether `mac` is `data`'s, in time that doesn't depend on where they differ.
    fn verify(&self, data: &[u8], mac: &[u8]) -> bool {
        let ours = self.mac(data);
        mac.len() == MAC_LEN && ours.iter().zip(mac).fold(0u8, |d, (a, b)| d | (a ^ b)) == 0
    }
}

/// A port's owner in a snapshot. One owner may come in pieces over several parts, each with
/// some of its peers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapOwner {
    pub port: u16,
    pub gen: u32,
    pub pid: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seen: Option<IpAddr>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub announced: bool,
    #[serde(default)]
    pub peers: Vec<SnapPeer>,
}

/// A peer of a port in a snapshot, with what is left of its hold.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapPeer {
    pub pid: u32,
    pub seen: IpAddr,
    pub hold_left_s: u32,
}

/// The packets a port dropped, by why.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Drops {
    #[serde(default)]
    pub not_yet: u64,
    #[serde(default)]
    pub stranger: u64,
    #[serde(default)]
    pub over_limit: u64,
    #[serde(default)]
    pub no_player: u64,
}

/// One port's activity since the last report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortActivity {
    pub port: u16,
    pub gen: u32,
    pub idle_ms: u64,
    pub fwd_pkts: u64,
    #[serde(default)]
    pub drops: Drops,
}

/// A node's totals since it started.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Totals {
    pub fwd_pkts: u64,
    #[serde(default)]
    pub drops: Drops,
    /// Link datagrams refused (forged, replayed, too old).
    #[serde(default)]
    pub link_rejects: u64,
}

/// What one side tells the other. Ops that change a port carry the port's `gen`: see
/// [`PortGens`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Op {
    // MM to the node.
    /// Forget every owner, peer and tag: MM has restarted.
    Reset,
    /// `pid` now owns `port`.
    Own {
        port: u16,
        gen: u32,
        pid: u32,
        /// Where MM sees the owner, for its own packets to its port.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        seen: Option<IpAddr>,
        #[serde(default)]
        announced: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rvcid: Option<u32>,
    },
    /// `peer_pid`, seen at `seen`, may send to `port` for `hold_s` seconds from receipt.
    Peer {
        port: u16,
        gen: u32,
        peer_pid: u32,
        seen: IpAddr,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rvcid: Option<u32>,
        hold_s: u32,
    },
    /// `port` has no owner any more.
    Release { port: u16, gen: u32 },
    /// `pid` signed out: free its port and drop it as a peer everywhere.
    Gone { pid: u32 },
    /// A hello tag for `pid`.
    Tag { tag: u64, pid: u32, seen: IpAddr },
    /// Part `part` (from 0) of `of` of snapshot `id`, which replaces the node's whole table.
    Snapshot { id: u64, part: u32, of: u32, owners: Vec<SnapOwner> },
    /// Nothing; keeps the flow open. Either side.
    Ping,

    // The node to MM.
    /// The node is up: its build, its ports as `[first, last]` ranges and its public address.
    Hello { version: String, ports: Vec<(u16, u16)>, public_ip: IpAddr },
    /// Activity per port (in as many ops as it takes), and the totals once.
    Activity {
        ports: Vec<PortActivity>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        totals: Option<Totals>,
    },
    /// `a` and `b` reached each other through the node, on these ports.
    Relayed { a: u32, b: u32, ports: Vec<u16> },
    /// The node refused `port`'s reassignment to `gen`.
    Nak { port: u16, gen: u32, why: String },
    /// A pending source became `peer_pid`'s address on `port`, `early_ms` before its `Peer`.
    Adopted { port: u16, peer_pid: u32, early_ms: u32 },
}

fn is_false(b: &bool) -> bool {
    !*b
}

impl Op {
    /// Whether `side` may send this op.
    pub fn sent_by(&self, side: Side) -> bool {
        match self {
            Op::Ping => true,
            Op::Reset | Op::Own { .. } | Op::Peer { .. } | Op::Release { .. } | Op::Gone { .. } | Op::Tag { .. } | Op::Snapshot { .. } => side == Side::Mm,
            Op::Hello { .. } | Op::Activity { .. } | Op::Relayed { .. } | Op::Nak { .. } | Op::Adopted { .. } => side == Side::Node,
        }
    }

    /// Whether the op's fields are in bounds (no port 0, holds and lists of sane size).
    pub fn valid(&self) -> bool {
        match self {
            Op::Reset | Op::Ping | Op::Gone { .. } | Op::Tag { .. } => true,
            Op::Own { port, .. } | Op::Release { port, .. } | Op::Adopted { port, .. } => *port != 0,
            Op::Peer { port, hold_s, .. } => *port != 0 && *hold_s <= MAX_HOLD_S,
            Op::Snapshot { part, of, owners, .. } => (1..=MAX_SNAPSHOT_PARTS).contains(of) && part < of && owners.iter().all(|o| o.port != 0 && o.peers.len() <= MAX_PEERS),
            Op::Hello { version, ports, .. } => version.len() <= MAX_TEXT && !ports.is_empty() && ports.iter().all(|&(a, b)| a != 0 && a <= b),
            Op::Activity { ports, .. } => ports.iter().all(|p| p.port != 0),
            Op::Relayed { ports, .. } => ports.len() <= 2 && ports.iter().all(|&p| p != 0),
            Op::Nak { port, why, .. } => *port != 0 && why.len() <= MAX_TEXT,
        }
    }
}

/// Why a datagram was refused. Nothing in it moved the link's state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reject {
    TooShort,
    TooLong,
    Version(u8),
    BadMac,
    /// Authentic, but not an envelope we can read.
    Malformed,
    WrongNode,
    /// Our own datagram sent back to us.
    WrongDirection,
    /// Epoch 0 or seq 0.
    Zero,
    /// From before the other side's last restart.
    OldEpoch,
    /// Authentic, but in link protocols (`oldest` to `newest`) none of which this end speaks.
    Protocol {
        oldest: u16,
        newest: u16,
    },
    Duplicate,
    /// Older than the replay window.
    TooOld,
}

/// Why ops couldn't be sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendError {
    /// One op alone is bigger than a datagram can carry.
    OpTooLarge,
    /// A snapshot would need more than [`MAX_SNAPSHOT_PARTS`] parts.
    TooManyParts,
}

#[derive(Serialize)]
struct WireOut<'a> {
    node: &'a str,
    from: Side,
    proto: u16,
    proto_min: u16,
    epoch: u64,
    peer_epoch: u64,
    seq: u64,
    ack: u64,
    ack_bits: u64,
    ops: &'a [Op],
}

#[derive(Deserialize)]
struct WireIn {
    node: String,
    from: Side,
    /// A sender that doesn't say speaks protocol 1 only.
    #[serde(default = "first_protocol")]
    proto: u16,
    #[serde(default = "first_protocol")]
    proto_min: u16,
    epoch: u64,
    peer_epoch: u64,
    seq: u64,
    ack: u64,
    ack_bits: u64,
    ops: Vec<serde_json::Value>,
}

fn first_protocol() -> u16 {
    1
}

fn seal(key: &Key, wire: &WireOut) -> Vec<u8> {
    let mut out = vec![VERSION];
    // Serialising plain fields to a Vec can't fail.
    serde_json::to_writer(&mut out, wire).expect("an envelope serialises");
    let mac = key.mac(&out);
    out.extend_from_slice(&mac);
    out
}

/// Checks a datagram's size, version and MAC, then reads its envelope. Nothing else.
fn open(key: &Key, datagram: &[u8]) -> Result<WireIn, Reject> {
    if datagram.len() < MIN_DATAGRAM {
        return Err(Reject::TooShort);
    }
    if datagram.len() > MAX_DATAGRAM {
        return Err(Reject::TooLong);
    }
    if datagram[0] != VERSION {
        return Err(Reject::Version(datagram[0]));
    }
    let (body, mac) = datagram.split_at(datagram.len() - MAC_LEN);
    if !key.verify(body, mac) {
        return Err(Reject::BadMac);
    }
    let wire: WireIn = serde_json::from_slice(&body[1..]).map_err(|_| Reject::Malformed)?;
    if wire.node.len() > MAX_NODE_ID {
        return Err(Reject::Malformed);
    }
    Ok(wire)
}

fn encoded_len(op: &Op) -> usize {
    serde_json::to_vec(op).map_or(usize::MAX, |v| v.len())
}

/// The bytes left for ops in a datagram of the link to `node`: what an envelope with the
/// longest numbers and no ops leaves, less the brackets' share already in it.
pub fn op_budget(node: &str) -> usize {
    let header = WireOut {
        node,
        from: Side::Node,
        proto: u16::MAX,
        proto_min: u16::MAX,
        epoch: u64::MAX,
        peer_epoch: u64::MAX,
        seq: u64::MAX,
        ack: u64::MAX,
        ack_bits: u64::MAX,
        ops: &[],
    };
    let len = serde_json::to_vec(&header).map_or(usize::MAX, |v| v.len());
    MAX_DATAGRAM.saturating_sub(1 + MAC_LEN + len)
}

/// Splits ops into batches that each fit one datagram (`budget` from [`op_budget`]), in order.
fn split(ops: Vec<Op>, budget: usize) -> Result<Vec<Vec<Op>>, SendError> {
    let mut batches = Vec::new();
    let mut batch = Vec::new();
    let mut used = 0;
    for op in ops {
        let len = encoded_len(&op);
        if len > budget {
            return Err(SendError::OpTooLarge);
        }
        // Each op after the first also takes a comma.
        if !batch.is_empty() && used + 1 + len > budget {
            batches.push(std::mem::take(&mut batch));
            used = 0;
        }
        used += len + usize::from(!batch.is_empty());
        batch.push(op);
    }
    if !batch.is_empty() {
        batches.push(batch);
    }
    Ok(batches)
}

/// A table as `Snapshot` ops, each small enough for a datagram (`budget` from [`op_budget`]).
/// An empty table is one empty part, so the node still clears its own.
pub fn snapshot_ops(id: u64, owners: &[SnapOwner], budget: usize) -> Result<Vec<Op>, SendError> {
    let fits = |owners: &[SnapOwner]| {
        // Measured with the widest part numbers, so the real ones fit too.
        let op = Op::Snapshot {
            id,
            part: MAX_SNAPSHOT_PARTS,
            of: MAX_SNAPSHOT_PARTS,
            owners: owners.to_vec(),
        };
        encoded_len(&op) <= budget
    };
    let mut parts: Vec<Vec<SnapOwner>> = vec![Vec::new()];
    for owner in owners {
        let mut next = 0;
        loop {
            let part = parts.last_mut().expect("there is always a part");
            part.push(SnapOwner {
                peers: Vec::new(),
                ..owner.clone()
            });
            if !fits(part) {
                part.pop();
                if part.is_empty() {
                    return Err(SendError::OpTooLarge);
                }
                parts.push(Vec::new());
                continue;
            }
            while next < owner.peers.len() {
                let piece = part.last_mut().expect("just pushed");
                piece.peers.push(owner.peers[next].clone());
                if fits(part) {
                    next += 1;
                } else {
                    part.last_mut().expect("just pushed").peers.pop();
                    break;
                }
            }
            if next == owner.peers.len() {
                break;
            }
            // The part is full. A piece with no peers says nothing the next one won't.
            if part.last().is_some_and(|p| p.peers.is_empty()) {
                part.pop();
                if part.is_empty() {
                    return Err(SendError::OpTooLarge);
                }
            }
            parts.push(Vec::new());
        }
    }
    let of = u32::try_from(parts.len()).map_err(|_| SendError::TooManyParts)?;
    if of > MAX_SNAPSHOT_PARTS {
        return Err(SendError::TooManyParts);
    }
    Ok(parts
        .into_iter()
        .enumerate()
        .map(|(part, owners)| Op::Snapshot {
            id,
            part: part as u32,
            of,
            owners,
        })
        .collect())
}

/// Gathers a snapshot's parts, which may come in any order, mixed with an older snapshot's.
/// Clear it when MM's epoch changes: snapshot ids count per MM epoch.
#[derive(Debug, Default)]
pub struct SnapshotParts {
    id: Option<u64>,
    of: u32,
    parts: BTreeMap<u32, Vec<SnapOwner>>,
    done: bool,
}

impl SnapshotParts {
    /// Takes one part; once a snapshot has every part, its whole table, with an owner's pieces
    /// joined. Parts of an older snapshot than the newest seen, or that disagree on `of`, are
    /// ignored, as are repeats after a snapshot is complete.
    pub fn add(&mut self, id: u64, part: u32, of: u32, owners: Vec<SnapOwner>) -> Option<Vec<SnapOwner>> {
        if !(1..=MAX_SNAPSHOT_PARTS).contains(&of) || part >= of {
            return None;
        }
        if let Some(current) = self.id {
            if id < current || (id == current && (self.done || of != self.of)) {
                return None;
            }
        }
        if self.id != Some(id) {
            self.id = Some(id);
            self.of = of;
            self.parts.clear();
            self.done = false;
        }
        self.parts.insert(part, owners);
        if self.parts.len() < self.of as usize {
            return None;
        }
        self.done = true;
        let mut table: Vec<SnapOwner> = Vec::new();
        let mut at: HashMap<u16, usize> = HashMap::new();
        for owner in std::mem::take(&mut self.parts).into_values().flatten() {
            match at.get(&owner.port) {
                Some(&i) if table[i].gen == owner.gen && table[i].pid == owner.pid => {
                    table[i].peers.extend(owner.peers);
                }
                // A port can be in a snapshot once: keep its newest owner.
                Some(&i) if owner.gen > table[i].gen => table[i] = owner,
                Some(_) => {}
                None => {
                    at.insert(owner.port, table.len());
                    table.push(owner);
                }
            }
        }
        Some(table)
    }

    pub fn clear(&mut self) {
        *self = SnapshotParts::default();
    }
}

/// What a port's `gen` says of an op for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Admit {
    /// From before the port's current owner: ignore it.
    Stale,
    /// For the current owner.
    Current,
    /// The port was reassigned since; the gen is now current.
    Newer,
}

/// Each port's generation: MM raises it on every reassignment of the port, and the node ignores
/// any op with a lower one. So an op that arrives late (an `Own` from before a reclaim, a `Peer`
/// of the old owner) can't undo what came after it, and nobody has to wait for gaps.
#[derive(Debug, Default)]
pub struct PortGens {
    gens: HashMap<u16, u32>,
}

impl PortGens {
    /// The node's check of an op for `port` at `gen`, which raises the port's gen if newer.
    pub fn admit(&mut self, port: u16, gen: u32) -> Admit {
        match self.gens.get(&port) {
            Some(&now) if gen < now => Admit::Stale,
            Some(&now) if gen == now => Admit::Current,
            _ => {
                self.gens.insert(port, gen);
                Admit::Newer
            }
        }
    }

    /// MM's next gen for `port`, on reassigning it.
    pub fn bump(&mut self, port: u16) -> u32 {
        let gen = self.gens.entry(port).or_insert(0);
        *gen = gen.saturating_add(1);
        *gen
    }

    pub fn current(&self, port: u16) -> Option<u32> {
        self.gens.get(&port).copied()
    }

    /// Sets a port's gen outright, from a snapshot.
    pub fn set(&mut self, port: u16, gen: u32) {
        self.gens.insert(port, gen);
    }

    /// Forgets every port, on `Reset`.
    pub fn clear(&mut self) {
        self.gens.clear();
    }
}

/// The seqs received in one epoch: the highest, and a bit for each of the [`WINDOW`] below it
/// (bit `i` is seq `top - 1 - i`). It is both the replay window and what acks say.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Window {
    top: u64,
    bits: u64,
}

impl Window {
    fn check(&self, seq: u64) -> Result<(), Reject> {
        if seq == 0 {
            return Err(Reject::Zero);
        }
        if seq > self.top {
            return Ok(());
        }
        if seq == self.top {
            return Err(Reject::Duplicate);
        }
        let back = self.top - seq;
        if back > WINDOW {
            return Err(Reject::TooOld);
        }
        if self.bits & (1 << (back - 1)) != 0 {
            return Err(Reject::Duplicate);
        }
        Ok(())
    }

    fn mark(&mut self, seq: u64) {
        if seq > self.top {
            let shift = seq - self.top;
            let mut bits = if shift >= 64 { 0 } else { self.bits << shift };
            if self.top != 0 && shift <= 64 {
                bits |= 1 << (shift - 1);
            }
            self.bits = bits;
            self.top = seq;
        } else if seq < self.top {
            self.bits |= 1 << (self.top - seq - 1);
        }
    }

    /// Whether `ack` and `ack_bits` say `seq` arrived.
    fn acks(ack: u64, ack_bits: u64, seq: u64) -> bool {
        seq == ack || (seq < ack && ack - seq <= WINDOW && ack_bits & (1 << (ack - seq - 1)) != 0)
    }
}

/// What the other side is to us.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerChange {
    /// Its first datagram since we started.
    First,
    /// It has restarted: a new epoch (MM sends a snapshot; the node expects a reset).
    Restarted,
    Same,
}

/// An accepted datagram.
#[derive(Debug)]
pub struct Received {
    /// Its ops that were readable, in bounds and the sender's to send, in order.
    pub ops: Vec<Op>,
    /// Ops that weren't.
    pub skipped: usize,
    pub change: PeerChange,
    /// Our epoch as the sender last saw it (0 if it has heard none): another than ours means it
    /// hasn't heard from us since we restarted.
    pub peer_epoch: u64,
    /// The ack to send back at once, if the datagram wants one.
    pub reply: Option<Vec<u8>>,
}

/// What the timer has to do.
#[derive(Debug, Default)]
pub struct Poll {
    /// Datagrams to send again.
    pub resend: Vec<Vec<u8>>,
    /// Ops given up on: never acked within [`GIVE_UP`], or pushed out by [`MAX_PENDING`].
    pub expired: Vec<Vec<Op>>,
}

#[derive(Debug)]
struct Pending {
    ops: Vec<Op>,
    /// Every seq the ops went out under.
    seqs: Vec<u64>,
    first: Instant,
    /// How many resends so far.
    resends: usize,
}

impl Pending {
    fn due(&self) -> Instant {
        self.first + RESEND_AT.get(self.resends).copied().unwrap_or(GIVE_UP)
    }
}

/// One end of one link: the state of both directions with the other end. Feed it every
/// datagram from the other end ([`Link::receive`]), send what [`Link::send`] returns, and call
/// [`Link::poll`] by [`Link::next_wake`].
pub struct Link {
    key: Key,
    node: String,
    side: Side,
    epoch: u64,
    next_seq: u64,
    /// The other side's epoch and what we've received in it.
    peer: Option<(u64, Window)>,
    pending: Vec<Pending>,
    overflow: Vec<Vec<Op>>,
    /// When the oldest of `overflow` was pushed out.
    overflow_at: Option<Instant>,
    budget: usize,
    /// The link protocols this end speaks, oldest and newest.
    protocols: (u16, u16),
    /// The newest protocol both ends speak, once the other end has been heard.
    agreed: Option<u16>,
}

impl Link {
    /// This end (`side`) of the link with `node`, started at `epoch` (from [`next_epoch`]).
    pub fn new(key: Key, node: &str, side: Side, epoch: u64) -> Link {
        Link {
            key,
            node: node.to_owned(),
            side,
            epoch,
            next_seq: 1,
            peer: None,
            pending: Vec::new(),
            overflow: Vec::new(),
            overflow_at: None,
            budget: op_budget(node),
            protocols: (OLDEST_PROTOCOL, PROTOCOL),
            agreed: None,
        }
    }

    /// The same end, speaking link protocols `oldest` to `newest` instead of this build's (an
    /// end of another release, in tests).
    #[must_use]
    pub fn with_protocols(mut self, oldest: u16, newest: u16) -> Link {
        self.protocols = (oldest, newest.max(oldest));
        self
    }

    /// The link protocols this end speaks, oldest and newest.
    pub fn protocols(&self) -> (u16, u16) {
        self.protocols
    }

    /// The newest link protocol both ends speak, once the other end has been heard.
    pub fn agreed(&self) -> Option<u16> {
        self.agreed
    }

    /// A datagram with no ops, which tells the other end the protocols this one speaks: the
    /// answer to a datagram refused for its protocol, so both ends say why they don't link. It
    /// asks for no ack and changes nothing.
    pub fn notice(&mut self) -> Vec<u8> {
        self.seal(&[]).1
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    /// The other side's epoch, once it has been heard.
    pub fn peer_epoch(&self) -> Option<u64> {
        self.peer.map(|(epoch, _)| epoch)
    }

    /// Datagrams waiting for an ack.
    pub fn pending(&self) -> usize {
        self.pending.len()
    }

    /// The bytes an op may take in this link's datagrams (for [`snapshot_ops`]).
    pub fn budget(&self) -> usize {
        self.budget
    }

    fn seal(&mut self, ops: &[Op]) -> (u64, Vec<u8>) {
        let seq = self.next_seq;
        self.next_seq += 1;
        let (peer_epoch, window) = self.peer.unwrap_or_default();
        let datagram = seal(
            &self.key,
            &WireOut {
                node: &self.node,
                from: self.side,
                proto: self.protocols.1,
                proto_min: self.protocols.0,
                epoch: self.epoch,
                peer_epoch,
                seq,
                ack: window.top,
                ack_bits: window.bits,
                ops,
            },
        );
        debug_assert!(datagram.len() <= MAX_DATAGRAM);
        (seq, datagram)
    }

    /// Ops as datagrams to send now, resent until acked. Nothing is sent, nor any state
    /// changed, if one op is too large.
    pub fn send(&mut self, ops: Vec<Op>, now: Instant) -> Result<Vec<Vec<u8>>, SendError> {
        let batches = split(ops, self.budget)?;
        let mut out = Vec::with_capacity(batches.len());
        for ops in batches {
            let (seq, datagram) = self.seal(&ops);
            out.push(datagram);
            if ops.iter().all(|op| *op == Op::Ping) {
                continue;
            }
            if self.pending.len() >= MAX_PENDING {
                let oldest = self.pending.remove(0);
                self.overflow.push(oldest.ops);
                self.overflow_at.get_or_insert(now);
            }
            self.pending.push(Pending {
                ops,
                seqs: vec![seq],
                first: now,
                resends: 0,
            });
        }
        Ok(out)
    }

    /// Ops as datagrams sent once, never resent (a periodic report the next one replaces).
    pub fn send_once(&mut self, ops: Vec<Op>) -> Result<Vec<Vec<u8>>, SendError> {
        Ok(split(ops, self.budget)?.into_iter().map(|ops| self.seal(&ops).1).collect())
    }

    /// Takes a datagram from the other end. It changes the link's state only if accepted.
    pub fn receive(&mut self, datagram: &[u8]) -> Result<Received, Reject> {
        let wire = open(&self.key, datagram)?;
        if wire.from != self.side.other() {
            return Err(Reject::WrongDirection);
        }
        if wire.node != self.node {
            return Err(Reject::WrongNode);
        }
        // Authentic and for this link: refused only if no protocol is spoken at both ends.
        let (oldest, newest) = (wire.proto_min.min(wire.proto), wire.proto);
        if newest < self.protocols.0 || oldest > self.protocols.1 {
            return Err(Reject::Protocol { oldest, newest });
        }
        if wire.epoch == 0 {
            return Err(Reject::Zero);
        }
        let (change, mut window) = match self.peer {
            None => (PeerChange::First, Window::default()),
            Some((epoch, _)) if wire.epoch < epoch => return Err(Reject::OldEpoch),
            Some((epoch, _)) if wire.epoch > epoch => (PeerChange::Restarted, Window::default()),
            Some((_, window)) => (PeerChange::Same, window),
        };
        window.check(wire.seq)?;
        window.mark(wire.seq);
        self.peer = Some((wire.epoch, window));
        self.agreed = Some(newest.min(self.protocols.1));

        if wire.peer_epoch == self.epoch {
            self.pending.retain(|p| !p.seqs.iter().any(|&seq| Window::acks(wire.ack, wire.ack_bits, seq)));
        }

        let sender = self.side.other();
        let mut ops = Vec::with_capacity(wire.ops.len());
        let mut skipped = 0;
        for value in wire.ops {
            match serde_json::from_value::<Op>(value) {
                Ok(op) if op.valid() && op.sent_by(sender) => ops.push(op),
                _ => skipped += 1,
            }
        }
        let pings = ops.iter().filter(|op| **op == Op::Ping).count();
        let reply = (ops.len() + skipped > pings).then(|| self.seal(&[]).1);
        Ok(Received {
            ops,
            skipped,
            change,
            peer_epoch: wire.peer_epoch,
            reply,
        })
    }

    /// Forgets every datagram waiting for an ack, without giving its ops back: the other side
    /// restarted, and what it's sent next (a snapshot) covers them.
    pub fn forget_pending(&mut self) {
        self.pending.clear();
        self.overflow.clear();
        self.overflow_at = None;
    }

    /// Resends what is due and gives up on what is too old.
    pub fn poll(&mut self, now: Instant) -> Poll {
        let mut poll = Poll {
            resend: Vec::new(),
            expired: std::mem::take(&mut self.overflow),
        };
        self.overflow_at = None;
        let mut pending = std::mem::take(&mut self.pending);
        pending.retain_mut(|p| {
            let age = now.saturating_duration_since(p.first);
            if age >= GIVE_UP {
                poll.expired.push(std::mem::take(&mut p.ops));
                return false;
            }
            if p.resends < RESEND_AT.len() && age >= RESEND_AT[p.resends] {
                let (seq, datagram) = self.seal(&p.ops);
                poll.resend.push(datagram);
                p.seqs.push(seq);
                // A late poll sends once, not once per deadline it missed.
                p.resends = RESEND_AT.iter().filter(|&&at| age >= at).count();
            }
            true
        });
        self.pending = pending;
        poll
    }

    /// When [`Link::poll`] next has something to do.
    pub fn next_wake(&self) -> Option<Instant> {
        self.pending.iter().map(Pending::due).chain(self.overflow_at).min()
    }
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;
    use std::net::Ipv6Addr;

    use super::*;

    const NODE: &str = "sg1";

    fn key(byte: u8) -> Key {
        Key::new(&[byte; KEY_LEN]).unwrap()
    }

    /// MM and a node, both started.
    fn pair() -> (Link, Link) {
        (Link::new(key(7), NODE, Side::Mm, 1_000), Link::new(key(7), NODE, Side::Node, 2_000))
    }

    fn peer(port: u16, gen: u32, peer_pid: u32) -> Op {
        Op::Peer {
            port,
            gen,
            peer_pid,
            seen: IpAddr::V4(Ipv4Addr::new(203, 0, 113, (peer_pid % 250) as u8)),
            rvcid: Some(0xDEAD_0000 + peer_pid),
            hold_s: 600,
        }
    }

    /// A datagram made by hand, sealed with `key`.
    fn forge(key: &Key, json: &[u8]) -> Vec<u8> {
        let mut out = vec![VERSION];
        out.extend_from_slice(json);
        let mac = key.mac(&out);
        out.extend_from_slice(&mac);
        out
    }

    /// A tiny deterministic generator, so the fuzz cases repeat.
    struct Lcg(u64);

    impl Lcg {
        fn roll(&mut self) -> u64 {
            self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            self.0 >> 33
        }
    }

    #[test]
    fn epochs_always_rise() {
        assert_eq!(next_epoch(5_000, 0), 5_000);
        assert_eq!(next_epoch(5_000, 5_000), 5_001);
        assert_eq!(next_epoch(4_000, 5_000), 5_001);
        assert_eq!(next_epoch(0, u64::MAX), u64::MAX);
    }

    #[test]
    fn keys_are_32_bytes() {
        assert!(Key::new(&[0; 31]).is_none());
        assert!(Key::new(&[0; 33]).is_none());
        assert!(Key::new(&[0; 32]).is_some());
    }

    #[test]
    fn ops_go_through() {
        let (mut mm, mut node) = pair();
        let now = Instant::now();
        let ops = vec![
            Op::Reset,
            Op::Own {
                port: 21032,
                gen: 1,
                pid: 42,
                seen: Some(IpAddr::V6(Ipv6Addr::LOCALHOST)),
                announced: true,
                rvcid: None,
            },
            peer(21032, 1, 43),
            Op::Release { port: 21033, gen: 4 },
            Op::Gone { pid: 9 },
            Op::Tag {
                tag: u64::MAX,
                pid: 1,
                seen: IpAddr::V4(Ipv4Addr::LOCALHOST),
            },
        ];
        let out = mm.send(ops.clone(), now).unwrap();
        assert_eq!(out.len(), 1);
        let got = node.receive(&out[0]).unwrap();
        assert_eq!(got.ops, ops);
        assert_eq!(got.skipped, 0);
        assert_eq!(got.change, PeerChange::First);
        assert_eq!(node.peer_epoch(), Some(1_000));

        // The node's ack settles MM's datagram.
        assert_eq!(mm.pending(), 1);
        let ack = mm.receive(&got.reply.unwrap()).unwrap();
        assert!(ack.ops.is_empty() && ack.reply.is_none());
        assert_eq!(mm.pending(), 0);

        let report = vec![
            Op::Hello {
                version: "0.1.12".into(),
                ports: vec![(21032, 21047)],
                public_ip: IpAddr::V4(Ipv4Addr::new(198, 51, 100, 1)),
            },
            Op::Activity {
                ports: vec![PortActivity {
                    port: 21032,
                    gen: 1,
                    idle_ms: 10,
                    fwd_pkts: 100,
                    drops: Drops { stranger: 1, ..Drops::default() },
                }],
                totals: Some(Totals::default()),
            },
            Op::Relayed {
                a: 42,
                b: 43,
                ports: vec![21032, 21033],
            },
            Op::Nak {
                port: 21032,
                gen: 2,
                why: "active".into(),
            },
            Op::Adopted {
                port: 21032,
                peer_pid: 43,
                early_ms: 12,
            },
        ];
        let out = node.send(report.clone(), now).unwrap();
        assert_eq!(mm.receive(&out[0]).unwrap().ops, report);
    }

    #[test]
    fn a_tampered_datagram_is_refused() {
        let (mut mm, mut node) = pair();
        let datagram = mm.send(vec![peer(21032, 1, 5)], Instant::now()).unwrap().remove(0);
        for i in 0..datagram.len() {
            for bit in [0x01, 0x80] {
                let mut bad = datagram.clone();
                bad[i] ^= bit;
                let want = if i == 0 { Reject::Version(VERSION ^ bit) } else { Reject::BadMac };
                assert_eq!(node.receive(&bad).unwrap_err(), want, "byte {i}");
            }
        }
        // None of that moved the node: the real one is still its first.
        assert_eq!(node.peer_epoch(), None);
        assert_eq!(node.receive(&datagram).unwrap().change, PeerChange::First);
    }

    #[test]
    fn a_wrong_key_is_refused() {
        let mut mm = Link::new(key(1), NODE, Side::Mm, 1_000);
        let mut node = Link::new(key(2), NODE, Side::Node, 2_000);
        let datagram = mm.send(vec![Op::Reset], Instant::now()).unwrap().remove(0);
        assert_eq!(node.receive(&datagram).unwrap_err(), Reject::BadMac);
    }

    /// MM and a node of other releases: MM speaking `mm` (oldest, newest), the node `node`.
    fn releases(mm: (u16, u16), node: (u16, u16)) -> (Link, Link) {
        let (m, n) = pair();
        (m.with_protocols(mm.0, mm.1), n.with_protocols(node.0, node.1))
    }

    #[test]
    fn ends_one_protocol_apart_link_either_way_round() {
        let now = Instant::now();
        // A node updated first (protocol 3, still speaking 2) and MM a release behind (2, and
        // 1); then the other way round; then the same.
        for (mm_speaks, node_speaks) in [((1, 2), (2, 3)), ((2, 3), (1, 2)), ((2, 3), (2, 3))] {
            let (mut mm, mut node) = releases(mm_speaks, node_speaks);
            let hello = node.send(vec![Op::Ping, Op::Gone { pid: 1 }], now).unwrap().remove(0);
            let got = mm.receive(&hello).unwrap_or_else(|e| panic!("{mm_speaks:?} took {node_speaks:?}: {e:?}"));
            let ack = node.receive(&got.reply.unwrap()).unwrap();
            assert!(ack.ops.is_empty());
            assert_eq!(node.pending(), 0, "acked");
            let push = mm.send(vec![Op::Reset], now).unwrap().remove(0);
            assert_eq!(node.receive(&push).unwrap().ops, vec![Op::Reset]);
            let agreed = mm_speaks.1.min(node_speaks.1);
            assert_eq!((mm.agreed(), node.agreed()), (Some(agreed), Some(agreed)), "the newer both speak");
        }
        // This build speaks its own.
        let (mm, _) = pair();
        assert_eq!(mm.protocols(), (OLDEST_PROTOCOL, PROTOCOL));
    }

    #[test]
    fn ends_with_no_protocol_in_common_refuse_each_other_and_say_why() {
        let now = Instant::now();
        let (mut mm, mut node) = releases((1, 2), (3, 4));
        let hello = node.send(vec![Op::Gone { pid: 1 }], now).unwrap().remove(0);
        assert_eq!(mm.receive(&hello).unwrap_err(), Reject::Protocol { oldest: 3, newest: 4 });
        assert_eq!((mm.peer_epoch(), mm.agreed()), (None, None), "nothing moved");
        // MM's notice tells the node why, and asks for nothing.
        let notice = mm.notice();
        assert_eq!(node.receive(&notice).unwrap_err(), Reject::Protocol { oldest: 1, newest: 2 });
        assert_eq!(node.peer_epoch(), None);
        // A forged one gets no further than its MAC.
        let mut forger = Link::new(key(9), NODE, Side::Node, 5).with_protocols(9, 9);
        let forged = forger.send(vec![Op::Ping], now).unwrap().remove(0);
        assert_eq!(mm.receive(&forged).unwrap_err(), Reject::BadMac);
        // Once the node speaks one MM does (it was updated), it links.
        let mut node = Link::new(key(7), NODE, Side::Node, 3_000).with_protocols(2, 3);
        let hello = node.send(vec![Op::Gone { pid: 1 }], now).unwrap().remove(0);
        assert_eq!(mm.receive(&hello).unwrap().change, PeerChange::First);
    }

    #[test]
    fn an_envelope_that_names_no_protocol_speaks_the_first() {
        let k = key(7);
        let json = br#"{"node":"sg1","from":"mm","epoch":5,"peer_epoch":0,"seq":1,"ack":0,"ack_bits":0,"ops":[{"op":"reset"}]}"#;
        let (_, mut node) = pair();
        assert_eq!(node.receive(&forge(&k, json)).unwrap().ops, vec![Op::Reset]);
        assert_eq!(node.agreed(), Some(1));
        let (_, newer) = pair();
        let mut newer = newer.with_protocols(2, 3);
        assert_eq!(newer.receive(&forge(&k, json)).unwrap_err(), Reject::Protocol { oldest: 1, newest: 1 });
    }

    #[test]
    fn a_datagram_sent_back_or_to_another_node_is_refused() {
        let (mut mm, _) = pair();
        let datagram = mm.send(vec![Op::Reset], Instant::now()).unwrap().remove(0);
        // MM's own datagram, reflected to MM.
        assert_eq!(mm.receive(&datagram).unwrap_err(), Reject::WrongDirection);
        // Another node's link that happens to share the key.
        let mut other = Link::new(key(7), "na1", Side::Node, 3_000);
        assert_eq!(other.receive(&datagram).unwrap_err(), Reject::WrongNode);
    }

    #[test]
    fn a_replay_is_refused() {
        let (mut mm, mut node) = pair();
        let now = Instant::now();
        let first = mm.send(vec![Op::Reset], now).unwrap().remove(0);
        let second = mm.send(vec![Op::Gone { pid: 1 }], now).unwrap().remove(0);
        node.receive(&first).unwrap();
        assert_eq!(node.receive(&first).unwrap_err(), Reject::Duplicate);
        node.receive(&second).unwrap();
        assert_eq!(node.receive(&second).unwrap_err(), Reject::Duplicate);
        assert_eq!(node.receive(&first).unwrap_err(), Reject::Duplicate);
    }

    #[test]
    fn late_datagrams_are_taken_once_within_the_window() {
        let (mut mm, mut node) = pair();
        let now = Instant::now();
        let datagrams: Vec<_> = (0..100).map(|pid| mm.send(vec![Op::Gone { pid }], now).unwrap().remove(0)).collect();
        // Seq 100 first, then 99 back to 36 (within 64 of 100), then the rest are too old.
        node.receive(&datagrams[99]).unwrap();
        for (i, datagram) in datagrams.iter().enumerate().take(99).rev() {
            let seq = i as u64 + 1;
            if 100 - seq <= WINDOW {
                node.receive(datagram).unwrap();
                assert_eq!(node.receive(datagram).unwrap_err(), Reject::Duplicate);
            } else {
                assert_eq!(node.receive(datagram).unwrap_err(), Reject::TooOld, "seq {seq}");
            }
        }
    }

    #[test]
    fn window_edges() {
        let mut w = Window::default();
        assert_eq!(w.check(0), Err(Reject::Zero));
        w.mark(1);
        w.mark(65);
        // Seq 1 is exactly 64 back: still in the window, and marked.
        assert_eq!(w.check(1), Err(Reject::Duplicate));
        assert_eq!(w.check(2), Ok(()));
        w.mark(66);
        assert_eq!(w.check(1), Err(Reject::TooOld));
        assert_eq!(w.check(2), Ok(()));
        // A jump of more than the window forgets everything below.
        w.mark(1_000);
        assert_eq!(w.bits, 0);
        assert_eq!(w.check(999), Ok(()));
        assert_eq!(w.check(935), Err(Reject::TooOld));
        assert!(Window::acks(1_000, 0, 1_000));
        assert!(!Window::acks(1_000, 0, 999));
        assert!(Window::acks(10, 0b101, 9) && !Window::acks(10, 0b101, 8) && Window::acks(10, 0b101, 7));
        assert!(!Window::acks(10, u64::MAX, 11));
    }

    #[test]
    fn an_old_epoch_is_refused_and_a_new_one_starts_again() {
        let now = Instant::now();
        let mut node = Link::new(key(7), NODE, Side::Node, 2_000);
        let mut mm_old = Link::new(key(7), NODE, Side::Mm, 1_000);
        let old = mm_old.send(vec![Op::Gone { pid: 1 }], now).unwrap().remove(0);
        let mut mm = Link::new(key(7), NODE, Side::Mm, 1_001);
        let new = mm.send(vec![Op::Reset], now).unwrap().remove(0);
        // Unknown before, so the first epoch heard is taken.
        assert_eq!(node.receive(&old).unwrap().change, PeerChange::First);
        // MM restarted: same seq 1, new epoch.
        assert_eq!(node.receive(&new).unwrap().change, PeerChange::Restarted);
        assert_eq!(node.peer_epoch(), Some(1_001));
        // The old MM's datagrams no longer count, even new ones.
        let older = mm_old.send(vec![Op::Gone { pid: 2 }], now).unwrap().remove(0);
        assert_eq!(node.receive(&older).unwrap_err(), Reject::OldEpoch);
        assert_eq!(node.receive(&old).unwrap_err(), Reject::OldEpoch);
        // Epoch 0 is never valid.
        let mut zero = Link::new(key(7), NODE, Side::Mm, 0);
        let datagram = zero.send(vec![Op::Reset], now).unwrap().remove(0);
        assert_eq!(node.receive(&datagram).unwrap_err(), Reject::Zero);
    }

    #[test]
    fn acks_from_before_a_restart_settle_nothing() {
        let now = Instant::now();
        let mut node = Link::new(key(7), NODE, Side::Node, 2_000);
        let mut mm_old = Link::new(key(7), NODE, Side::Mm, 1_000);
        node.receive(&mm_old.send(vec![Op::Reset], now).unwrap()[0]).unwrap();
        // The node's ack of the old MM's seq 1, delayed in the network.
        let stale = node.send(vec![Op::Ping], now).unwrap().remove(0);
        // MM restarts and sends its own seq 1.
        let mut mm = Link::new(key(7), NODE, Side::Mm, 1_001);
        mm.send(vec![Op::Reset], now).unwrap();
        assert_eq!(mm.pending(), 1);
        mm.receive(&stale).unwrap();
        assert_eq!(mm.pending(), 1);
    }

    #[test]
    fn a_datagram_says_which_of_our_epochs_its_sender_knows_and_pending_can_be_dropped() {
        let (mut mm, mut node) = pair();
        let now = Instant::now();
        let first = node.send(vec![Op::Gone { pid: 1 }], now).unwrap().remove(0);
        let got = mm.receive(&first).unwrap();
        assert_eq!(got.peer_epoch, 0, "the node hasn't heard MM yet");
        node.receive(&got.reply.unwrap()).unwrap();
        let second = node.send(vec![Op::Gone { pid: 2 }], now).unwrap().remove(0);
        assert_eq!(mm.receive(&second).unwrap().peer_epoch, 1_000);
        assert_eq!(node.pending(), 1);
        node.forget_pending();
        assert_eq!((node.pending(), node.next_wake()), (0, None));
        assert!(node.poll(now + GIVE_UP).expired.is_empty(), "nothing given back either");
    }

    #[test]
    fn pings_and_acks_ask_for_nothing() {
        let (mut mm, mut node) = pair();
        let ping = mm.send(vec![Op::Ping], Instant::now()).unwrap().remove(0);
        assert_eq!(mm.pending(), 0);
        let got = node.receive(&ping).unwrap();
        assert_eq!(got.ops, vec![Op::Ping]);
        assert!(got.reply.is_none());
        assert_eq!(mm.next_wake(), None);
    }

    #[test]
    fn retransmit_timer() {
        let (mut mm, mut node) = pair();
        let t0 = Instant::now();
        let ms = |n: u64| t0 + Duration::from_millis(n);
        let first = mm.send(vec![peer(21032, 1, 5)], t0).unwrap().remove(0);
        assert_eq!(mm.next_wake(), Some(ms(200)));
        assert!(mm.poll(ms(199)).resend.is_empty());

        // Lost every time: resent at 200, 400, 800, 1600 and 3200 ms, each under a new seq.
        let mut resends = vec![first];
        for at in [200, 400, 800, 1600, 3200] {
            let poll = mm.poll(ms(at));
            assert_eq!(poll.resend.len(), 1, "at {at}");
            assert!(poll.expired.is_empty());
            assert!(mm.poll(ms(at)).resend.is_empty(), "once at {at}");
            resends.extend(poll.resend);
        }
        assert_eq!(mm.next_wake(), Some(ms(5_000)));
        assert!(mm.poll(ms(4_999)).resend.is_empty());
        let poll = mm.poll(ms(5_000));
        assert!(poll.resend.is_empty());
        assert_eq!(poll.expired, vec![vec![peer(21032, 1, 5)]]);
        assert_eq!(mm.pending(), 0);
        assert_eq!(mm.next_wake(), None);

        // Every copy carries the same ops and is new to the node.
        for datagram in &resends {
            assert_eq!(node.receive(datagram).unwrap().ops, vec![peer(21032, 1, 5)]);
        }
    }

    #[test]
    fn a_late_poll_resends_once_and_an_ack_of_any_copy_settles() {
        let (mut mm, mut node) = pair();
        let t0 = Instant::now();
        let first = mm.send(vec![Op::Gone { pid: 3 }], t0).unwrap().remove(0);
        // The timer ran late: past 200 and 400 at once.
        let poll = mm.poll(t0 + Duration::from_millis(450));
        assert_eq!(poll.resend.len(), 1);
        assert_eq!(mm.next_wake(), Some(t0 + Duration::from_millis(800)));
        // The first copy got there after all; its ack settles the resent ops too.
        let reply = node.receive(&first).unwrap().reply.unwrap();
        mm.receive(&reply).unwrap();
        assert_eq!(mm.pending(), 0);
    }

    #[test]
    fn selective_acks_settle_only_what_arrived() {
        let (mut mm, mut node) = pair();
        let now = Instant::now();
        let a = mm.send(vec![Op::Gone { pid: 1 }], now).unwrap().remove(0);
        let _lost = mm.send(vec![Op::Gone { pid: 2 }], now).unwrap();
        let c = mm.send(vec![Op::Gone { pid: 3 }], now).unwrap().remove(0);
        node.receive(&a).unwrap();
        let reply = node.receive(&c).unwrap().reply.unwrap();
        mm.receive(&reply).unwrap();
        assert_eq!(mm.pending(), 1);
        let resent = mm.poll(now + Duration::from_millis(200));
        assert_eq!(resent.resend.len(), 1);
        assert_eq!(node.receive(&resent.resend[0]).unwrap().ops, vec![Op::Gone { pid: 2 }]);
    }

    #[test]
    fn too_many_pending_gives_up_the_oldest() {
        let (mut mm, _) = pair();
        let now = Instant::now();
        for pid in 0..=MAX_PENDING as u32 {
            mm.send(vec![Op::Gone { pid }], now).unwrap();
        }
        assert_eq!(mm.pending(), MAX_PENDING);
        assert_eq!(mm.next_wake(), Some(now));
        let poll = mm.poll(now);
        assert_eq!(poll.expired, vec![vec![Op::Gone { pid: 0 }]]);
    }

    #[test]
    fn out_of_order_gens() {
        let mut gens = PortGens::default();
        assert_eq!(gens.admit(21032, 3), Admit::Newer);
        assert_eq!(gens.admit(21032, 3), Admit::Current);
        // A late op of the port's previous owner.
        assert_eq!(gens.admit(21032, 2), Admit::Stale);
        assert_eq!(gens.current(21032), Some(3));
        // A peer of the next owner before its Own: the port moves on.
        assert_eq!(gens.admit(21032, 4), Admit::Newer);
        assert_eq!(gens.admit(21032, 3), Admit::Stale);
        // Ports are independent.
        assert_eq!(gens.admit(21033, 1), Admit::Newer);
        gens.clear();
        assert_eq!(gens.admit(21032, 1), Admit::Newer);

        let mut mm = PortGens::default();
        assert_eq!(mm.bump(21032), 1);
        assert_eq!(mm.bump(21032), 2);
        mm.set(21033, 10);
        assert_eq!(mm.bump(21033), 11);
    }

    #[test]
    fn short_long_and_garbage_datagrams_are_refused() {
        let (mut mm, mut node) = pair();
        let datagram = mm.send(vec![peer(21032, 1, 5)], Instant::now()).unwrap().remove(0);
        for len in 0..datagram.len() {
            assert!(node.receive(&datagram[..len]).is_err(), "length {len}");
        }
        assert_eq!(node.receive(&[]).unwrap_err(), Reject::TooShort);
        assert_eq!(node.receive(&[VERSION; MAX_DATAGRAM + 1]).unwrap_err(), Reject::TooLong);

        // Authentic but not an envelope: the parser must refuse it without panicking.
        let k = key(7);
        let deep = "[".repeat(MAX_DATAGRAM - 40);
        let long_node = format!(
            r#"{{"node":"{}","from":"mm","epoch":1,"peer_epoch":0,"seq":1,"ack":0,"ack_bits":0,"ops":[]}}"#,
            "x".repeat(MAX_NODE_ID + 1)
        );
        for json in [
            "{}",
            "null",
            "[]",
            deep.as_str(),
            r#"{"node":"sg1","from":"mm","epoch":-1,"peer_epoch":0,"seq":1,"ack":0,"ack_bits":0,"ops":[]}"#,
            r#"{"node":"sg1","from":"mm","epoch":18446744073709551616,"peer_epoch":0,"seq":1,"ack":0,"ack_bits":0,"ops":[]}"#,
            r#"{"node":"sg1","from":"me","epoch":1,"peer_epoch":0,"seq":1,"ack":0,"ack_bits":0,"ops":[]}"#,
            r#"{"node":"sg1","from":"mm","epoch":1,"peer_epoch":0,"seq":1,"ack":0,"ack_bits":0,"ops":{}}"#,
            long_node.as_str(),
        ] {
            assert_eq!(node.receive(&forge(&k, json.as_bytes())).unwrap_err(), Reject::Malformed, "{json:.60}");
        }
        assert_eq!(node.peer_epoch(), None);

        // An authentic seq 0 moves nothing either.
        let zero = r#"{"node":"sg1","from":"mm","epoch":1,"peer_epoch":0,"seq":0,"ack":0,"ack_bits":0,"ops":[]}"#;
        assert_eq!(node.receive(&forge(&k, zero.as_bytes())).unwrap_err(), Reject::Zero);
        assert_eq!(node.peer_epoch(), None);
    }

    #[test]
    fn bad_unknown_and_misdirected_ops_are_skipped() {
        let k = key(7);
        let mut node = Link::new(key(7), NODE, Side::Node, 2_000);
        let json = r#"{"node":"sg1","from":"mm","epoch":1,"peer_epoch":0,"seq":1,"ack":0,"ack_bits":0,"ops":[
            {"op":"gone","pid":7},
            {"op":"teleport","pid":7},
            {"op":"own","port":0,"gen":1,"pid":1},
            {"op":"peer","port":21032,"gen":1,"peer_pid":2,"seen":"1.2.3.4","hold_s":999999},
            {"op":"peer","port":21032,"gen":1,"peer_pid":2,"seen":"not an ip","hold_s":1},
            {"op":"own","port":70000,"gen":1,"pid":1},
            {"op":"nak","port":21032,"gen":1,"why":"from MM, which may not"},
            {"op":"snapshot","id":1,"part":2,"of":2,"owners":[]},
            7,
            {"op":"own","port":21032,"gen":1,"pid":1}
        ]}"#;
        let got = node.receive(&forge(&k, json.as_bytes())).unwrap();
        assert_eq!(
            got.ops,
            vec![
                Op::Gone { pid: 7 },
                Op::Own {
                    port: 21032,
                    gen: 1,
                    pid: 1,
                    seen: None,
                    announced: false,
                    rvcid: None,
                }
            ]
        );
        assert_eq!(got.skipped, 8);
        assert!(got.reply.is_some());
    }

    #[test]
    fn fuzzed_datagrams_never_panic() {
        let (mut mm, mut node) = pair();
        let k = key(7);
        let real = mm.send((0..20).map(|pid| peer(21032, 1, pid)).collect(), Instant::now()).unwrap().remove(0);
        let body = &real[1..real.len() - MAC_LEN];
        let mut rng = Lcg(1);
        for _ in 0..5_000 {
            let len = (rng.roll() as usize) % (MAX_DATAGRAM + 50);
            let noise: Vec<u8> = (0..len).map(|_| rng.roll() as u8).collect();
            let _ = node.receive(&noise);
            // Authentic, so the JSON parser and the op checks see it.
            let _ = node.receive(&forge(&k, &noise));
            // The real body with some bytes changed, then sealed.
            let mut changed = body.to_vec();
            for _ in 0..1 + rng.roll() % 4 {
                let i = rng.roll() as usize % changed.len();
                changed[i] = rng.roll() as u8;
            }
            let _ = node.receive(&forge(&k, &changed));
            // Or cut short.
            let cut = rng.roll() as usize % body.len();
            let _ = node.receive(&forge(&k, &body[..cut]));
        }
    }

    #[test]
    fn a_100_host_search_is_split_and_comes_back_whole() {
        let (mut mm, mut node) = pair();
        let ops: Vec<Op> = (0..100u32)
            .map(|i| Op::Peer {
                port: 21032 + (i % 16) as u16,
                gen: u32::MAX - i,
                peer_pid: u32::MAX - i,
                seen: if i % 2 == 0 {
                    IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 0xffff, 0xffff, 0xffff, 0xffff, 0xffff, i as u16))
                } else {
                    IpAddr::V4(Ipv4Addr::new(255, 255, 255, i as u8))
                },
                rvcid: Some(u32::MAX),
                hold_s: MAX_HOLD_S,
            })
            .collect();
        let datagrams = mm.send(ops.clone(), Instant::now()).unwrap();
        assert!(datagrams.len() > 1);
        assert!(datagrams.iter().all(|d| d.len() <= MAX_DATAGRAM));
        assert_eq!(mm.pending(), datagrams.len());

        // In any order, every op arrives once.
        let mut got = Vec::new();
        for datagram in datagrams.iter().rev() {
            let received = node.receive(datagram).unwrap();
            mm.receive(&received.reply.unwrap()).unwrap();
            got.push(received.ops);
        }
        got.reverse();
        assert_eq!(got.concat(), ops);
        assert_eq!(mm.pending(), 0);
    }

    #[test]
    fn datagrams_fill_up_but_never_overflow() {
        // Batches of every size, with the widest numbers in the envelope.
        let budget = op_budget(NODE);
        for n in 1..60u32 {
            let ops: Vec<Op> = (0..n).map(|pid| Op::Gone { pid: u32::MAX - pid }).collect();
            for batch in split(ops, budget).unwrap() {
                let datagram = seal(
                    &key(7),
                    &WireOut {
                        node: NODE,
                        from: Side::Mm,
                        proto: u16::MAX,
                        proto_min: u16::MAX,
                        epoch: u64::MAX,
                        peer_epoch: u64::MAX,
                        seq: u64::MAX,
                        ack: u64::MAX,
                        ack_bits: u64::MAX,
                        ops: &batch,
                    },
                );
                assert!(datagram.len() <= MAX_DATAGRAM, "{} ops: {}", n, datagram.len());
            }
        }
        assert!(split(Vec::new(), budget).unwrap().is_empty());
    }

    #[test]
    fn an_op_too_large_sends_nothing() {
        let (mut mm, _) = pair();
        let big = Op::Activity {
            ports: (1..=200)
                .map(|port| PortActivity {
                    port,
                    gen: 1,
                    idle_ms: 1,
                    fwd_pkts: 1,
                    drops: Drops::default(),
                })
                .collect(),
            totals: None,
        };
        assert_eq!(mm.send(vec![Op::Reset, big.clone()], Instant::now()).unwrap_err(), SendError::OpTooLarge);
        assert_eq!(mm.pending(), 0);
        assert_eq!(mm.send_once(vec![big]).unwrap_err(), SendError::OpTooLarge);
    }

    fn table(ports: u16, peers: u32) -> Vec<SnapOwner> {
        (0..ports)
            .map(|i| SnapOwner {
                port: 21032 + i,
                gen: 1_000_000 + u32::from(i),
                pid: 100_000_000 + u32::from(i),
                seen: Some(IpAddr::V4(Ipv4Addr::new(198, 51, 100, i as u8))),
                announced: i % 2 == 0,
                peers: (0..peers)
                    .map(|p| SnapPeer {
                        pid: 200_000_000 + p,
                        seen: IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, i, p as u16)),
                        hold_left_s: 599,
                    })
                    .collect(),
            })
            .collect()
    }

    #[test]
    fn a_full_snapshot_is_split_and_reassembled() {
        let (mut mm, mut node) = pair();
        let owners = table(256, MAX_PEERS as u32);
        let ops = snapshot_ops(7, &owners, mm.budget()).unwrap();
        assert!(ops.len() > 256);
        let datagrams = mm.send(ops, Instant::now()).unwrap();
        assert!(datagrams.iter().all(|d| d.len() <= MAX_DATAGRAM));

        // Scrambled order (within the replay window); the table comes once every part is in,
        // and only then.
        let mut order: Vec<usize> = (0..datagrams.len()).collect();
        let mut rng = Lcg(9);
        for chunk in order.chunks_mut(WINDOW as usize / 2) {
            for i in (1..chunk.len()).rev() {
                chunk.swap(i, rng.roll() as usize % (i + 1));
            }
        }
        let mut parts = SnapshotParts::default();
        let mut whole = None;
        for (n, &i) in order.iter().enumerate() {
            for op in node.receive(&datagrams[i]).unwrap().ops {
                let Op::Snapshot { id, part, of, owners } = op else { panic!("not a snapshot") };
                if let Some(table) = parts.add(id, part, of, owners) {
                    assert!(whole.is_none());
                    assert_eq!(n, order.len() - 1);
                    whole = Some(table);
                }
            }
        }
        let mut whole = whole.unwrap();
        whole.sort_by_key(|o| o.port);
        assert_eq!(whole, owners);
    }

    #[test]
    fn snapshots_small_empty_and_interleaved() {
        let budget = op_budget(NODE);
        // An empty table is still one part.
        let empty = snapshot_ops(1, &[], budget).unwrap();
        assert_eq!(empty.len(), 1);
        let mut parts = SnapshotParts::default();
        let Op::Snapshot { id, part, of, owners } = empty[0].clone() else { panic!() };
        assert_eq!(parts.add(id, part, of, owners), Some(Vec::new()));

        // Snapshot 2 half in, then snapshot 3 starts: 2's late parts are ignored.
        let old = snapshot_ops(2, &table(16, 32), budget).unwrap();
        let new = snapshot_ops(3, &table(4, 1), budget).unwrap();
        assert!(old.len() > 2 && new.len() == 1);
        let mut parts = SnapshotParts::default();
        let add = |parts: &mut SnapshotParts, op: &Op| {
            let Op::Snapshot { id, part, of, owners } = op.clone() else { panic!() };
            parts.add(id, part, of, owners)
        };
        assert!(add(&mut parts, &old[0]).is_none());
        assert_eq!(add(&mut parts, &new[0]), Some(table(4, 1)));
        for op in &old[1..] {
            assert!(add(&mut parts, op).is_none());
        }
        // A repeat of a finished snapshot gives nothing again.
        assert!(add(&mut parts, &new[0]).is_none());
        // Bounds.
        assert!(parts.add(9, 0, 0, Vec::new()).is_none());
        assert!(parts.add(9, 1, 1, Vec::new()).is_none());
        assert!(parts.add(9, 0, MAX_SNAPSHOT_PARTS + 1, Vec::new()).is_none());
    }
}
