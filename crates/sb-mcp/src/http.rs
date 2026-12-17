//! MCP over Streamable HTTP (protocol revisions 2025-03-26 to 2025-11-25), next to stdio, for
//! agent frameworks that run elsewhere or connect by URL.
//!
//! One endpoint, `/mcp`:
//! - `POST` carries one JSON-RPC message. `initialize` starts a session and its reply carries
//!   `MCP-Session-Id`; every later request must send it back (400 without, 404 once the session
//!   is gone). A request is answered with one JSON object; a notification or response with 202.
//! - `GET` opens the session's Server-Sent Events stream: resource subscriptions
//!   (`notifications/resources/updated`) arrive there. One stream per session at a time;
//!   updates wait in the session until a stream is open.
//! - `DELETE` ends the session.
//!
//! Each session is its own [`Session`]: its own active sub-account, notes and subscriptions,
//! signing with the same key (one paper account, as with stdio).
//!
//! Safety: it binds loopback unless told otherwise, refuses to bind anything else without a
//! bearer token, checks `Authorization: Bearer` on every request when a token is set, and
//! refuses a browser `Origin` that is not loopback (DNS rebinding) unless a token is set.

use std::collections::HashMap;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use futures_util::stream::{self, Stream};
use serde_json::{Value, json};
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

use crate::{McpConfig, PROTOCOL_VERSIONS, Session};

/// The MCP endpoint's path.
pub const ENDPOINT: &str = "/mcp";
const SESSION_HEADER: &str = "mcp-session-id";
const VERSION_HEADER: &str = "mcp-protocol-version";
/// A session nobody has used for this long is ended.
const IDLE: Duration = Duration::from_secs(30 * 60);
/// At most this many sessions; the least recently used goes first.
const MAX_SESSIONS: usize = 256;

/// How to serve MCP over HTTP.
#[derive(Debug, Clone)]
pub struct HttpConfig {
    pub listen: SocketAddr,
    /// Required as `Authorization: Bearer <token>` on every request when set. Mandatory when
    /// `listen` is not a loopback address.
    pub token: Option<String>,
}

struct HttpSession {
    session: Session,
    /// Notifications waiting for (or flowing to) the GET stream.
    outbox: Arc<tokio::sync::Mutex<UnboundedReceiver<Value>>>,
    last_used: Mutex<Instant>,
    next_event: AtomicU64,
}

struct Shared {
    cfg: McpConfig,
    token: Option<String>,
    sessions: Mutex<HashMap<String, Arc<HttpSession>>>,
}

/// Serves MCP on `http://<listen>/mcp` until the process ends. Calls `ready` with the bound
/// address (useful with port 0).
pub async fn serve_http(
    cfg: McpConfig,
    http: HttpConfig,
    ready: impl FnOnce(SocketAddr),
) -> Result<(), String> {
    if !http.listen.ip().is_loopback() && http.token.as_deref().is_none_or(str::is_empty) {
        return Err(format!(
            "refusing to serve MCP on {} without a token: anyone who can reach it could trade \
             this account. Set --http-token (or SHADOWBOOK_MCP_TOKEN), or bind 127.0.0.1",
            http.listen
        ));
    }
    // Checked once here so a bad key fails at start, not at the first initialize.
    Session::new(cfg.clone())?;
    let shared = Arc::new(Shared {
        cfg,
        token: http.token.filter(|t| !t.is_empty()),
        sessions: Mutex::new(HashMap::new()),
    });
    let app = Router::new()
        .route(ENDPOINT, post(on_post).get(on_get).delete(on_delete))
        .with_state(shared);
    let listener = tokio::net::TcpListener::bind(http.listen)
        .await
        .map_err(|e| format!("{}: {e}", http.listen))?;
    ready(listener.local_addr().map_err(|e| e.to_string())?);
    axum::serve(listener, app).await.map_err(|e| e.to_string())
}

fn rpc_status(status: StatusCode, code: i64, message: &str) -> Response {
    // JSON-RPC errors at the HTTP level carry no id.
    let body = json!({"jsonrpc": "2.0", "error": {"code": code, "message": message}});
    (
        status,
        [(header::CONTENT_TYPE, "application/json")],
        body.to_string(),
    )
        .into_response()
}

