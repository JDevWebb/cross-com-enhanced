//! Two players' games through a relay node (`--relay-pair`), and the pieces of its test rig that
//! aren't players: a stranger spraying the relay's ports (`--stranger`) and a tap on a node's link
//! to the matchmaking server that replays what it carried (`--link-tap`). `scripts/relay-pair-test.sh`
//! runs them in Docker, each at an address of its own.
//!
//! A bot of the pair:
//! 1. asks the address echo where the server sees it, from a socket of its own: with `relay_all`
//!    the server answers with its relay URL on its home node, and pins it there;
//! 2. registers that URL first (as a game the relay carries announces it), then its own;
//! 3. hosts a quick match, or finds it, joins it, asks for it again (GetSession) and asks the host
//!    to probe it;
//! 4. exchanges UDP with the other bot from a socket of its own for that one destination, as a
//!    router giving each destination its own port (a symmetric NAT) would make it look: the
//!    relay only ever sees each game's sending port when that game sends to it.
//!
//! The joiner sends first, alone, for a second: the relay must forward nothing of that (a packet
//! goes through only once both games have sent to each other's port), and the host must never
//! see one of those packets later. Then the host sends, and once the joiner has heard it, both
//! send a counted burst. Every packet must come from the relay URL the bot sends to, unchanged.

use std::net::IpAddr;
use std::net::SocketAddr;
use std::net::UdpSocket;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use eyre::bail;
use eyre::eyre;
use eyre::Result;
use grfs_protocols::game_session_service::game_session_protocol as gs;
use grfs_protocols::game_session_service::types::GameSession;
use grfs_protocols::game_session_service::types::GameSessionKey;
use grfs_protocols::game_session_service::types::GameSessionQuery;
use grfs_protocols::nat_traversal::nat_traversal_protocol as nat;
use grfs_protocols::secure_connection_service::secure_connection_protocol as secure;
use quazal::rmc::basic::ToStream;
use quazal::rmc::types::QList;
use quazal::rmc::types::StationURL;

use crate::conn::Conn;
use crate::decode;
use crate::properties;
use crate::QUICK_MATCH;
use crate::QUICK_MATCH_SEARCH;

/// The packets each bot sends in the counted burst.
const BURST: u32 = 100;
/// The most of them that may be missing (none on a quiet machine; the rig's netem shapes only the
/// link between the server and its nodes).
const MAY_MISS: u32 = 1;
/// Between packets of the burst.
const EVERY: Duration = Duration::from_millis(20);
/// How long the joiner sends alone.
const EARLY_FOR: Duration = Duration::from_secs(1);
/// How long after the probe request the host starts sending: well after the joiner stopped
/// sending alone.
const HOST_WAITS: Duration = Duration::from_millis(2500);
/// How long each waits for the other's first packet, and for the rest after its own burst.
const FIRST_WITHIN: Duration = Duration::from_secs(15);
const LINGER: Duration = Duration::from_secs(4);
/// The filler after a packet's header, so a packet is the size of a game's.
const FILLER: usize = 160;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Host,
    Join,
}

/// What the scenario expects of the relay.
pub struct Expect {
    pub role: Role,
    /// The node this bot is forced onto: the echo's answer must be there.
    pub home: IpAddr,
    /// The node the pair meets on: the URL each bot sends to must be there.
    pub pair: IpAddr,
    /// How long the host waits for a player.
    pub secs: u64,
}

/// A packet: `CCRP`, its kind, its sequence number, its sender's name, then filler made from
/// the sequence number.
fn packet(kind: u8, seq: u32, from: &str) -> Vec<u8> {
    let mut p = b"CCRP".to_vec();
    p.push(kind);
    p.extend_from_slice(&seq.to_le_bytes());
    p.push(u8::try_from(from.len()).unwrap_or(u8::MAX));
    p.extend_from_slice(&from.as_bytes()[..from.len().min(255)]);
    p.extend((0..FILLER).map(|i| (i as u32).wrapping_mul(7).wrapping_add(seq) as u8));
    p
}

