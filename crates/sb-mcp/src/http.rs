//! MCP over Streamable HTTP, next to stdio, for agent frameworks that run elsewhere or connect
//! by URL. One endpoint, `/mcp`, speaks both protocol eras; each POST picks its era.
//!
//! Stateless (2026-07-28): a request whose `params._meta` (or `MCP-Protocol-Version` header)
//! names that revision needs no session. The `MCP-Protocol-Version`, `Mcp-Method` and, for
//! `tools/call`, `prompts/get` and `resources/read`, `Mcp-Name` headers must match the body
//! (400, `HeaderMismatch` -32020, otherwise); an unknown revision gets 400 with
//! `UnsupportedProtocolVersionError` (-32022) listing the ones this server speaks, and an
//! unknown method 404. `subscriptions/listen` answers with a Server-Sent Events stream that
//! stays open: its acknowledgment first, then resource updates tagged with the request's id.
//! Closing the stream ends the subscription. Any `MCP-Session-Id` is ignored, and GET or
//! DELETE without a session get 405. These requests share one [`Session`]: one active
//! sub-account and one journal for every stateless client, like one stdio process.
//!
//! Handshake revisions (2025-03-26 to 2025-11-25):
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

use crate::{HEADER_MISMATCH, MODERN_VERSIONS, McpConfig, PROTOCOL_VERSIONS, RpcError, Session};

/// The MCP endpoint's path.
pub const ENDPOINT: &str = "/mcp";
const SESSION_HEADER: &str = "mcp-session-id";
const VERSION_HEADER: &str = "mcp-protocol-version";
const METHOD_HEADER: &str = "mcp-method";
const NAME_HEADER: &str = "mcp-name";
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
    /// The one session every stateless (2026-07-28) request uses.
    modern: Session,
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
    // Built here, so a bad key fails at start rather than at the first request.
    let modern = Session::new(cfg.clone())?;
    let shared = Arc::new(Shared {
        cfg,
        modern,
        token: http.token.filter(|t| !t.is_empty()),
        sessions: Mutex::new(HashMap::new()),
    });
    let app = router(shared);
    let listener = tokio::net::TcpListener::bind(http.listen)
        .await
        .map_err(|e| format!("{}: {e}", http.listen))?;
    ready(listener.local_addr().map_err(|e| e.to_string())?);
    axum::serve(listener, app).await.map_err(|e| e.to_string())
}

