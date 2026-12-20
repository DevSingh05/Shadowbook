//! The HTTP surface: routing, the body checks that give mainnet's exact error statuses and
//! bodies, and CORS.

use std::net::{IpAddr, SocketAddr};

use axum::Router;
use axum::body::Body;
use axum::extract::{ConnectInfo, Request, State, WebSocketUpgrade};
use axum::http::header::{CONTENT_LENGTH, CONTENT_TYPE};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::Next;
use axum::response::Response;
use axum::routing::{get, post};
use serde_json::Value;

use crate::info::{E400, E415, Reply};
use crate::state::Shared;
use crate::{admin, exchange, info, ratelimit, ws};

/// Builds the whole application.
pub fn router(state: Shared) -> Router {
    Router::new()
        .route("/info", post(info_route))
        .route("/exchange", post(exchange_route))
        .route("/ws", get(ws_route))
        .nest("/shadowbook", admin::router(state.clone()))
        .fallback(fallback)
        .layer(axum::middleware::from_fn(cors))
        .with_state(state)
}

/// Turns a [`Reply`] into an HTTP response with mainnet's content types.
pub fn response(reply: Reply) -> Response {
    let mut r = Response::new(Body::from(reply.body));
    *r.status_mut() =
        StatusCode::from_u16(reply.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    r.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static(if reply.text {
            "text/plain; charset=utf-8"
        } else {
            "application/json"
        }),
    );
    r
}

/// The checks mainnet's JSON extractor makes, in its order: content type (415), then that the
/// body starts with one JSON value (400). Bytes after the first value are ignored, as upstream.
pub fn parse_body(headers: &HeaderMap, body: &[u8]) -> Result<Value, Reply> {
    let is_json = headers
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|v| {
            v.split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase()
        })
        .is_some_and(|mime| mime == "application/json" || mime.ends_with("+json"));
    if !is_json {
        return Err(Reply::text(415, E415));
    }
    match serde_json::Deserializer::from_slice(body)
        .into_iter::<Value>()
        .next()
    {
        Some(Ok(value)) => Ok(value),
        _ => Err(Reply::text(400, E400)),
    }
}

/// Bodies larger than this are refused (mainnet's limit is not measured; 2 MiB is generous).
const MAX_BODY: usize = 2 * 1024 * 1024;

/// The client address the connection came from, when the server records it.
fn peer(request: &Request) -> Option<IpAddr> {
    request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|c| c.0.ip())
}

/// `POST /info` and `POST /exchange`: body checks, the IP rate limit, then the handler.
async fn surface(state: &Shared, request: Request, is_info: bool) -> Response {
    let ip = peer(&request);
    let headers = request.headers().clone();
    let Ok(body) = axum::body::to_bytes(request.into_body(), MAX_BODY).await else {
        return response(Reply::text(400, E400));
    };
    let value = match parse_body(&headers, &body) {
        Ok(v) => v,
        Err(reply) => return response(reply),
    };
    if let Some(refusal) = state.chaos.refuse() {
        return response(match refusal {
            crate::chaos::Refusal::RateLimited => Reply::rate_limited(),
            crate::chaos::Refusal::BadGateway => Reply::text(502, "Bad Gateway"),
        });
    }
    let limited = ip.filter(|_| state.cfg.ip_rate_limit);
    if let Some(ip) = limited {
        let weight = if is_info {
            ratelimit::info_weight(&value)
        } else {
            ratelimit::exchange_weight(&value)
        };
        if !state.limiter.take(ip, weight) {
            return response(Reply::rate_limited());
        }
    }
    if is_info {
        let reply = info::handle(state, value.clone()).await;
        if let Some(ip) = limited
            && reply.status == 200
        {
            state
                .limiter
                .charge(ip, ratelimit::info_surcharge(&value, &reply.body));
        }
        response(reply)
    } else {
        use crate::chaos::OrderFault;
        let fault = state.chaos.claim(&value);
        if fault == Some(OrderFault::Refuse) {
            return response(Reply::text(502, "Bad Gateway"));
        }
        let reply = exchange::handle(state, value).await;
        if fault == Some(OrderFault::LostReply) || state.chaos.lose_reply() {
            return response(Reply::text(502, "Bad Gateway"));
        }
        response(reply)
    }
}

async fn info_route(State(state): State<Shared>, request: Request) -> Response {
    surface(&state, request, true).await
}

async fn exchange_route(State(state): State<Shared>, request: Request) -> Response {
    surface(&state, request, false).await
}

async fn ws_route(State(state): State<Shared>, upgrade: WebSocketUpgrade) -> Response {
    upgrade.on_upgrade(move |socket| ws::serve(socket, state))
}

/// Unknown paths are an empty 404, except that a doubled leading slash is tolerated: the Python
/// SDK concatenates `base_url + "/info"`, so a base URL with a trailing slash asks for `//info`.
async fn fallback(State(state): State<Shared>, request: Request) -> Response {
    let path = request.uri().path().to_string();
    let collapsed = format!("/{}", path.trim_start_matches('/'));
    let is_post = request.method() == Method::POST;
    if path.starts_with("//") && is_post && (collapsed == "/info" || collapsed == "/exchange") {
        return surface(&state, request, collapsed == "/info").await;
    }
    let mut r = Response::new(Body::empty());
    *r.status_mut() = StatusCode::NOT_FOUND;
    r.headers_mut()
        .insert(CONTENT_LENGTH, HeaderValue::from_static("0"));
    r
}

/// Mainnet allows every origin. Preflights are answered here; every other response gets the
/// same two headers mainnet sends.
async fn cors(request: Request, next: Next) -> Response {
    let preflight = request.method() == Method::OPTIONS;
    let requested_headers = request
        .headers()
        .get("access-control-request-headers")
        .cloned();
    let mut r = if preflight {
        let mut r = Response::new(Body::empty());
        r.headers_mut().insert(
            "access-control-allow-methods",
            HeaderValue::from_static("GET,POST,OPTIONS"),
        );
        r.headers_mut().insert(
            "access-control-allow-headers",
            requested_headers.unwrap_or(HeaderValue::from_static("*")),
        );
        r
    } else {
        next.run(request).await
    };
    let h = r.headers_mut();
    h.insert("access-control-allow-origin", HeaderValue::from_static("*"));
    h.insert(
        "access-control-expose-headers",
        HeaderValue::from_static("*"),
    );
    r
}