/// A packet read back: its kind, sequence number and sender, if it's whole and unchanged.
fn parse(data: &[u8]) -> Option<(u8, u32, String)> {
    let rest = data.strip_prefix(b"CCRP")?;
    let (&kind, rest) = rest.split_first()?;
    let seq = u32::from_le_bytes(rest.get(..4)?.try_into().ok()?);
    let (&len, rest) = rest[4..].split_first()?;
    let from = String::from_utf8(rest.get(..usize::from(len))?.to_vec()).ok()?;
    (packet(kind, seq, &from) == data).then_some((kind, seq, from))
}

/// What one bot received in the exchange.
#[derive(Default, Debug)]
struct Heard {
    /// The other's burst, by sequence number.
    data: Vec<bool>,
    early: u32,
    strangers: u32,
    /// From anywhere but the URL sent to, or not a packet of ours whole.
    foreign: Vec<String>,
}

impl Heard {
    fn new() -> Self {
        Self {
            data: vec![false; BURST as usize],
            ..Self::default()
        }
    }

    fn take(&mut self, data: &[u8], from: SocketAddr, target: SocketAddr, other: &str) {
        let parsed = parse(data);
        match parsed {
            Some((b'S', _, _)) => self.strangers += 1,
            _ if from != target => self.foreign.push(format!("{} bytes from {from}", data.len())),
            Some((b'E', _, ref name)) if name == other => self.early += 1,
            Some((b'D', seq, ref name)) if name == other && seq < BURST => self.data[seq as usize] = true,
            _ => self
                .foreign
                .push(format!("{} bytes from {from}: {:?}", data.len(), String::from_utf8_lossy(&data[..data.len().min(24)]))),
        }
    }

    fn data_count(&self) -> u32 {
        self.data.iter().filter(|d| **d).count() as u32
    }
}

fn recv_into(socket: &UdpSocket, heard: &mut Heard, target: SocketAddr, other: &str) -> bool {
    let mut buf = [0u8; 2048];
    match socket.recv_from(&mut buf) {
        Ok((n, from)) => {
            heard.take(&buf[..n], from, target, other);
            true
        }
        Err(_) => false,
    }
}

/// The exchange, from `socket` (used for `target` only), as `role`: what came in.
fn exchange(role: Role, me: &str, other: &str, target: SocketAddr, start: Instant) -> Result<Heard> {
    let socket = UdpSocket::bind("0.0.0.0:0")?;
    socket.set_read_timeout(Some(Duration::from_millis(10)))?;
    let mut heard = Heard::new();
    let wait_until = |heard: &mut Heard, until: Instant| {
        while Instant::now() < until {
            recv_into(&socket, heard, target, other);
        }
    };
    if role == Role::Join {
        // Alone: none of this may get through, now or later.
        let mut seq = 0;
        let until = Instant::now() + EARLY_FOR;
        while Instant::now() < until {
            socket.send_to(&packet(b'E', seq, me), target)?;
            seq += 1;
            wait_until(&mut heard, Instant::now() + Duration::from_millis(50));
        }
        println!("ok   sent {seq} packets alone to {target}");
        if heard.data_count() > 0 || heard.early > 0 {
            bail!("packets came in before the host sent anything: {heard:?}");
        }
        let deadline = Instant::now() + FIRST_WITHIN;
        while heard.data_count() == 0 && Instant::now() < deadline {
            recv_into(&socket, &mut heard, target, other);
        }
        if heard.data_count() == 0 {
            bail!("nothing from the host through {target} in {} s: {heard:?}", FIRST_WITHIN.as_secs());
        }
        println!("ok   the host's first packet came through {target}");
    } else {
        wait_until(&mut heard, start + HOST_WAITS);
    }
    for seq in 0..BURST {
        socket.send_to(&packet(b'D', seq, me), target)?;
        wait_until(&mut heard, Instant::now() + EVERY);
    }
    let until = Instant::now() + LINGER;
    while heard.data_count() < BURST && Instant::now() < until {
        recv_into(&socket, &mut heard, target, other);
    }
    Ok(heard)
}

