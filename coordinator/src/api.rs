//! What member servers talk to, over HTTPS behind a reverse proxy (this listens on loopback).
//!
//! - `POST /v1/join` with `{"token", "server_id"}`: the join token makes a new member and gives
//!   its secret, `{"secret"}`, shown once. Joining again with an id that exists needs that server's
//!   current secret as `Authorization: Bearer` (it gets a new one), or an admin's `reset-server`
//!   since, so the token alone can't take a member over.
//! - `POST /v1/heartbeat` with `Authorization: Bearer <secret>` and `{"version", "auto_update",
//!   "players_online", "relay_ports_in_use", "updater": {"state", "version", "at"}, "role",
//!   "protocol", "relay_nodes": [{"id", "up", "protocol", "flaps"}]}` (all but `version`
//!   optional): every
//!   30 seconds or so. `role` is what the server thinks it is and `protocol` the relay link
//!   protocol it speaks: both shown to the admin, never taken for what it is (the admin sets role,
//!   region, ports and pinned address). `relay_nodes` is how a matchmaking server sees its relay
//!   nodes, taken only from a member the admin made `mm`, and only shown. The answer is
//!   `{}`, or `{"update": {"version": "0.2.0", "rollback": false}}` when the server should move to
//!   that release (it passes it to its root updater, which checks the release against the release
//!   key: this only says which and when).
//!
//! The secret is checked before a body is read, bodies are small, and everything a server says is
//! checked for shape before it's kept. Who is calling is the connection's address, or behind a
//! trusted proxy the address it gives (`proxy`): the join limit and the log go by it.

use std::collections::HashMap;
use std::net::IpAddr;
use std::net::Ipv4Addr;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::Mutex;

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::extract::Request;
use axum::extract::State;
use axum::http::header::AUTHORIZATION;
use axum::http::HeaderMap;
use axum::http::StatusCode;
use axum::routing::post;
use axum::Json;
use axum::Router;
use serde::Deserialize;
use serde_json::json;
use serde_json::Value;

use crate::proxy;
use crate::proxy::Trusted;
use crate::rollout;
use crate::rollout::Role;
use crate::rollout::Updater;
use crate::store::JoinError;
use crate::store::NodeView;
use crate::store::Report;
use crate::store::Store;

/// The biggest body taken: a join is a few hundred bytes; a heartbeat with all its relay nodes
/// and the longest ids and counts fits too.
const MAX_BODY: usize = 8192;
/// Wrong-token joins answered a minute from one address. The token is 256 random bits, so
/// guessing it can't work; this only keeps junk cheap. A join with the right token is never
/// counted, so whoever sends junk can't stop a real server from joining.
const JOINS_PER_MINUTE: usize = 10;
/// Addresses whose wrong-token joins are counted at once; past that, every new one is turned away
/// until the minute is up (a flood from many addresses can't grow the table without end).
const JOIN_ADDRESSES: usize = 4096;
/// A server's heartbeats come this far apart at least (seconds).
const MIN_GAP: i64 = 5;
/// The most relay nodes a matchmaking server's heartbeat tells of (fits [`MAX_BODY`]).
pub const MAX_NODES: usize = 32;
/// The most down transitions a relay node's link may be said to have had. A count above this
/// isn't something a running matchmaking server produces.
const MAX_FLAPS: u64 = u32::MAX as u64;

pub struct App {
    pub store: Store,
    /// The proxies whose `X-Forwarded-For` is believed.
    trusted: Trusted,
    joins: Mutex<HashMap<IpAddr, Vec<i64>>>,
    last_beat: Mutex<HashMap<String, i64>>,
    clock: fn() -> i64,
}

impl App {
    #[must_use]
    pub fn new(store: Store, trusted: Trusted) -> Arc<Self> {
        Self::with_clock(store, trusted, crate::now)
    }

    #[must_use]
    pub fn with_clock(store: Store, trusted: Trusted, clock: fn() -> i64) -> Arc<Self> {
        Arc::new(Self {
            store,
            trusted,
            joins: Mutex::default(),
            last_beat: Mutex::default(),
            clock,
        })
    }

    /// Whether another wrong-token join from `from` is answered (and counts it).
    fn wrong_token_allowed(&self, from: IpAddr, now: i64) -> bool {
        let mut joins = self.joins.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        joins.retain(|_, times| {
            times.retain(|t| now - t < 60);
            !times.is_empty()
        });
        if !joins.contains_key(&from) && joins.len() >= JOIN_ADDRESSES {
            return false;
        }
        let times = joins.entry(from).or_default();
        if times.len() >= JOINS_PER_MINUTE {
            return false;
        }
        times.push(now);
        true
    }
}