/// Bearer token and Origin checks shared by every method.
fn guard(shared: &Shared, headers: &HeaderMap) -> Result<(), Box<Response>> {
    if let Some(token) = &shared.token {
        let given = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "));
        if !given.is_some_and(|g| constant_time_eq(g.as_bytes(), token.as_bytes())) {
            let mut r = rpc_status(
                StatusCode::UNAUTHORIZED,
                -32001,
                "missing or wrong bearer token",
            );
            r.headers_mut()
                .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
            return Err(Box::new(r));
        }
        return Ok(());
    }
    // Without a token the server is loopback-only; a web page on another origin must not be
    // able to drive it through the browser (DNS rebinding).
    if let Some(origin) = headers.get(header::ORIGIN) {
        let ok = origin.to_str().ok().is_some_and(loopback_origin);
        if !ok {
            return Err(Box::new(rpc_status(
                StatusCode::FORBIDDEN,
                -32001,
                "origin not allowed",
            )));
        }
    }
    Ok(())
}

fn loopback_origin(origin: &str) -> bool {
    let Some(rest) = origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"))
    else {
        return false;
    };
    let host = if let Some(v6) = rest.strip_prefix('[') {
        v6.split(']').next().unwrap_or("")
    } else {
        rest.split(':').next().unwrap_or("")
    };
    matches!(host, "localhost" | "127.0.0.1" | "::1")
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn new_session_id() -> Result<String, String> {
    let mut b = [0u8; 16];
    getrandom::fill(&mut b).map_err(|e| format!("no randomness: {e}"))?;
    Ok(crate::hex(&b))
}

/// The session a request names: 400 without the header, 404 for an unknown or ended one.
fn find(shared: &Shared, headers: &HeaderMap) -> Result<Arc<HttpSession>, Box<Response>> {
    let Some(id) = headers.get(SESSION_HEADER).and_then(|v| v.to_str().ok()) else {
        return Err(Box::new(rpc_status(
            StatusCode::BAD_REQUEST,
            -32600,
            "missing MCP-Session-Id: send initialize first and repeat the id it returns",
        )));
    };
    let found = shared.sessions.lock().expect("sessions").get(id).cloned();
    match found {
        Some(s) => {
            *s.last_used.lock().expect("clock") = Instant::now();
            Ok(s)
        }
        None => Err(Box::new(rpc_status(
            StatusCode::NOT_FOUND,
            -32600,
            "unknown or ended session: initialize again",
        ))),
    }
}

/// Ends idle sessions and, past the cap, the least recently used.
fn evict(shared: &Shared) {
    let mut sessions = shared.sessions.lock().expect("sessions");
    let now = Instant::now();
    sessions.retain(|_, s| now.duration_since(*s.last_used.lock().expect("clock")) < IDLE);
    while sessions.len() >= MAX_SESSIONS {
        let oldest = sessions
            .iter()
            .min_by_key(|(_, s)| *s.last_used.lock().expect("clock"))
            .map(|(k, _)| k.clone());
        match oldest {
            Some(k) => sessions.remove(&k),
            None => break,
        };
    }
}

async fn on_post(State(shared): State<Arc<Shared>>, headers: HeaderMap, body: Bytes) -> Response {
    if let Err(r) = guard(&shared, &headers) {
        return *r;
    }
    let msg: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            return rpc_status(
                StatusCode::BAD_REQUEST,
                -32700,
                &format!("parse error: {e}"),
            );
        }
    };
    if !msg.is_object() {
        return rpc_status(
            StatusCode::BAD_REQUEST,
            -32600,
            "one JSON-RPC message per POST (batches are not supported)",
        );
    }
    let is_request = msg.get("id").is_some_and(|id| !id.is_null()) && msg.get("method").is_some();

    if msg["method"] == "initialize" {
        if !is_request {
            return rpc_status(StatusCode::BAD_REQUEST, -32600, "initialize needs an id");
        }
        let session = match Session::new(shared.cfg.clone()) {
            Ok(s) => s,
            Err(e) => return rpc_status(StatusCode::INTERNAL_SERVER_ERROR, -32603, &e),
        };
        let (sink, outbox) = unbounded_channel();
        session.watch.set_sink(sink);
        let reply = session.handle(&msg).await;
        let id = match new_session_id() {
            Ok(id) => id,
            Err(e) => return rpc_status(StatusCode::INTERNAL_SERVER_ERROR, -32603, &e),
        };
        evict(&shared);
        shared.sessions.lock().expect("sessions").insert(
            id.clone(),
            Arc::new(HttpSession {
                session,
                outbox: Arc::new(tokio::sync::Mutex::new(outbox)),
                last_used: Mutex::new(Instant::now()),
                next_event: AtomicU64::new(1),
            }),
        );
        let mut r = json_reply(reply);
        if let Ok(v) = HeaderValue::from_str(&id) {
            r.headers_mut().insert(SESSION_HEADER, v);
        }
        return r;
    }

    let s = match find(&shared, &headers) {
        Ok(s) => s,
        Err(r) => return *r,
    };
    if let Some(v) = headers.get(VERSION_HEADER) {
        let known = v
            .to_str()
            .ok()
            .is_some_and(|v| PROTOCOL_VERSIONS.contains(&v));
        if !known {
            return rpc_status(
                StatusCode::BAD_REQUEST,
                -32600,
                &format!(
                    "unsupported MCP-Protocol-Version; this server speaks {PROTOCOL_VERSIONS:?}"
                ),
            );
        }
    }
    let reply = s.session.handle(&msg).await;
    if !is_request {
        // A notification, or a response to a request we never send.
        return StatusCode::ACCEPTED.into_response();
    }
    json_reply(reply)
}

