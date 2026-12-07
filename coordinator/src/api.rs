//! What member servers talk to, over HTTPS behind a reverse proxy (this listens on loopback).
//!
//! - `POST /v1/join` with `{"token", "server_id"}`: the join token makes a new member and gives
//!   its secret, `{"secret"}`, shown once. Joining again with an id that exists needs that server's
//!   current secret as `Authorization: Bearer` (it gets a new one), or an admin's `reset-server`
//!   since, so the token alone can't take a member over.
//! - `POST /v1/heartbeat` with `Authorization: Bearer <secret>` and `{"version", "auto_update",
//!   "players_online", "updater": {"state", "version", "at"}}`: every 30 seconds or so. The answer is
//!   `{}`, or `{"update": {"version": "0.2.0", "rollback": false}}` when the server should move to
//!   that release (it passes it to its root updater, which checks the release against the release
//!   key: this only says which and when).
//!
//! The secret is checked before a body is read, bodies are small, and everything a server says is
//! checked for shape before it's kept.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;

use axum::body::Body;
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

use crate::rollout;
use crate::rollout::Updater;
use crate::store::JoinError;
use crate::store::Report;
use crate::store::Store;

/// The biggest body taken: a join or a heartbeat is a few hundred bytes.
const MAX_BODY: usize = 4096;
/// Wrong-token joins answered a minute, all together. The token is 256 random bits, so guessing
/// it can't work; this only keeps junk cheap. A join with the right token is never counted, so
/// whoever sends junk can't stop a real server from joining.
const JOINS_PER_MINUTE: usize = 10;
/// A server's heartbeats come this far apart at least (seconds).
const MIN_GAP: i64 = 5;

pub struct App {
    pub store: Store,
    joins: Mutex<Vec<i64>>,
    last_beat: Mutex<HashMap<String, i64>>,
    clock: fn() -> i64,
}

impl App {
    #[must_use]
    pub fn new(store: Store) -> Arc<Self> {
        Self::with_clock(store, crate::now)
    }

    #[must_use]
    pub fn with_clock(store: Store, clock: fn() -> i64) -> Arc<Self> {
        Arc::new(Self {
            store,
            joins: Mutex::default(),
            last_beat: Mutex::default(),
            clock,
        })
    }
}

pub fn router(app: Arc<App>) -> Router {
    Router::new().route("/v1/join", post(join)).route("/v1/heartbeat", post(heartbeat)).with_state(app)
}

type Reply = (StatusCode, Json<Value>);

fn error(status: StatusCode, why: &str) -> Reply {
    (status, Json(json!({ "error": why })))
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
    let current = bearer(req.headers()).map(str::to_owned);
    let bytes = match body(req.into_body()).await {
        Ok(b) => b,
        Err(e) => return e,
    };
    let Ok(ask) = serde_json::from_slice::<JoinAsk>(&bytes) else {
        return error(StatusCode::BAD_REQUEST, "send {\"token\", \"server_id\"}");
    };
    if !app.store.is_join_token(&ask.token) {
        let mut joins = app.joins.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        joins.retain(|t| now - t < 60);
        if joins.len() >= JOINS_PER_MINUTE {
            return error(StatusCode::TOO_MANY_REQUESTS, "too many wrong tokens: try again in a minute");
        }
        joins.push(now);
        return error(StatusCode::FORBIDDEN, "that isn't this network's join token");
    }
    match app.store.join(&ask.token, &ask.server_id, current.as_deref(), now) {
        Ok(secret) => (StatusCode::OK, Json(json!({ "secret": secret }))),
        Err(JoinError::Token) => error(StatusCode::FORBIDDEN, "that isn't this network's join token"),
        Err(JoinError::Taken) => error(
            StatusCode::CONFLICT,
            "that server id is in use: a server joins again with its own secret, or once the network's admin has reset it (reset-server)",
        ),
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
    #[serde(default)]
    updater: Option<UpdaterIn>,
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
    // Who it is, before any of the body is read.
    let Some(id) = bearer(req.headers()).and_then(|s| app.store.server_for(s)) else {
        return error(StatusCode::UNAUTHORIZED, "not a member: join first");
    };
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
    if !version_ok(&beat.version) || beat.players_online > 100_000 {
        return error(StatusCode::BAD_REQUEST, "that version or player count isn't one a server has");
    }
    let report = Report {
        version: &beat.version,
        auto_update: beat.auto_update,
        players: beat.players_online,
        updater: updater.as_ref(),
    };
    if app.store.heartbeat(&id, &report, now).is_err() {
        return error(StatusCode::INTERNAL_SERVER_ERROR, "couldn't keep that");
    }
    let (rollout, members) = match (app.store.rollout(), app.store.members()) {
        (Ok(r), Ok(m)) => (r, m),
        _ => return error(StatusCode::INTERNAL_SERVER_ERROR, "couldn't read the rollout"),
    };
    let update = members.iter().find(|m| m.id == id).and_then(|m| rollout::update_for(&rollout, m, now));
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

    fn app() -> (Arc<App>, String) {
        let store = Store::memory().unwrap();
        let token = store.new_join_token().unwrap();
        (App::with_clock(store, || 1_000_000), token)
    }

    async fn call(app: &Arc<App>, path: &str, secret: Option<&str>, body: &str) -> (StatusCode, Value) {
        let mut req = Request::builder().method("POST").uri(path);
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