/// The routes. Serve them with `into_make_service_with_connect_info::<SocketAddr>()`: who is
/// calling comes from the connection.
pub fn router(app: Arc<App>) -> Router {
    Router::new().route("/v1/join", post(join)).route("/v1/heartbeat", post(heartbeat)).with_state(app)
}

/// Serves the routes on `listener` (which it makes non-blocking) until the process ends, on a
/// runtime of its own: for members' tests that talk to a real coordinator.
///
/// # Errors
/// The runtime couldn't start or the listener failed.
pub fn serve_blocking(listener: std::net::TcpListener, app: Arc<App>) -> std::io::Result<()> {
    listener.set_nonblocking(true)?;
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    runtime.block_on(async move {
        let listener = tokio::net::TcpListener::from_std(listener)?;
        axum::serve(listener, router(app).into_make_service_with_connect_info::<SocketAddr>()).await
    })
}

type Reply = (StatusCode, Json<Value>);

fn error(status: StatusCode, why: &str) -> Reply {
    (status, Json(json!({ "error": why })))
}

/// Who sent `req`: the connection's address, or the client a trusted proxy names.
fn caller(app: &App, req: &Request) -> Result<IpAddr, Reply> {
    let peer = req.extensions().get::<ConnectInfo<SocketAddr>>().map_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED), |c| c.0.ip());
    proxy::client(peer, req.headers(), &app.trusted).ok_or_else(|| {
        eprintln!("A request through the proxy at {peer} named no client address: refused");
        error(StatusCode::BAD_REQUEST, "X-Forwarded-For doesn't end in an address")
    })
}

/// Refuses a member's join or heartbeat from anywhere but the address the admin pinned it to.
fn from_pinned(app: &App, id: &str, from: IpAddr) -> Result<(), Reply> {
    match app.store.pinned_ip(id) {
        Ok(Some(pinned)) if pinned != from => Err(error(StatusCode::FORBIDDEN, "this server is pinned to another address")),
        Ok(_) => Ok(()),
        Err(e) => {
            eprintln!("{e}");
            Err(error(StatusCode::INTERNAL_SERVER_ERROR, "couldn't read the server"))
        }
    }
}

fn bearer(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 128)
}

async fn body(req: Body) -> Result<Vec<u8>, Reply> {
    axum::body::to_bytes(req, MAX_BODY)
        .await
        .map(|b| b.to_vec())
        .map_err(|_| error(StatusCode::PAYLOAD_TOO_LARGE, "too big"))
}

#[derive(Deserialize)]
struct JoinAsk {
    token: String,
    server_id: String,
}

async fn join(State(app): State<Arc<App>>, req: Request) -> Reply {
    let now = (app.clock)();
    let from = match caller(&app, &req) {
        Ok(a) => a,
        Err(e) => return e,
    };
    let current = bearer(req.headers()).map(str::to_owned);
    let bytes = match body(req.into_body()).await {
        Ok(b) => b,
        Err(e) => return e,
    };
    let Ok(ask) = serde_json::from_slice::<JoinAsk>(&bytes) else {
        return error(StatusCode::BAD_REQUEST, "send {\"token\", \"server_id\"}");
    };
    if !app.store.is_join_token(&ask.token) {
        if !app.wrong_token_allowed(from, now) {
            return error(StatusCode::TOO_MANY_REQUESTS, "too many wrong tokens: try again in a minute");
        }
        eprintln!("A join with a wrong token from {from}: refused");
        return error(StatusCode::FORBIDDEN, "that isn't this network's join token");
    }
    let id = ask.server_id.chars().take(64).collect::<String>().escape_debug().to_string();
    if let Err(e) = from_pinned(&app, &ask.server_id, from) {
        eprintln!("A join as {id} from {from}, not its pinned address: refused");
        return e;
    }
    match app.store.join(&ask.token, &ask.server_id, current.as_deref(), now) {
        Ok(secret) => {
            eprintln!("{id} joined from {from}");
            (StatusCode::OK, Json(json!({ "secret": secret })))
        }
        Err(JoinError::Token) => error(StatusCode::FORBIDDEN, "that isn't this network's join token"),
        Err(JoinError::Taken) => {
            eprintln!("A join as {id} from {from} without its secret: refused (reset-server lets it in)");
            error(
                StatusCode::CONFLICT,
                "that server id is in use: a server joins again with its own secret, or once the network's admin has reset it (reset-server)",
            )
        }
        Err(JoinError::Id) => error(StatusCode::BAD_REQUEST, "a server id is 1-64 letters, digits and hyphens"),
    }
}