fn url_ip(url: &StationURL) -> Option<IpAddr> {
    url.address.parse().ok()
}

fn addr_of(url: &StationURL) -> Result<SocketAddr> {
    Ok(SocketAddr::new(url_ip(url).ok_or_else(|| eyre!("{url} has no IP address"))?, url.port))
}

fn list(urls: &[StationURL]) -> String {
    urls.iter().map(ToString::to_string).collect::<Vec<_>>().join(", ")
}

/// Keeps the connection to the server up (as the game does) while `work` runs on a thread.
async fn meanwhile<T: Send + 'static>(conn: &mut Conn, work: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    let done = Arc::new(AtomicBool::new(false));
    let out = Arc::new(Mutex::new(None));
    let thread = {
        let (done, out) = (Arc::clone(&done), Arc::clone(&out));
        std::thread::spawn(move || {
            let result = work();
            *out.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(result);
            done.store(true, Ordering::Release);
        })
    };
    while !done.load(Ordering::Acquire) {
        let _ = conn.wait_request(0, 0, Duration::from_millis(100)).await;
    }
    let _ = thread.join();
    let result = out.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take();
    result.ok_or_else(|| eyre!("the exchange's thread failed"))?
}

/// The pair's side of one bot (see the module's notes). `echo` is a UDP port of the server's
/// that answers the address echo.
pub async fn run(conn: &mut Conn, pid: u32, registered: &secure::RegisterExResponse, echo: SocketAddr, name: &str, other: &str, expect: &Expect) -> Result<()> {
    // 1. The echo, from a socket of its own.
    let seen = tokio::task::spawn_blocking(move || -> Result<std::net::SocketAddrV4> {
        let socket = UdpSocket::bind("0.0.0.0:0")?;
        crosscom_client_net::echo::ask(&socket, echo, Duration::from_secs(3)).map_err(|e| eyre!(e))
    })
    .await??;
    if IpAddr::V4(*seen.ip()) != expect.home {
        bail!("the echo says this bot is at {seen}: not a relay URL on its node at {}", expect.home);
    }
    println!("ok   the echo gives this bot its relay URL on its node: {seen}");

    // 2. That URL first, then its own.
    let rvcid = registered.pid_connection_id;
    let url = |address: &str, port: u16| -> Result<StationURL> { format!("udp:/address={address};port={port};PID={pid};RVCID={rvcid}").parse().map_err(|e| eyre!("{e:?}")) };
    let own_port = UdpSocket::bind("0.0.0.0:0")?.local_addr()?.port();
    let urls = vec![url(&seen.ip().to_string(), seen.port())?, url(&registered.url_public.address, own_port)?];
    println!("ok   registering {}", list(&urls));
    conn.call(
        gs::GAME_SESSION_PROTOCOL_ID,
        gs::GameSessionProtocolMethod::RegisterUrLs as u32,
        gs::RegisterUrLsRequest { station_urls: QList(urls) }.to_bytes(),
    )
    .await?;

    // 3 and 4.
    match expect.role {
        Role::Host => host(conn, name, other, expect).await,
        Role::Join => join(conn, pid, name, other, expect).await,
    }
}