fn router(shared: Arc<Shared>) -> Router {
    Router::new()
        .route(ENDPOINT, post(on_post).get(on_get).delete(on_delete))
        .with_state(shared)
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
    let modern_header = headers
        .get(VERSION_HEADER)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| MODERN_VERSIONS.contains(&v));
    if modern_header || crate::is_modern(&msg) {
        return modern_post(&shared, &headers, &msg).await;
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

/// One stateless request: no session, headers checked against the body, errors mapped to the
/// HTTP status the 2026-07-28 revision gives them.
async fn modern_post(shared: &Arc<Shared>, headers: &HeaderMap, msg: &Value) -> Response {
    let Some(id) = msg.get("id").filter(|id| !id.is_null()) else {
        // A notification (the revision defines none for HTTP) or a stray response.
        return StatusCode::ACCEPTED.into_response();
    };
    let Some(method) = msg.get("method").and_then(Value::as_str) else {
        return status_reply(crate::rpc_error(id, -32600, "missing method"));
    };
    let version = match crate::modern_version(msg) {
        Ok(v) => v,
        Err(e) => return status_reply(e.reply(id)),
    };
    if let Err(message) = check_headers(headers, msg, method, version) {
        return status_reply(RpcError::new(HEADER_MISMATCH, message).reply(id));
    }
    if method == "subscriptions/listen" {
        return listen(shared, headers, msg);
    }
    let reply = shared.modern.handle(msg).await;
    reply.map_or_else(|| StatusCode::ACCEPTED.into_response(), status_reply)
}

/// The routing headers must say what the body says, so a proxy routing on them and this server
/// reading the body cannot disagree.
fn check_headers(
    headers: &HeaderMap,
    msg: &Value,
    method: &str,
    version: &str,
) -> Result<(), String> {
    let one = |name: &str| -> Result<Option<String>, String> {
        let mut values = headers.get_all(name).iter();
        let Some(first) = values.next() else {
            return Ok(None);
        };
        if values.next().is_some() {
            return Err(format!("the {name} header appears more than once"));
        }
        first
            .to_str()
            .map(|v| Some(v.to_string()))
            .map_err(|_| format!("the {name} header is not visible ASCII"))
    };
    if one(VERSION_HEADER)?.as_deref() != Some(version) {
        return Err(format!(
            "the MCP-Protocol-Version header must match {} in params._meta ({version})",
            crate::META_VERSION
        ));
    }
    if one(METHOD_HEADER)?.as_deref() != Some(method) {
        return Err(format!(
            "the Mcp-Method header must match the method ({method})"
        ));
    }
    let field = match method {
        "tools/call" | "prompts/get" => "name",
        "resources/read" => "uri",
        _ => return Ok(()),
    };
    if let Some(body) = msg["params"][field].as_str() {
        let header = one(NAME_HEADER)?
            .map(|v| decode_header_value(&v))
            .transpose()?;
        if header.as_deref() != Some(body) {
            return Err(format!(
                "the Mcp-Name header must match params.{field} ({body})"
            ));
        }
    }
    Ok(())
}

/// A header value as sent: plain, or `=?base64?...?=` for values that are not plain ASCII.
fn decode_header_value(v: &str) -> Result<String, String> {
    let Some(inner) = v
        .strip_prefix("=?base64?")
        .and_then(|r| r.strip_suffix("?="))
    else {
        return Ok(v.to_string());
    };
    let bytes = base64_decode(inner).ok_or("a =?base64?...?= header value is not Base64")?;
    String::from_utf8(bytes).map_err(|_| "a =?base64?...?= header value is not UTF-8".to_string())
}

fn base64_decode(text: &str) -> Option<Vec<u8>> {
    let digit = |c: u8| -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        } as u32)
    };
    let text = text.trim_end_matches('=').as_bytes();
    if text.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity(text.len() * 3 / 4);
    for chunk in text.chunks(4) {
        let mut n = 0u32;
        for (i, c) in chunk.iter().enumerate() {
            n |= digit(*c)? << (18 - 6 * i);
        }
        let bytes = n.to_be_bytes();
        out.extend_from_slice(&bytes[1..chunk.len()]);
    }
    Some(out)
}

/// The HTTP status for a JSON-RPC reply under 2026-07-28: 400 for a malformed or unsupported
/// request, 404 for an unknown method, 200 otherwise.
fn status_reply(reply: Value) -> Response {
    let status = match reply["error"]["code"].as_i64() {
        Some(-32700 | -32600 | -32602 | -32020 | -32021 | -32022) => StatusCode::BAD_REQUEST,
        Some(-32601) => StatusCode::NOT_FOUND,
        _ => StatusCode::OK,
    };
    (
        status,
        [(header::CONTENT_TYPE, "application/json")],
        reply.to_string(),
    )
        .into_response()
}

/// `subscriptions/listen`: the response is the notification stream.
fn listen(shared: &Arc<Shared>, headers: &HeaderMap, msg: &Value) -> Response {
    if !accepts_sse(headers) {
        return rpc_status(
            StatusCode::NOT_ACCEPTABLE,
            -32600,
            "subscriptions/listen answers with a stream: send Accept: text/event-stream",
        );
    }
    let (sink, rx) = unbounded_channel();
    let token = match shared.modern.listen(msg, sink) {
        Ok(token) => token,
        Err(reply) => return status_reply(reply),
    };
    let open = Listening {
        shared: shared.clone(),
        token,
    };
    let events = stream::unfold((rx, open), |(mut rx, open)| async move {
        let msg = rx.recv().await?;
        let event = Event::default().event("message").data(msg.to_string());
        Some((Ok::<_, Infallible>(event), (rx, open)))
    });
    let mut r = Sse::new(events)
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
        .into_response();
    // Tell a buffering proxy (nginx) to pass each update through as it comes.
    r.headers_mut()
        .insert("x-accel-buffering", HeaderValue::from_static("no"));
    r
}

