//! The HTTP surface: routing, the body checks that give mainnet's exact error statuses and
//! bodies, and CORS.

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{Request, State, WebSocketUpgrade};
use axum::http::header::{CONTENT_LENGTH, CONTENT_TYPE};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::Next;
use axum::response::Response;
use axum::routing::{get, post};
use serde_json::Value;

use crate::info::{E400, E415, Reply};
use crate::state::Shared;
use crate::{admin, exchange, info, ws};

/// Builds the whole application.
pub fn router(state: Shared) -> Router {
    Router::new()
        .route("/info", post(info_route))
        .route("/exchange", post(exchange_route))
        .route("/ws", get(ws_route))
        .nest("/shadowbook", admin::router())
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

async fn info_route(State(state): State<Shared>, headers: HeaderMap, body: Bytes) -> Response {
    match parse_body(&headers, &body) {
        Ok(value) => response(info::handle(&state, value).await),
        Err(reply) => response(reply),
    }
}

async fn exchange_route(State(state): State<Shared>, headers: HeaderMap, body: Bytes) -> Response {
    match parse_body(&headers, &body) {
        Ok(value) => response(exchange::handle(&state, value).await),
        Err(reply) => response(reply),
    }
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
        let headers = request.headers().clone();
        let Ok(body) = axum::body::to_bytes(request.into_body(), 2 * 1024 * 1024).await else {
            return response(Reply::text(400, E400));
        };
        return match parse_body(&headers, &body) {
            Err(reply) => response(reply),
            Ok(value) if collapsed == "/info" => response(info::handle(&state, value).await),
            Ok(value) => response(exchange::handle(&state, value).await),
        };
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