#[derive(Deserialize)]
struct Beat {
    version: String,
    #[serde(default)]
    auto_update: bool,
    #[serde(default)]
    players_online: u32,
    /// Its relay's ports in use (a server that doesn't say has none).
    #[serde(default)]
    relay_ports_in_use: u32,
    #[serde(default)]
    updater: Option<UpdaterIn>,
    /// What it thinks it is (`none`, `mm`, `relay`, `game`).
    #[serde(default)]
    role: Option<String>,
    /// The relay link protocol it speaks.
    #[serde(default)]
    protocol: Option<u16>,
    /// A matchmaking server's view of its relay nodes.
    #[serde(default)]
    relay_nodes: Option<Vec<NodeIn>>,
}

#[derive(Deserialize)]
struct NodeIn {
    id: String,
    up: bool,
    #[serde(default)]
    protocol: Option<u16>,
    /// Down transitions since the matchmaking server started (servers before this don't say).
    #[serde(default)]
    flaps: u64,
}

#[derive(Deserialize)]
struct UpdaterIn {
    state: String,
    version: String,
    #[serde(default)]
    at: i64,
}

/// A release number or a development build's (`0.2.0`, `0.2.0-dev`): short, and nothing else.
fn version_ok(v: &str) -> bool {
    (1..=32).contains(&v.len()) && v.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
}

async fn heartbeat(State(app): State<Arc<App>>, req: Request) -> Reply {
    let now = (app.clock)();
    let from = match caller(&app, &req) {
        Ok(a) => a,
        Err(e) => return e,
    };
    // Who it is, before any of the body is read.
    let Some(id) = bearer(req.headers()).and_then(|s| app.store.server_for(s)) else {
        if bearer(req.headers()).is_some() {
            eprintln!("A heartbeat with a secret no member has, from {from}: refused");
        }
        return error(StatusCode::UNAUTHORIZED, "not a member: join first");
    };
    if let Err(e) = from_pinned(&app, &id, from) {
        eprintln!("A heartbeat for {id} from {from}, not its pinned address: refused");
        return e;
    }
    {
        let mut last = app.last_beat.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if last.get(&id).is_some_and(|t| now - t < MIN_GAP) {
            return error(StatusCode::TOO_MANY_REQUESTS, "too often");
        }
        last.insert(id.clone(), now);
    }
    let bytes = match body(req.into_body()).await {
        Ok(b) => b,
        Err(e) => return e,
    };
    let Ok(beat) = serde_json::from_slice::<Beat>(&bytes) else {
        return error(StatusCode::BAD_REQUEST, "send {\"version\", \"auto_update\", \"players_online\", \"updater\"}");
    };
    let updater = match beat.updater {
        Some(u) if !(matches!(u.state.as_str(), "ok" | "failed" | "rolled-back") && version_ok(&u.version) && u.at >= 0) => {
            return error(StatusCode::BAD_REQUEST, "the updater's state isn't one it reports");
        }
        Some(u) => Some(Updater {
            state: u.state,
            version: u.version,
            at: u.at,
        }),
        None => None,
    };
    if !version_ok(&beat.version) || beat.players_online > 100_000 || beat.relay_ports_in_use > 65_535 {
        return error(StatusCode::BAD_REQUEST, "that version, player count or port count isn't one a server has");
    }
    let role_seen = match beat.role.as_deref() {
        None => None,
        Some(r) => match Role::parse(r) {
            Some(r) => Some(r),
            None => return error(StatusCode::BAD_REQUEST, "a role is none, mm, relay or game"),
        },
    };
    let nodes = match beat.relay_nodes {
        Some(nodes) if nodes.len() > MAX_NODES || nodes.iter().any(|n| !crate::store::valid_id(&n.id) || n.flaps > MAX_FLAPS) => {
            return error(StatusCode::BAD_REQUEST, "relay_nodes is a list of at most 32 nodes, by their server ids and flap counts");
        }
        nodes => nodes,
    };
    let report = Report {
        version: &beat.version,
        auto_update: beat.auto_update,
        players: beat.players_online,
        relay_ports: beat.relay_ports_in_use,
        updater: updater.as_ref(),
        role_seen,
        protocol: beat.protocol,
    };
    if app.store.heartbeat(&id, &report, now).is_err() {
        return error(StatusCode::INTERNAL_SERVER_ERROR, "couldn't keep that");
    }
    let (rollout, members) = match (app.store.rollout(), app.store.members()) {
        (Ok(r), Ok(m)) => (r, m),
        _ => return error(StatusCode::INTERNAL_SERVER_ERROR, "couldn't read the rollout"),
    };
    let me = members.iter().find(|m| m.id == id);
    // How a matchmaking server sees its relay nodes: only from the one the admin made `mm`.
    if let (Some(nodes), Some(m)) = (nodes, me) {
        if m.role == Role::Mm {
            let views: Vec<NodeView> = nodes
                .into_iter()
                .map(|n| NodeView {
                    id: n.id,
                    up: n.up,
                    protocol: n.protocol,
                    flaps: n.flaps,
                })
                .collect();
            if let Err(e) = app.store.mm_view(&id, &views, now) {
                eprintln!("couldn't keep {id}'s view of its relay nodes: {e}");
            }
        }
    }
    let update = me.and_then(|m| rollout::update_for(&rollout, m, &members, now));
    match update {
        Some(version) => (StatusCode::OK, Json(json!({ "update": { "version": version, "rollback": rollout.rollback } }))),
        None => (StatusCode::OK, Json(json!({}))),
    }
}