/// An open listen stream; the subscription ends when the response is dropped (the client
/// closed it).
struct Listening {
    shared: Arc<Shared>,
    token: u64,
}

impl Drop for Listening {
    fn drop(&mut self) {
        self.shared.modern.unlisten(self.token);
    }
}

fn accepts_sse(headers: &HeaderMap) -> bool {
    headers
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|a| a.contains("text/event-stream") || a.contains("*/*"))
}

/// GET and DELETE belong to handshake-era sessions; without one (or from a stateless client)
/// there is nothing to stream or end.
fn stateless_get_or_delete(headers: &HeaderMap) -> Option<Response> {
    let modern = headers
        .get(VERSION_HEADER)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| MODERN_VERSIONS.contains(&v));
    (modern || headers.get(SESSION_HEADER).is_none()).then(|| {
        let mut r = rpc_status(
            StatusCode::METHOD_NOT_ALLOWED,
            -32600,
            "POST only: open a stream with subscriptions/listen, or initialize for a session",
        );
        r.headers_mut()
            .insert(header::ALLOW, HeaderValue::from_static("POST"));
        r
    })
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
    if let Some(r) = stateless_get_or_delete(&headers) {
        return r;
    }
    if !accepts_sse(&headers) {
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
    if let Some(r) = stateless_get_or_delete(&headers) {
        return r;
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

    /// Closing a listen stream's response ends the subscription on the server.
    #[tokio::test]
    async fn a_closed_listen_stream_is_forgotten() {
        let cfg = McpConfig {
            url: "http://127.0.0.1:9".into(),
            key: [0x33; 32],
            admin_token: None,
            limits: Default::default(),
        };
        let shared = Arc::new(Shared {
            modern: Session::new(cfg.clone()).unwrap(),
            cfg,
            token: None,
            sessions: Mutex::new(HashMap::new()),
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}{ENDPOINT}", listener.local_addr().unwrap());
        tokio::spawn(axum::serve(listener, router(shared.clone())).into_future());
        let body = json!({"jsonrpc": "2.0", "id": 1, "method": "subscriptions/listen", "params": {
            "_meta": {crate::META_VERSION: "2026-07-28",
                      "io.modelcontextprotocol/clientCapabilities": {}},
            "notifications": {"resourceSubscriptions": ["shadowbook://fills"]}}});
        let mut stream = reqwest::Client::new()
            .post(&url)
            .header("accept", "text/event-stream")
            .header(VERSION_HEADER, "2026-07-28")
            .header(METHOD_HEADER, "subscriptions/listen")
            .body(body.to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(stream.status(), 200);
        let ack = stream.chunk().await.unwrap().unwrap();
        assert!(std::str::from_utf8(&ack).unwrap().contains("acknowledged"));
        assert_eq!(shared.modern.watch.listeners(), 1);
        drop(stream);
        for _ in 0..100 {
            if shared.modern.watch.listeners() == 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("the closed stream's subscription is still registered");
    }

    #[test]
    fn header_values_decode() {
        assert_eq!(decode_header_value("get_market").unwrap(), "get_market");
        assert_eq!(
            decode_header_value("=?base64?SGVsbG8sIOS4lueVjA==?=").unwrap(),
            "Hello, 世界"
        );
        assert_eq!(
            decode_header_value("=?base64?IHBhZGRlZCA=?=").unwrap(),
            " padded "
        );
        assert_eq!(
            decode_header_value("=?base64?PT9iYXNlNjQ/bGl0ZXJhbD89?=").unwrap(),
            "=?base64?literal?="
        );
        assert!(decode_header_value("=?base64?***?=").is_err());
    }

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