fn json_reply(reply: Option<Value>) -> Response {
    match reply {
        Some(v) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/json")],
            v.to_string(),
        )
            .into_response(),
        None => StatusCode::ACCEPTED.into_response(),
    }
}

async fn on_get(State(shared): State<Arc<Shared>>, headers: HeaderMap) -> Response {
    if let Err(r) = guard(&shared, &headers) {
        return *r;
    }
    let accepts_sse = headers
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|a| a.contains("text/event-stream") || a.contains("*/*"));
    if !accepts_sse {
        return rpc_status(
            StatusCode::NOT_ACCEPTABLE,
            -32600,
            "GET opens the notification stream: send Accept: text/event-stream",
        );
    }
    let s = match find(&shared, &headers) {
        Ok(s) => s,
        Err(r) => return *r,
    };
    // One stream per session: every notification goes to exactly one stream.
    let Ok(outbox) = s.outbox.clone().try_lock_owned() else {
        return rpc_status(
            StatusCode::CONFLICT,
            -32600,
            "this session already has an open notification stream",
        );
    };
    let events = notifications(outbox, s);
    Sse::new(events)
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
        .into_response()
}

fn notifications(
    outbox: tokio::sync::OwnedMutexGuard<UnboundedReceiver<Value>>,
    s: Arc<HttpSession>,
) -> impl Stream<Item = Result<Event, Infallible>> {
    stream::unfold((outbox, s), |(mut outbox, s)| async move {
        let msg = outbox.recv().await?;
        let id = s.next_event.fetch_add(1, Ordering::Relaxed);
        let event = Event::default()
            .event("message")
            .id(id.to_string())
            .data(msg.to_string());
        Some((Ok(event), (outbox, s)))
    })
}

async fn on_delete(State(shared): State<Arc<Shared>>, headers: HeaderMap) -> Response {
    if let Err(r) = guard(&shared, &headers) {
        return *r;
    }
    let s = match find(&shared, &headers) {
        Ok(s) => s,
        Err(r) => return *r,
    };
    s.session.watch.stop();
    let id = headers
        .get(SESSION_HEADER)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    shared.sessions.lock().expect("sessions").remove(&id);
    StatusCode::NO_CONTENT.into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origins() {
        for ok in [
            "http://localhost:6274",
            "http://127.0.0.1",
            "https://[::1]:8443",
        ] {
            assert!(loopback_origin(ok), "{ok}");
        }
        for bad in [
            "http://evil.example",
            "http://localhost.evil.example",
            "null",
            "http://127.0.0.1.nip.io",
        ] {
            assert!(!loopback_origin(bad), "{bad}");
        }
    }
}