async fn host(conn: &mut Conn, name: &str, other: &str, expect: &Expect) -> Result<()> {
    let created: gs::CreateSessionResponse = decode(
        &conn
            .call(
                gs::GAME_SESSION_PROTOCOL_ID,
                gs::GameSessionProtocolMethod::CreateSession as u32,
                gs::CreateSessionRequest {
                    game_session: GameSession {
                        type_id: 1,
                        attributes: properties(&QUICK_MATCH),
                    },
                }
                .to_bytes(),
            )
            .await?,
    )?;
    let key = created.game_session_key;
    println!("ok   hosting quick match {}; waiting {} s for a player", key.session_id, expect.secs);
    let method = nat::NatTraversalProtocolMethod::InitiateProbe as u32;
    let Some(first) = conn.wait_request(nat::NAT_TRAVERSAL_PROTOCOL_ID, method, Duration::from_secs(expect.secs)).await? else {
        bail!("no player came in {} s", expect.secs);
    };
    let asked = Instant::now();
    // The server asks for a probe of each of the player's stations, its relay URL for this one
    // last; they come together.
    let mut stations = vec![decode::<nat::InitiateProbeRequest>(&first.parameters)?.url_station_to_probe];
    while let Some(more) = conn.wait_request(nat::NAT_TRAVERSAL_PROTOCOL_ID, method, Duration::from_millis(500)).await? {
        stations.push(decode::<nat::InitiateProbeRequest>(&more.parameters)?.url_station_to_probe);
    }
    println!("ok   asked to probe {}", list(&stations));
    let Some(station) = stations.iter().rev().find(|s| url_ip(s) == Some(expect.pair)) else {
        bail!("no station to probe on the pair's node at {}", expect.pair);
    };
    let target = addr_of(station)?;
    let (me, them) = (name.to_owned(), other.to_owned());
    let heard = meanwhile(conn, move || exchange(Role::Host, &me, &them, target, asked)).await?;
    let result = verdict(&heard, other, target);
    // The match ends once the player has left (or after a while), so the connection records
    // have its join as it ended, not as ended by the host's going.
    for _ in 0..100 {
        let count: gs::GetParticipantCountResponse = decode(
            &conn
                .call(
                    gs::GAME_SESSION_PROTOCOL_ID,
                    gs::GameSessionProtocolMethod::GetParticipantCount as u32,
                    gs::GetParticipantCountRequest {
                        game_session_key: GameSessionKey { ..key },
                    }
                    .to_bytes(),
                )
                .await?,
        )?;
        if count.count <= 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    conn.call(
        gs::GAME_SESSION_PROTOCOL_ID,
        gs::GameSessionProtocolMethod::DeleteSession as u32,
        gs::DeleteSessionRequest { game_session_key: key }.to_bytes(),
    )
    .await?;
    result
}

async fn join(conn: &mut Conn, pid: u32, name: &str, other: &str, expect: &Expect) -> Result<()> {
    // The host may not be there yet.
    let deadline = Instant::now() + Duration::from_secs(20);
    let session = loop {
        let found: gs::SearchSessionsResponse = decode(
            &conn
                .call(
                    gs::GAME_SESSION_PROTOCOL_ID,
                    gs::GameSessionProtocolMethod::SearchSessions as u32,
                    gs::SearchSessionsRequest {
                        game_session_query: GameSessionQuery {
                            type_id: 1,
                            query_id: 2,
                            parameters: properties(&QUICK_MATCH_SEARCH),
                        },
                    }
                    .to_bytes(),
                )
                .await?,
        )?;
        if let Some(session) = found.search_results.0.into_iter().next() {
            break session;
        }
        if Instant::now() > deadline {
            bail!("no quick match found");
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    };
    let key = session.session_key;
    println!(
        "ok   found quick match {} hosted by {:#x} at {}",
        key.session_id,
        session.host_pid,
        list(&session.host_urls.0)
    );
    conn.call(
        gs::GAME_SESSION_PROTOCOL_ID,
        gs::GameSessionProtocolMethod::JoinSession as u32,
        gs::JoinSessionRequest {
            game_session_key: GameSessionKey { ..key },
        }
        .to_bytes(),
    )
    .await?;
    println!("ok   joined");
    // As the game does once in: the session again, with its host's URLs as a member sees them.
    let again: gs::GetSessionResponse = decode(
        &conn
            .call(
                gs::GAME_SESSION_PROTOCOL_ID,
                gs::GameSessionProtocolMethod::GetSession as u32,
                gs::GetSessionRequest {
                    game_session_key: GameSessionKey { ..key },
                }
                .to_bytes(),
            )
            .await?,
    )?;
    let host_urls = again.search_result.host_urls.0;
    println!("ok   the session again: host at {}", list(&host_urls));
    let Some(target) = host_urls.iter().find(|u| url_ip(u) == Some(expect.pair)) else {
        bail!("the host has no URL on the pair's node at {}", expect.pair);
    };
    let target = addr_of(target)?;
    conn.call(
        nat::NAT_TRAVERSAL_PROTOCOL_ID,
        nat::NatTraversalProtocolMethod::RequestProbeInitiation as u32,
        nat::RequestProbeInitiationRequest {
            url_target_list: QList(host_urls),
        }
        .to_bytes(),
    )
    .await?;
    println!("ok   asked the host ({pid:#x} to {:#x}) to probe this bot", session.host_pid);
    let (me, them) = (name.to_owned(), other.to_owned());
    let heard = meanwhile(conn, move || exchange(Role::Join, &me, &them, target, Instant::now())).await?;
    let result = verdict(&heard, other, target);
    conn.call(
        gs::GAME_SESSION_PROTOCOL_ID,
        gs::GameSessionProtocolMethod::AbandonSession as u32,
        gs::AbandonSessionRequest { game_session_key: key }.to_bytes(),
    )
    .await?;
    println!("ok   left the match");
    result
}

fn verdict(heard: &Heard, other: &str, target: SocketAddr) -> Result<()> {
    let got = heard.data_count();
    if heard.early > 0 {
        bail!("{} of {other}'s packets sent before this bot sent anything came through later", heard.early);
    }
    if heard.strangers > 0 {
        bail!("{} of the stranger's packets came through", heard.strangers);
    }
    if !heard.foreign.is_empty() {
        bail!("packets not from {target}, or changed: {:?}", heard.foreign);
    }
    if got + MAY_MISS < BURST {
        bail!("only {got} of {other}'s {BURST} packets came through {target}");
    }
    println!("ok   {got} of {other}'s {BURST} packets came through {target}, unchanged; none sent alone, none of a stranger's");
    Ok(())
}

/// `--stranger SECS ADDRESS:FIRST[-LAST]...`: sends to every port listed, every 100 ms for `secs`
/// seconds, from an address no player is at; nothing may come back.
pub fn stranger(args: &[String]) -> Result<()> {
    let [secs, targets @ ..] = args else {
        bail!("usage: crosscom-testbot --stranger SECS ADDRESS:FIRST[-LAST]...");
    };
    let secs: u64 = secs.parse()?;
    let mut to = Vec::new();
    for target in targets {
        let (ip, ports) = target.rsplit_once(':').ok_or_else(|| eyre!("{target}: ADDRESS:FIRST[-LAST]"))?;
        let ip: IpAddr = ip.parse()?;
        let (first, last) = ports.split_once('-').unwrap_or((ports, ports));
        for port in first.parse::<u16>()?..=last.parse::<u16>()? {
            to.push(SocketAddr::new(ip, port));
        }
    }
    let socket = UdpSocket::bind("0.0.0.0:0")?;
    socket.set_read_timeout(Some(Duration::from_millis(100)))?;
    let until = Instant::now() + Duration::from_secs(secs);
    let (mut sent, mut back) = (0u32, Vec::new());
    let mut buf = [0u8; 2048];
    while Instant::now() < until {
        for &addr in &to {
            let _ = socket.send_to(&packet(b'S', sent, "stranger"), addr);
            sent += 1;
        }
        if let Ok((n, from)) = socket.recv_from(&mut buf) {
            back.push(format!("{n} bytes from {from}"));
        }
    }
    if !back.is_empty() {
        bail!("the relay answered a stranger: {back:?}");
    }
    println!("ok   {sent} packets of a stranger's to {} relay ports: nothing came back", to.len());
    Ok(())
}

/// `--link-tap LISTEN MM`: carries a relay node's link to the matchmaking server (the node's
/// `mm_address` is `LISTEN`; run in the node's network, so the server still sees the node's
/// address), and sends one datagram of each direction a second time, a second after it first
/// went: the first introduction from the server to the node, and the first report of a pair
/// relayed from the node to the server. Both ends must refuse them (their logs say so). Runs
/// until it's stopped.
pub fn link_tap(args: &[String]) -> Result<()> {
    let [listen, mm] = args else {
        bail!("usage: crosscom-testbot --link-tap LISTEN MM");
    };
    let node_side = Arc::new(UdpSocket::bind(listen.parse::<SocketAddr>()?)?);
    let mm_side = Arc::new(UdpSocket::bind("0.0.0.0:0")?);
    mm_side.connect(mm.parse::<SocketAddr>()?)?;
    let node: Arc<Mutex<Option<SocketAddr>>> = Arc::new(Mutex::new(None));
    let lock = |m: &Mutex<Option<SocketAddr>>| *m.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    println!("tap: carrying the link from {listen} to {mm}");
    // What of a datagram's JSON names an op.
    let has = |datagram: &[u8], op: &str| {
        let needle = format!("\"op\":\"{op}\"");
        datagram.windows(needle.len()).any(|w| w == needle.as_bytes())
    };
    let to_node = {
        let (node_side, mm_side, node) = (Arc::clone(&node_side), Arc::clone(&mm_side), Arc::clone(&node));
        std::thread::spawn(move || {
            let mut buf = [0u8; 2048];
            let mut replayed = false;
            loop {
                let Ok(n) = mm_side.recv(&mut buf) else { continue };
                let Some(to) = lock(&node) else { continue };
                let _ = node_side.send_to(&buf[..n], to);
                if !replayed && has(&buf[..n], "peer") {
                    replayed = true;
                    let (copy, node_side) = (buf[..n].to_vec(), Arc::clone(&node_side));
                    std::thread::spawn(move || {
                        std::thread::sleep(Duration::from_secs(1));
                        let _ = node_side.send_to(&copy, to);
                        println!("tap: sent the server's first introduction to the node again ({} bytes)", copy.len());
                    });
                }
            }
        })
    };
    let mut buf = [0u8; 2048];
    let mut replayed = false;
    loop {
        let Ok((n, from)) = node_side.recv_from(&mut buf) else { continue };
        *node.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(from);
        let _ = mm_side.send(&buf[..n]);
        if !replayed && has(&buf[..n], "relayed") {
            replayed = true;
            let (copy, mm_side) = (buf[..n].to_vec(), Arc::clone(&mm_side));
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_secs(1));
                let _ = mm_side.send(&copy);
                println!("tap: sent the node's first report of a relayed pair to the server again ({} bytes)", copy.len());
            });
        }
        if to_node.is_finished() {
            bail!("the tap's other half stopped");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packets_read_back_only_whole_and_unchanged() {
        let p = packet(b'D', 7, "botp1");
        assert_eq!(parse(&p), Some((b'D', 7, "botp1".to_owned())));
        let mut changed = p.clone();
        *changed.last_mut().unwrap() ^= 1;
        assert_eq!(parse(&changed), None);
        assert_eq!(parse(&p[..p.len() - 1]), None);
        assert_eq!(parse(b"CCRP"), None);
    }

    #[test]
    fn what_a_bot_hears_is_sorted_by_kind_and_source() {
        let target: SocketAddr = "198.18.200.11:21032".parse().unwrap();
        let mut heard = Heard::new();
        heard.take(&packet(b'D', 3, "host"), target, target, "host");
        heard.take(&packet(b'E', 0, "host"), target, target, "host");
        heard.take(&packet(b'S', 0, "stranger"), "198.18.200.30:5000".parse().unwrap(), target, "host");
        heard.take(&packet(b'D', 4, "host"), "198.18.200.12:21032".parse().unwrap(), target, "host");
        heard.take(&packet(b'D', 5, "someone"), target, target, "host");
        assert_eq!((heard.data_count(), heard.early, heard.strangers, heard.foreign.len()), (1, 1, 1, 2));
    }
}