#[cfg(test)]
mod tests {
    use axum::body::to_bytes;
    use axum::http::Request;
    use tower::ServiceExt as _;

    use super::*;
    use crate::rollout::Stage;
    use crate::store::Setting;

    /// Behind a proxy on this machine.
    const PROXY: &str = "127.0.0.1";
    /// Where requests come from unless a test says.
    const SOMEONE: &str = "203.0.113.1";

    fn app() -> (Arc<App>, String) {
        let store = Store::memory().unwrap();
        let token = store.new_join_token().unwrap();
        (App::with_clock(store, Trusted::parse(PROXY).unwrap(), || 1_000_000), token)
    }

    async fn call(app: &Arc<App>, path: &str, secret: Option<&str>, body: &str) -> (StatusCode, Value) {
        call_from(app, SOMEONE, None, path, secret, body).await
    }

    /// A request from `peer`, with `X-Forwarded-For: forwarded` if given.
    async fn call_from(app: &Arc<App>, peer: &str, forwarded: Option<&str>, path: &str, secret: Option<&str>, body: &str) -> (StatusCode, Value) {
        let peer = SocketAddr::new(peer.parse().unwrap(), 40000);
        let mut req = Request::builder().method("POST").uri(path).extension(ConnectInfo(peer));
        if let Some(f) = forwarded {
            req = req.header("x-forwarded-for", f);
        }
        if let Some(s) = secret {
            req = req.header("authorization", format!("Bearer {s}"));
        }
        let res = router(app.clone()).oneshot(req.body(Body::from(body.to_owned())).unwrap()).await.unwrap();
        let status = res.status();
        let bytes = to_bytes(res.into_body(), 1 << 20).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }

    async fn joined(app: &Arc<App>, token: &str, id: &str) -> String {
        let (s, v) = call(app, "/v1/join", None, &json!({"token": token, "server_id": id}).to_string()).await;
        assert_eq!(s, StatusCode::OK, "{v}");
        v["secret"].as_str().unwrap().to_owned()
    }

    fn beat(version: &str, players: u32) -> String {
        json!({"version": version, "auto_update": true, "players_online": players}).to_string()
    }

