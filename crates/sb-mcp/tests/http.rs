//! MCP over Streamable HTTP, as a remote client sees it: sessions, the 400/404/202 rules, the
//! SSE stream that carries resource updates, DELETE, the Origin check and the bearer token.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use sb_mcp::McpConfig;
use sb_mcp::http::{HttpConfig, serve_http};
use sb_server::{ReplayConfig, ReplayPace, Server, ServerConfig};
use serde_json::{Value, json};

fn repo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

async fn exchange() -> Server {
    let cfg = ServerConfig {
        listen: "127.0.0.1:0".parse().unwrap(),
        latency_ms: Some(20),
        latency_jitter_ms: Some(0),
        replay: Some(ReplayConfig {
            recording: repo().join("fixtures/ws/BTC.all.jsonl"),
            pace: ReplayPace::Fast,
            speed: 1.0,
            info_fixtures: None,
        }),
        record_dir: None,
        ..ServerConfig::default()
    };
    let server = Server::start(cfg).await.expect("server starts");
    for _ in 0..3000 {
        if server.state().rt.feed_ended() && server.state().market.cache().book("BTC").is_some() {
            return server;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the replay did not finish");
}

fn mcp_config(server: &Server, seed: u8) -> McpConfig {
    McpConfig {
        url: format!("http://{}", server.local_addr()),
        key: [seed; 32],
        admin_token: None,
        limits: Default::default(),
    }
}

/// Starts the HTTP transport on a free loopback port; returns its /mcp URL.
async fn start(cfg: McpConfig, token: Option<&str>) -> String {
    let (tx, rx) = tokio::sync::oneshot::channel::<SocketAddr>();
    let http = HttpConfig {
        listen: "127.0.0.1:0".parse().unwrap(),
        token: token.map(str::to_string),
    };
    tokio::spawn(async move {
        serve_http(cfg, http, move |addr| {
            let _ = tx.send(addr);
        })
        .await
        .expect("serves");
    });
    format!("http://{}/mcp", rx.await.expect("bound"))
}

const ACCEPT: &str = "application/json, text/event-stream";

async fn post(
    c: &reqwest::Client,
    url: &str,
    session: Option<&str>,
    body: Value,
) -> reqwest::Response {
    let mut r = c
        .post(url)
        .header("accept", ACCEPT)
        .header("content-type", "application/json")
        .body(body.to_string());
    if let Some(s) = session {
        r = r
            .header("mcp-session-id", s)
            .header("mcp-protocol-version", "2025-11-25");
    }
    r.send().await.expect("sent")
}

fn init() -> Value {
    json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
        "protocolVersion": "2025-11-25", "capabilities": {},
        "clientInfo": {"name": "test", "version": "0"}}})
}

fn call(id: u64, name: &str, args: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
           "params": {"name": name, "arguments": args}})
}