    #[tokio::test]
    async fn joining_needs_the_token_and_a_taken_id_needs_its_secret() {
        let (app, token) = app();
        assert_eq!(
            call(&app, "/v1/join", None, &json!({"token": "x", "server_id": "eu1"}).to_string()).await.0,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            call(&app, "/v1/join", None, &json!({"token": token, "server_id": "a b"}).to_string()).await.0,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(call(&app, "/v1/join", None, "nonsense").await.0, StatusCode::BAD_REQUEST);
        let secret = joined(&app, &token, "eu1").await;
        let again = json!({"token": token, "server_id": "eu1"}).to_string();
        assert_eq!(call(&app, "/v1/join", None, &again).await.0, StatusCode::CONFLICT);
        let (s, v) = call(&app, "/v1/join", Some(&secret), &again).await;
        assert_eq!(s, StatusCode::OK);
        let rotated = v["secret"].as_str().unwrap().to_owned();
        assert_ne!(rotated, secret);
        // Silent or not, a wrong secret with the token is refused; after an admin's reset, the
        // token joins it once.
        assert_eq!(call(&app, "/v1/join", Some(&secret), &again).await.0, StatusCode::CONFLICT);
        assert!(app.store.reset_server("eu1").unwrap());
        assert_eq!(call(&app, "/v1/heartbeat", Some(&rotated), &beat("0.1.9", 0)).await.0, StatusCode::UNAUTHORIZED);
        let (s, v) = call(&app, "/v1/join", Some(&rotated), &again).await;
        assert_eq!(s, StatusCode::OK, "{v}");
        assert_eq!(call(&app, "/v1/join", None, &again).await.0, StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn wrong_tokens_are_limited_but_a_right_one_always_joins() {
        let (app, token) = app();
        for _ in 0..JOINS_PER_MINUTE {
            assert_eq!(
                call(&app, "/v1/join", None, &json!({"token": "x", "server_id": "a"}).to_string()).await.0,
                StatusCode::FORBIDDEN
            );
        }
        assert_eq!(
            call(&app, "/v1/join", None, &json!({"token": "x", "server_id": "a"}).to_string()).await.0,
            StatusCode::TOO_MANY_REQUESTS
        );
        let secret = joined(&app, &token, "eu1").await;
        assert!(!secret.is_empty(), "junk from elsewhere doesn't keep a real server out");
    }

    #[tokio::test]
    async fn a_pinned_member_is_taken_only_from_its_address() {
        let (app, token) = app();
        let secret = joined(&app, &token, "seoul").await;
        app.store.set("seoul", &Setting::PinnedIp(Some("198.51.100.7".parse().unwrap()))).unwrap();
        let beat_via = |peer: &'static str, forwarded: Option<&'static str>| {
            app.last_beat.lock().unwrap().clear();
            let (app, secret) = (&app, &secret);
            async move { call_from(app, peer, forwarded, "/v1/heartbeat", Some(secret), &beat("0.1.9", 0)).await.0 }
        };
        assert_eq!(beat_via("198.51.100.7", None).await, StatusCode::OK, "straight");
        assert_eq!(beat_via(PROXY, Some("198.51.100.7")).await, StatusCode::OK, "through the proxy");
        assert_eq!(beat_via(SOMEONE, None).await, StatusCode::FORBIDDEN, "its secret, from elsewhere");
        assert_eq!(beat_via(SOMEONE, Some("198.51.100.7")).await, StatusCode::FORBIDDEN, "claiming the address itself");
        assert_eq!(beat_via(PROXY, None).await, StatusCode::FORBIDDEN, "the proxy's own address isn't the member's");
        // After a reset, the token joins it again only from that address too.
        app.store.reset_server("seoul").unwrap();
        let ask = json!({"token": token, "server_id": "seoul"}).to_string();
        assert_eq!(call_from(&app, SOMEONE, None, "/v1/join", None, &ask).await.0, StatusCode::FORBIDDEN);
        assert_eq!(call_from(&app, PROXY, Some("198.51.100.7"), "/v1/join", None, &ask).await.0, StatusCode::OK);
        // A member on the coordinator's own machine is pinned to loopback.
        let eu1 = joined(&app, &token, "eu1").await;
        app.store.set("eu1", &Setting::PinnedIp(Some("127.0.0.1".parse().unwrap()))).unwrap();
        assert_eq!(call_from(&app, PROXY, None, "/v1/heartbeat", Some(&eu1), &beat("0.1.9", 0)).await.0, StatusCode::OK);
        app.last_beat.lock().unwrap().clear();
        assert_eq!(
            call_from(&app, PROXY, Some("198.51.100.9"), "/v1/heartbeat", Some(&eu1), &beat("0.1.9", 0)).await.0,
            StatusCode::FORBIDDEN
        );
    }

    #[tokio::test]
    async fn a_member_reports_relay_ports_but_cant_set_what_it_is() {
        let (app, token) = app();
        let secret = joined(&app, &token, "seoul").await;
        app.store.set("seoul", &Setting::Role(Role::Relay)).unwrap();
        app.store.with_rollout(|r| rollout::release_found(r, "0.2.0", 1_000_000 - rollout::QUIET_WAIT)).unwrap();
        let claims = json!({"version": "0.1.9", "players_online": 0, "relay_ports_in_use": 2, "auto_update": true,
                            "role": "mm", "enabled": true, "region": "eu", "pinned_ip": "203.0.113.1"});
        let (s, v) = call(&app, "/v1/heartbeat", Some(&secret), &claims.to_string()).await;
        assert_eq!((s, v), (StatusCode::OK, json!({})), "ports in use on a relay: not told, even long into the rollout");
        let m = &app.store.members().unwrap()[0];
        assert_eq!(
            (m.role, m.enabled, m.region.as_deref(), m.pinned_ip.as_deref(), m.relay_ports),
            (Role::Relay, false, None, None, 2)
        );
        app.last_beat.lock().unwrap().clear();
        let (_, v) = call(&app, "/v1/heartbeat", Some(&secret), &beat("0.1.9", 0)).await;
        assert_eq!(
            v,
            json!({"update": {"version": "0.2.0", "rollback": false}}),
            "an older server that doesn't say has none in use"
        );
        app.last_beat.lock().unwrap().clear();
        let too_many = json!({"version": "0.1.9", "relay_ports_in_use": 70_000}).to_string();
        assert_eq!(call(&app, "/v1/heartbeat", Some(&secret), &too_many).await.0, StatusCode::BAD_REQUEST);
    }

    /// A relay node's heartbeat, as `federation.rs` sends it.
    fn relay_beat(version: &str, ports_in_use: u32) -> String {
        json!({"version": version, "auto_update": true, "players_online": ports_in_use, "relay_ports_in_use": ports_in_use,
               "role": "relay", "protocol": 1})
        .to_string()
    }

    #[tokio::test]
    async fn relays_are_told_first_and_the_matchmaking_server_once_they_run_it() {
        let (app, token) = app();
        let (mm, relay) = (joined(&app, &token, "eu1").await, joined(&app, &token, "seoul").await);
        app.store.set("eu1", &Setting::Role(Role::Mm)).unwrap();
        app.store.set("seoul", &Setting::Role(Role::Relay)).unwrap();
        let beat_as = |secret: &str, body: String| {
            app.last_beat.lock().unwrap().clear();
            let (app, secret) = (&app, secret.to_owned());
            async move { call(app, "/v1/heartbeat", Some(&secret), &body).await }
        };
        assert_eq!(beat_as(&relay, relay_beat("0.1.9", 0)).await.0, StatusCode::OK);
        app.store.with_rollout(|r| rollout::release_found(r, "0.2.0", 1_000_000)).unwrap();
        let told = json!({"update": {"version": "0.2.0", "rollback": false}});
        assert_eq!(beat_as(&mm, beat("0.1.9", 0)).await.1, json!({}), "the matchmaking server waits for its relay");
        assert_eq!(beat_as(&relay, relay_beat("0.1.9", 1)).await.1, json!({}), "a match goes through the relay");
        assert_eq!(beat_as(&relay, relay_beat("0.1.9", 0)).await.1, told, "empty: told");
        assert_eq!(beat_as(&mm, beat("0.1.9", 0)).await.1, json!({}), "the relay hasn't moved yet");
        assert_eq!(beat_as(&relay, relay_beat("0.2.0", 0)).await.1, json!({}));
        assert_eq!(beat_as(&mm, beat("0.1.9", 0)).await.1, told, "its relay runs it: now the matchmaking server");
    }

    #[tokio::test]
    async fn what_a_server_says_it_is_and_the_matchmaking_servers_view_are_only_shown() {
        let (app, token) = app();
        let (mm, relay, other) = (joined(&app, &token, "eu1").await, joined(&app, &token, "seoul").await, joined(&app, &token, "x").await);
        app.store.set("eu1", &Setting::Role(Role::Mm)).unwrap();
        app.store.set("seoul", &Setting::Role(Role::Relay)).unwrap();
        assert_eq!(call(&app, "/v1/heartbeat", Some(&relay), &relay_beat("0.1.9", 0)).await.0, StatusCode::OK);
        let view = |up: bool, flaps: Option<u64>| {
            let mut node = json!({"id": "seoul", "up": up, "protocol": 1});
            if let Some(flaps) = flaps {
                node["flaps"] = json!(flaps);
            }
            json!({"version": "0.1.9", "relay_nodes": [node]}).to_string()
        };
        // From a member that isn't the matchmaking server: not kept.
        assert_eq!(call(&app, "/v1/heartbeat", Some(&other), &view(false, Some(1))).await.0, StatusCode::OK);
        let seoul = |app: &Arc<App>| app.store.members().unwrap().into_iter().find(|m| m.id == "seoul").unwrap();
        assert_eq!(seoul(&app).link, None);
        assert_eq!(call(&app, "/v1/heartbeat", Some(&mm), &view(true, Some(38))).await.0, StatusCode::OK);
        let s = seoul(&app);
        assert_eq!((s.role, s.role_seen, s.protocol), (Role::Relay, Some(Role::Relay), Some(1)));
        assert_eq!(s.link.map(|l| (l.up, l.protocol, l.flaps)), Some((true, Some(1), 38)));
        // A matchmaking server from before flap counts says none; the count reads as zero.
        app.last_beat.lock().unwrap().clear();
        assert_eq!(call(&app, "/v1/heartbeat", Some(&mm), &view(true, None)).await.0, StatusCode::OK);
        assert_eq!(seoul(&app).link.map(|l| l.flaps), Some(0));
        // The most nodes fit a body; more, or a bad id or role, are refused.
        app.last_beat.lock().unwrap().clear();
        let many: Vec<Value> = (0..MAX_NODES)
            .map(|i| json!({"id": format!("{}{i:02}", "n".repeat(62)), "up": true, "protocol": 65_535, "flaps": MAX_FLAPS}))
            .collect();
        let full = json!({"version": "v".repeat(32), "auto_update": true, "players_online": 100_000, "relay_ports_in_use": 65_535,
                          "role": "relay", "protocol": 65_535, "relay_nodes": many,
                          "updater": {"state": "rolled-back", "version": "v".repeat(32), "at": 1_999_999_999}})
        .to_string();
        assert!(full.len() <= MAX_BODY, "{} bytes", full.len());
        assert_eq!(call(&app, "/v1/heartbeat", Some(&mm), &full).await.0, StatusCode::OK);
        for bad in [
            json!({"version": "0.1.9", "relay_nodes": (0..=MAX_NODES).map(|i| json!({"id": format!("n{i}"), "up": true})).collect::<Vec<_>>()}),
            json!({"version": "0.1.9", "relay_nodes": [{"id": "a b", "up": true}]}),
            json!({"version": "0.1.9", "relay_nodes": [{"id": "seoul", "up": true, "flaps": MAX_FLAPS + 1}]}),
            json!({"version": "0.1.9", "role": "admin"}),
        ] {
            app.last_beat.lock().unwrap().clear();
            assert_eq!(call(&app, "/v1/heartbeat", Some(&mm), &bad.to_string()).await.0, StatusCode::BAD_REQUEST, "{bad}");
        }
    }

    #[tokio::test]
    async fn the_join_limit_goes_by_the_address_a_trusted_proxy_gives() {
        let (app, _) = app();
        let junk = json!({"token": "x", "server_id": "a"}).to_string();
        let via = |forwarded: &'static str| {
            let (app, junk) = (&app, &junk);
            async move { call_from(app, PROXY, Some(forwarded), "/v1/join", None, junk).await.0 }
        };
        for _ in 0..JOINS_PER_MINUTE {
            assert_eq!(via("198.51.100.7").await, StatusCode::FORBIDDEN);
        }
        assert_eq!(via("198.51.100.7").await, StatusCode::TOO_MANY_REQUESTS);
        // Another client behind the same proxy isn't held up by the first.
        assert_eq!(via("198.51.100.8").await, StatusCode::FORBIDDEN);
        // A client that claims its own address in the header, from outside, is itself.
        for _ in 0..JOINS_PER_MINUTE {
            assert_eq!(call_from(&app, SOMEONE, Some("198.51.100.9"), "/v1/join", None, &junk).await.0, StatusCode::FORBIDDEN);
        }
        assert_eq!(
            call_from(&app, SOMEONE, Some("198.51.100.10"), "/v1/join", None, &junk).await.0,
            StatusCode::TOO_MANY_REQUESTS
        );
        assert_eq!(via("198.51.100.9").await, StatusCode::FORBIDDEN, "the address it claimed wasn't counted");
        // A proxy's header that names no address is refused, not taken as the proxy's own.
        assert_eq!(via("198.51.100.7, unknown").await, StatusCode::BAD_REQUEST);
        // The minute over, it's answered again.
        app.joins.lock().unwrap().values_mut().for_each(|t| t.iter_mut().for_each(|t| *t -= 60));
        assert_eq!(via("198.51.100.7").await, StatusCode::FORBIDDEN);
        assert!(app.joins.lock().unwrap().len() == 1, "old counts are dropped");
    }

    #[tokio::test]
    async fn a_heartbeat_needs_a_members_secret_and_a_sane_body() {
        let (app, token) = app();
        let secret = joined(&app, &token, "eu1").await;
        assert_eq!(call(&app, "/v1/heartbeat", None, &beat("0.1.9", 0)).await.0, StatusCode::UNAUTHORIZED);
        assert_eq!(call(&app, "/v1/heartbeat", Some("nope"), &beat("0.1.9", 0)).await.0, StatusCode::UNAUTHORIZED);
        // The wrong secret is refused before its body is read: a huge one doesn't matter.
        assert_eq!(call(&app, "/v1/heartbeat", Some("nope"), &"x".repeat(1 << 20)).await.0, StatusCode::UNAUTHORIZED);
        assert_eq!(call(&app, "/v1/heartbeat", Some(&secret), &"x".repeat(1 << 16)).await.0, StatusCode::PAYLOAD_TOO_LARGE);
        app.last_beat.lock().unwrap().clear();
        let (s, v) = call(&app, "/v1/heartbeat", Some(&secret), &beat("0.1.9", 3)).await;
        assert_eq!((s, v), (StatusCode::OK, json!({})));
        let m = &app.store.members().unwrap()[0];
        assert_eq!((m.version.as_str(), m.players, m.auto_update), ("0.1.9", 3, true));
        let bad = json!({"version": "0.1.9; drop", "players_online": 1}).to_string();
        // Heartbeats come a few seconds apart at least.
        assert_eq!(call(&app, "/v1/heartbeat", Some(&secret), &bad).await.0, StatusCode::TOO_MANY_REQUESTS);
    }

    #[tokio::test]
    async fn what_a_server_says_is_checked_before_its_kept() {
        let bad = [
            json!({"version": "0.1.9; drop table", "players_online": 1}),
            json!({"version": "0.1.9", "players_online": 99_999_999}),
            json!({"version": "0.1.9", "updater": {"state": "exploded", "version": "0.2.0"}}),
            json!({"version": "0.1.9", "updater": {"state": "ok", "version": "../x"}}),
            json!({"players_online": 1}),
        ];
        for b in bad {
            let (app, token) = app();
            let secret = joined(&app, &token, "eu1").await;
            assert_eq!(call(&app, "/v1/heartbeat", Some(&secret), &b.to_string()).await.0, StatusCode::BAD_REQUEST, "{b}");
            assert_eq!(app.store.members().unwrap()[0].version, "", "{b}: nothing kept");
        }
    }

    #[tokio::test]
    async fn the_answer_names_a_release_when_the_rollout_says_to_go() {
        let (app, token) = app();
        let secret = joined(&app, &token, "eu1").await;
        // Nothing to roll out yet.
        assert_eq!(call(&app, "/v1/heartbeat", Some(&secret), &beat("0.1.9", 0)).await.1, json!({}));
        // A release: told at the next heartbeat.
        app.store.with_rollout(|r| rollout::release_found(r, "0.2.0", 1_000_000)).unwrap();
        app.last_beat.lock().unwrap().clear();
        let (_, v) = call(&app, "/v1/heartbeat", Some(&secret), &beat("0.1.9", 0)).await;
        assert_eq!(v, json!({"update": {"version": "0.2.0", "rollback": false}}));
        // Busy: not told until it's quiet (or long enough).
        app.last_beat.lock().unwrap().clear();
        assert_eq!(call(&app, "/v1/heartbeat", Some(&secret), &beat("0.1.9", 4)).await.1, json!({}));
        // Paused: nobody is told.
        app.store.with_rollout(|r| r.paused = true).unwrap();
        app.last_beat.lock().unwrap().clear();
        assert_eq!(call(&app, "/v1/heartbeat", Some(&secret), &beat("0.1.9", 0)).await.1, json!({}));
        assert_eq!(app.store.rollout().unwrap().stage, Stage::Rolling);
    }

    #[tokio::test]
    async fn a_server_whose_updater_failed_is_told_again_after_a_retry() {
        let (app, token) = app();
        let secret = joined(&app, &token, "eu1").await;
        app.store.with_rollout(|r| rollout::release_found(r, "0.2.0", 1_000_000)).unwrap();
        let failed = |at: i64| json!({"version": "0.1.9", "auto_update": true, "players_online": 0, "updater": {"state": "failed", "version": "0.2.0", "at": at}});
        let told = json!({"update": {"version": "0.2.0", "rollback": false}});
        let beat_with = |body: serde_json::Value| {
            app.last_beat.lock().unwrap().clear();
            let (app, secret) = (&app, &secret);
            async move { call(app, "/v1/heartbeat", Some(secret), &body.to_string()).await.1 }
        };
        assert_eq!(beat_with(failed(500)).await, json!({}), "its updater refused 0.2.0: not told again");
        assert_eq!(app.store.retry(Some("eu1")).unwrap(), 1);
        assert_eq!(beat_with(failed(500)).await, told, "that failure is set aside by the retry");
        assert_eq!(beat_with(failed(900)).await, json!({}), "a new failure after it counts again");
    }
}