/// Reads SSE events from `resp` until one carries `uri`, or panics after `wait`.
async fn wait_for_update(resp: &mut reqwest::Response, uri: &str, wait: Duration) -> Vec<Value> {
    let mut buf = String::new();
    let mut seen = Vec::new();
    let deadline = tokio::time::Instant::now() + wait;
    loop {
        let chunk = tokio::time::timeout_at(deadline, resp.chunk())
            .await
            .unwrap_or_else(|_| panic!("no update for {uri}; saw {seen:?}"))
            .expect("stream")
            .expect("stream still open");
        buf.push_str(std::str::from_utf8(&chunk).unwrap());
        while let Some(end) = buf.find("\n\n") {
            let event: String = buf.drain(..end + 2).collect();
            for line in event.lines() {
                if let Some(data) = line.strip_prefix("data:") {
                    let msg: Value = serde_json::from_str(data.trim()).unwrap();
                    let hit = msg["params"]["uri"] == uri;
                    seen.push(msg);
                    if hit {
                        return seen;
                    }
                }
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sessions_requests_and_pushed_updates_over_http() {
    let server = exchange().await;
    let url = start(mcp_config(&server, 0x71), None).await;
    let c = reqwest::Client::new();

    // Anything but initialize needs a session.
    let r = post(
        &c,
        &url,
        None,
        json!({"jsonrpc": "2.0", "id": 9, "method": "tools/list"}),
    )
    .await;
    assert_eq!(r.status(), 400);
    let r = post(
        &c,
        &url,
        Some("nope"),
        json!({"jsonrpc": "2.0", "id": 9, "method": "ping"}),
    )
    .await;
    assert_eq!(r.status(), 404);

    let r = post(&c, &url, None, init()).await;
    assert_eq!(r.status(), 200);
    assert!(
        r.headers()["content-type"]
            .to_str()
            .unwrap()
            .starts_with("application/json")
    );
    let sid = r.headers()["mcp-session-id"].to_str().unwrap().to_string();
    assert_eq!(sid.len(), 32);
    let body: Value = r.json().await.unwrap();
    assert_eq!(
        body["result"]["capabilities"]["resources"]["subscribe"],
        true
    );

    let r = post(
        &c,
        &url,
        Some(&sid),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
    )
    .await;
    assert_eq!(r.status(), 202);
    assert!(r.text().await.unwrap().is_empty());

    // A version this server does not speak is refused; so is a batch.
    let r = c
        .post(&url)
        .header("accept", ACCEPT)
        .header("mcp-session-id", &sid)
        .header("mcp-protocol-version", "1999-01-01")
        .body(json!({"jsonrpc": "2.0", "id": 2, "method": "ping"}).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    let r = post(
        &c,
        &url,
        Some(&sid),
        json!([{"jsonrpc": "2.0", "id": 2, "method": "ping"}]),
    )
    .await;
    assert_eq!(r.status(), 400);

    // A page on another origin cannot drive a token-less server.
    let r = c
        .post(&url)
        .header("accept", ACCEPT)
        .header("origin", "http://evil.example")
        .body(init().to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);
    let r = c
        .post(&url)
        .header("accept", ACCEPT)
        .header("origin", "http://localhost:6274")
        .body(init().to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);

    // The notification stream: one per session.
    let r = c
        .get(&url)
        .header("accept", "application/json")
        .header("mcp-session-id", &sid)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 406, "GET needs Accept: text/event-stream");
    let mut sse = c
        .get(&url)
        .header("accept", "text/event-stream")
        .header("mcp-session-id", &sid)
        .send()
        .await
        .unwrap();
    assert_eq!(sse.status(), 200);
    assert!(
        sse.headers()["content-type"]
            .to_str()
            .unwrap()
            .starts_with("text/event-stream")
    );
    let second = c
        .get(&url)
        .header("accept", "text/event-stream")
        .header("mcp-session-id", &sid)
        .send()
        .await
        .unwrap();
    assert_eq!(second.status(), 409);

    let r = post(
        &c,
        &url,
        Some(&sid),
        json!({"jsonrpc": "2.0", "id": 3, "method": "resources/subscribe",
               "params": {"uri": "shadowbook://fills"}}),
    )
    .await;
    assert_eq!(r.json::<Value>().await.unwrap()["result"], json!({}));
    tokio::time::sleep(Duration::from_millis(400)).await;
    let r = post(
        &c,
        &url,
        Some(&sid),
        call(
            4,
            "place_order",
            json!({"coin": "BTC", "side": "buy", "size": "0.001"}),
        ),
    )
    .await;
    let reply: Value = r.json().await.unwrap();
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    let seen = wait_for_update(&mut sse, "shadowbook://fills", Duration::from_secs(5)).await;
    assert_eq!(
        seen.last().unwrap()["method"],
        "notifications/resources/updated"
    );
    assert!(seen.iter().all(|m| m.get("id").is_none()), "{seen:?}");

    // Ending the session: later requests are 404, so the client initializes again.
    let r = c
        .delete(&url)
        .header("mcp-session-id", &sid)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 204);
    let r = post(
        &c,
        &url,
        Some(&sid),
        json!({"jsonrpc": "2.0", "id": 5, "method": "ping"}),
    )
    .await;
    assert_eq!(r.status(), 404);
    server.shutdown().await.expect("server stops");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_token_guards_every_request_and_is_required_off_loopback() {
    let server = exchange().await;
    let url = start(mcp_config(&server, 0x72), Some("s3cret")).await;
    let c = reqwest::Client::new();
    let r = post(&c, &url, None, init()).await;
    assert_eq!(r.status(), 401);
    assert_eq!(r.headers()["www-authenticate"], "Bearer");
    let r = c
        .post(&url)
        .header("accept", ACCEPT)
        .bearer_auth("wrong")
        .body(init().to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);
    let r = c
        .post(&url)
        .header("accept", ACCEPT)
        .bearer_auth("s3cret")
        .body(init().to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);

    // Off loopback without a token it refuses before binding anything.
    let err = serve_http(
        mcp_config(&server, 0x73),
        HttpConfig {
            listen: "0.0.0.0:0".parse().unwrap(),
            token: None,
        },
        |_| panic!("must not bind"),
    )
    .await
    .unwrap_err();
    assert!(err.contains("without a token"), "{err}");
    server.shutdown().await.expect("server stops");
}
