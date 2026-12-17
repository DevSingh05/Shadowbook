//! MCP 2026-07-28 next to the handshake revisions, on both transports: `server/discover`, the
//! per-request `_meta` envelope and its version check, `subscriptions/listen`, the result fields
//! the revision adds, and stateless HTTP (no session, routing headers checked against the body).

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use sb_mcp::McpConfig;
use sb_mcp::http::{HttpConfig, serve_http};
use sb_server::{ReplayConfig, ReplayPace, Server, ServerConfig};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines, ReadHalf, WriteHalf};

const V: &str = "2026-07-28";
const SUB: &str = "io.modelcontextprotocol/subscriptionId";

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

/// The `_meta` envelope every 2026-07-28 request carries.
fn meta(version: &str) -> Value {
    json!({
        "io.modelcontextprotocol/protocolVersion": version,
        "io.modelcontextprotocol/clientCapabilities": {},
        "io.modelcontextprotocol/clientInfo": {"name": "test", "version": "0"},
    })
}

/// `params` with the envelope added.
fn with_meta(mut params: Value, version: &str) -> Value {
    params["_meta"] = meta(version);
    params
}

type Reader = Lines<BufReader<ReadHalf<tokio::io::DuplexStream>>>;

/// A stdio client on an in-memory pipe.
struct Stdio {
    lines: Reader,
    write: WriteHalf<tokio::io::DuplexStream>,
    /// Messages read while waiting for something else.
    backlog: Vec<Value>,
}

impl Stdio {
    async fn send(&mut self, msg: Value) {
        self.write
            .write_all(format!("{msg}\n").as_bytes())
            .await
            .unwrap();
    }

    async fn read(&mut self, wait: Duration) -> Option<Value> {
        let line = tokio::time::timeout(wait, self.lines.next_line())
            .await
            .ok()?
            .unwrap()
            .expect("the server is still talking");
        Some(serde_json::from_str(&line).unwrap())
    }

    async fn request(&mut self, id: Value, method: &str, params: Value) -> Value {
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
            .await;
        loop {
            let msg = self.read(Duration::from_secs(10)).await.expect("a reply");
            if msg["id"] == id && msg.get("method").is_none() {
                return msg;
            }
            self.backlog.push(msg);
        }
    }

    /// Notifications tagged with `sub`, until `wait` passes with nothing new.
    async fn tagged(&mut self, sub: &str, wait: Duration) -> Vec<Value> {
        while let Some(msg) = self.read(wait).await {
            self.backlog.push(msg);
        }
        let (mine, rest) = std::mem::take(&mut self.backlog)
            .into_iter()
            .partition(|m| m["params"]["_meta"][SUB] == sub);
        self.backlog = rest;
        mine
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stdio_speaks_2026_07_28_next_to_the_handshake() {
    let server = exchange().await;
    let (client, server_end) = tokio::io::duplex(1 << 20);
    let (read_half, write_half) = tokio::io::split(server_end);
    let task = tokio::spawn(sb_mcp::serve(
        mcp_config(&server, 0x26),
        read_half,
        write_half,
    ));
    let (client_read, write) = tokio::io::split(client);
    let mut c = Stdio {
        lines: BufReader::new(client_read).lines(),
        write,
        backlog: Vec::new(),
    };
    let quiet = Duration::from_millis(700);

    // No initialize: discover is the first request.
    let d = c
        .request(json!(1), "server/discover", json!({"_meta": meta(V)}))
        .await;
    let r = &d["result"];
    assert_eq!(r["supportedVersions"], json!([V]), "{d}");
    assert_eq!(r["resultType"], "complete");
    assert_eq!(r["ttlMs"], 3_600_000);
    assert_eq!(r["cacheScope"], "public");
    assert_eq!(
        r["_meta"]["io.modelcontextprotocol/serverInfo"]["name"],
        "shadowbook"
    );
    assert_eq!(r["capabilities"]["resources"]["subscribe"], true);
    assert!(r["instructions"].as_str().unwrap().contains("subscribe"));

    // The envelope is required, and its version must be one the server speaks.
    let e = c.request(json!(2), "server/discover", json!({})).await;
    assert_eq!(e["error"]["code"], -32602, "{e}");
    let e = c
        .request(json!(3), "tools/list", json!({"_meta": meta("1900-01-01")}))
        .await;
    assert_eq!(e["error"]["code"], -32022, "{e}");
    assert_eq!(e["error"]["data"]["requested"], "1900-01-01");
    let supported = e["error"]["data"]["supported"].as_array().unwrap();
    for v in [V, "2025-11-25", "2024-11-05"] {
        assert!(supported.contains(&json!(v)), "{e}");
    }

    // Removed in 2026-07-28.
    for method in ["ping", "resources/subscribe", "logging/setLevel"] {
        let e = c
            .request(
                json!(method),
                method,
                with_meta(json!({"uri": "shadowbook://fills"}), V),
            )
            .await;
        assert_eq!(e["error"]["code"], -32601, "{method}: {e}");
    }

    // Results carry resultType; listings and reads say how long they keep.
    let tools = c
        .request(json!(4), "tools/list", json!({"_meta": meta(V)}))
        .await;
    assert!(tools["result"]["tools"].as_array().unwrap().len() > 20);
    assert_eq!(tools["result"]["cacheScope"], "public");
    let read = c
        .request(
            json!(5),
            "resources/read",
            with_meta(json!({"uri": "shadowbook://account"}), V),
        )
        .await;
    assert_eq!(read["result"]["ttlMs"], 0, "{read}");
    assert_eq!(read["result"]["cacheScope"], "private");
    let missing = c
        .request(
            json!(6),
            "resources/read",
            with_meta(json!({"uri": "shadowbook://nope"}), V),
        )
        .await;
    assert_eq!(missing["error"]["code"], -32602, "{missing}");

    // A listen stream: the acknowledgment first, naming only what is honored.
    c.send(
        json!({"jsonrpc": "2.0", "id": "L1", "method": "subscriptions/listen",
                  "params": with_meta(json!({"notifications": {
                      "toolsListChanged": true,
                      "resourceSubscriptions": ["shadowbook://fills", "shadowbook://nope"]}}), V)}),
    )
    .await;
    let ack = c.read(Duration::from_secs(5)).await.expect("ack");
    assert_eq!(
        ack["method"], "notifications/subscriptions/acknowledged",
        "{ack}"
    );
    assert_eq!(ack["params"]["_meta"][SUB], "L1");
    assert_eq!(
        ack["params"]["notifications"],
        json!({"resourceSubscriptions": ["shadowbook://fills"]})
    );
    assert!(c.tagged("L1", quiet).await.is_empty());

    let order = json!({"name": "place_order",
                       "arguments": {"coin": "BTC", "side": "buy", "size": "0.001"}});
    let r = c
        .request(json!(7), "tools/call", with_meta(order.clone(), V))
        .await;
    assert_eq!(r["result"]["isError"], false, "{r}");
    assert_eq!(r["result"]["resultType"], "complete");
    let pushed = c.tagged("L1", quiet).await;
    assert_eq!(pushed.len(), 1, "{pushed:?}");
    assert_eq!(pushed[0]["method"], "notifications/resources/updated");
    assert_eq!(pushed[0]["params"]["uri"], "shadowbook://fills");

    // Cancelling the listen request ends the stream, with no reply to it.
    c.send(
        json!({"jsonrpc": "2.0", "method": "notifications/cancelled",
                  "params": {"requestId": "L1"}}),
    )
    .await;
    let r = c.request(json!(8), "tools/call", with_meta(order, V)).await;
    assert_eq!(r["result"]["isError"], false, "{r}");
    let after = c.tagged("L1", quiet).await;
    assert!(after.is_empty(), "{after:?}");
    assert!(
        !c.backlog.iter().any(|m| m["id"] == "L1"),
        "{:?}",
        c.backlog
    );

    // A handshake client on the same process sees the revision it always did.
    let init = c
        .request(
            json!(9),
            "initialize",
            json!({"protocolVersion": "2025-11-25", "capabilities": {},
                   "clientInfo": {"name": "old", "version": "0"}}),
        )
        .await;
    assert_eq!(init["result"]["protocolVersion"], "2025-11-25");
    assert!(init["result"].get("resultType").is_none());
    let pong = c.request(json!(10), "ping", json!({})).await;
    assert_eq!(pong["result"], json!({}));
    let old = c.request(json!(11), "tools/list", json!({})).await;
    assert!(
        old["result"].get("ttlMs").is_none(),
        "no 2026 fields for old clients"
    );
    let old_missing = c
        .request(
            json!(12),
            "resources/read",
            json!({"uri": "shadowbook://nope"}),
        )
        .await;
    assert_eq!(old_missing["error"]["code"], -32002);

    drop(c);
    task.await.unwrap().unwrap();
}

/// Starts the HTTP transport on a free loopback port; returns its /mcp URL.
async fn start(cfg: McpConfig) -> String {
    let (tx, rx) = tokio::sync::oneshot::channel::<SocketAddr>();
    let http = HttpConfig {
        listen: "127.0.0.1:0".parse().unwrap(),
        token: None,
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

/// A 2026-07-28 POST with the routing headers taken from the body, then each `(name, value)`
/// in `over` replacing one (`None` leaves it out).
async fn post(
    c: &reqwest::Client,
    url: &str,
    body: Value,
    over: &[(&str, Option<&str>)],
) -> reqwest::Response {
    let version = body["params"]["_meta"]["io.modelcontextprotocol/protocolVersion"]
        .as_str()
        .unwrap_or(V)
        .to_string();
    let name = body["params"]["name"]
        .as_str()
        .or(body["params"]["uri"].as_str())
        .map(str::to_string);
    let mut headers: Vec<(String, String)> = vec![
        (
            "accept".into(),
            "application/json, text/event-stream".into(),
        ),
        ("content-type".into(), "application/json".into()),
        ("mcp-protocol-version".into(), version),
        ("mcp-method".into(), body["method"].as_str().unwrap().into()),
    ];
    if let Some(name) = name {
        headers.push(("mcp-name".into(), name));
    }
    for (k, v) in over {
        headers.retain(|(h, _)| h != k);
        if let Some(v) = v {
            headers.push((k.to_string(), v.to_string()));
        }
    }
    let mut r = c.post(url).body(body.to_string());
    for (k, v) in headers {
        r = r.header(k, v);
    }
    r.send().await.expect("sent")
}

fn rpc(id: u64, method: &str, params: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": with_meta(params, V)})
}

async fn status_and_body(r: reqwest::Response) -> (u16, Value) {
    let status = r.status().as_u16();
    let body = r.json().await.unwrap_or(Value::Null);
    (status, body)
}

/// The next SSE data payload on `resp`.
async fn next_event(
    resp: &mut reqwest::Response,
    buf: &mut String,
    wait: Duration,
) -> Option<Value> {
    let deadline = tokio::time::Instant::now() + wait;
    loop {
        while let Some(end) = buf.find("\n\n") {
            let event: String = buf.drain(..end + 2).collect();
            for line in event.lines() {
                if let Some(data) = line.strip_prefix("data:") {
                    return Some(serde_json::from_str(data.trim()).unwrap());
                }
            }
        }
        let chunk = tokio::time::timeout_at(deadline, resp.chunk())
            .await
            .ok()?
            .expect("stream")?;
        buf.push_str(std::str::from_utf8(&chunk).unwrap());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_serves_2026_07_28_without_a_session() {
    let server = exchange().await;
    let url = start(mcp_config(&server, 0x27)).await;
    let c = reqwest::Client::new();

    // Discover with no session: answered, and no session is minted.
    let r = post(&c, &url, rpc(1, "server/discover", json!({})), &[]).await;
    assert_eq!(r.status(), 200);
    assert!(r.headers().get("mcp-session-id").is_none());
    let (_, d) = status_and_body(r).await;
    assert_eq!(d["result"]["supportedVersions"], json!([V]), "{d}");

    // A session id from an older client is ignored.
    let r = post(
        &c,
        &url,
        rpc(2, "tools/list", json!({})),
        &[("mcp-session-id", Some("deadbeef"))],
    )
    .await;
    let (status, list) = status_and_body(r).await;
    assert_eq!(status, 200, "{list}");
    assert_eq!(list["result"]["resultType"], "complete");

    // Headers must match the body: HeaderMismatch (-32020) with 400.
    let call = |id| {
        rpc(
            id,
            "tools/call",
            json!({"name": "get_account", "arguments": {}}),
        )
    };
    let bad = [
        (
            "method",
            rpc(3, "tools/list", json!({})),
            ("mcp-method", Some("prompts/list")),
        ),
        (
            "no method",
            rpc(3, "tools/list", json!({})),
            ("mcp-method", None),
        ),
        ("name", call(4), ("mcp-name", Some("get_market"))),
        ("no name", call(4), ("mcp-name", None)),
        (
            "version",
            rpc(5, "tools/list", json!({})),
            ("mcp-protocol-version", Some("2025-11-25")),
        ),
        (
            "no version",
            rpc(5, "tools/list", json!({})),
            ("mcp-protocol-version", None),
        ),
        (
            "uri",
            rpc(6, "resources/read", json!({"uri": "shadowbook://account"})),
            ("mcp-name", Some("shadowbook://fills")),
        ),
    ];
    for (what, body, edit) in bad {
        let r = post(&c, &url, body, &[edit]).await;
        let (status, e) = status_and_body(r).await;
        assert_eq!(
            (status, e["error"]["code"].clone()),
            (400, json!(-32020)),
            "{what}: {e}"
        );
    }
    // A name sent Base64-encoded must decode to the body's.
    let r = post(
        &c,
        &url,
        call(8),
        &[("mcp-name", Some("=?base64?Z2V0X2FjY291bnQ=?="))],
    )
    .await;
    let (status, ok) = status_and_body(r).await;
    assert_eq!(status, 200, "{ok}");
    assert_eq!(ok["result"]["isError"], false);

    // An unknown revision: 400 with the versions to retry with. An unknown method: 404.
    let old = json!({"jsonrpc": "2.0", "id": 9, "method": "tools/list",
                     "params": {"_meta": meta("1900-01-01")}});
    let (status, e) = status_and_body(post(&c, &url, old, &[]).await).await;
    assert_eq!(
        (status, e["error"]["code"].clone()),
        (400, json!(-32022)),
        "{e}"
    );
    assert!(
        e["error"]["data"]["supported"]
            .as_array()
            .unwrap()
            .contains(&json!(V))
    );
    let (status, e) =
        status_and_body(post(&c, &url, rpc(10, "nope/nothing", json!({})), &[]).await).await;
    assert_eq!(
        (status, e["error"]["code"].clone()),
        (404, json!(-32601)),
        "{e}"
    );
    let bare = json!({"jsonrpc": "2.0", "id": 11, "method": "tools/list", "params": {}});
    let (status, e) = status_and_body(post(&c, &url, bare, &[]).await).await;
    assert_eq!(
        (status, e["error"]["code"].clone()),
        (400, json!(-32602)),
        "{e}"
    );

    // GET and DELETE belong to sessions.
    for r in [
        c.get(&url)
            .header("accept", "text/event-stream")
            .header("mcp-protocol-version", V),
        c.get(&url).header("accept", "text/event-stream"),
        c.delete(&url),
    ] {
        let r = r.send().await.unwrap();
        assert_eq!(r.status(), 405);
        assert_eq!(r.headers()["allow"], "POST");
    }

    // subscriptions/listen: the response is the stream.
    let listen = rpc(
        12,
        "subscriptions/listen",
        json!({"notifications": {"resourceSubscriptions": ["shadowbook://fills", "shadowbook://orders"]}}),
    );
    let r = post(
        &c,
        &url,
        listen.clone(),
        &[("accept", Some("application/json"))],
    )
    .await;
    assert_eq!(r.status(), 406, "listen needs an SSE Accept");
    let mut stream = post(&c, &url, listen, &[]).await;
    assert_eq!(stream.status(), 200);
    assert!(
        stream.headers()["content-type"]
            .to_str()
            .unwrap()
            .starts_with("text/event-stream")
    );
    assert_eq!(stream.headers()["x-accel-buffering"], "no");
    let mut buf = String::new();
    let ack = next_event(&mut stream, &mut buf, Duration::from_secs(5))
        .await
        .expect("ack");
    assert_eq!(
        ack["method"], "notifications/subscriptions/acknowledged",
        "{ack}"
    );
    assert_eq!(ack["params"]["_meta"][SUB], 12);
    tokio::time::sleep(Duration::from_millis(500)).await;

    let order = rpc(
        13,
        "tools/call",
        json!({"name": "place_order", "arguments": {"coin": "BTC", "side": "buy", "size": "0.001"}}),
    );
    let (status, r) = status_and_body(post(&c, &url, order, &[]).await).await;
    assert_eq!(status, 200);
    assert_eq!(r["result"]["isError"], false, "{r}");
    let mut uris = Vec::new();
    while let Some(msg) = next_event(&mut stream, &mut buf, Duration::from_millis(700)).await {
        assert_eq!(msg["method"], "notifications/resources/updated", "{msg}");
        assert_eq!(msg["params"]["_meta"][SUB], 12);
        uris.push(msg["params"]["uri"].as_str().unwrap().to_string());
    }
    uris.sort();
    assert_eq!(uris, ["shadowbook://fills", "shadowbook://orders"]);
    drop(stream);

    // A handshake client on the same endpoint still gets a session.
    let init = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
        "protocolVersion": "2025-11-25", "capabilities": {},
        "clientInfo": {"name": "old", "version": "0"}}});
    let r = c
        .post(&url)
        .header("accept", "application/json, text/event-stream")
        .body(init.to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert!(r.headers().get("mcp-session-id").is_some());
    let (_, init) = status_and_body(r).await;
    assert_eq!(init["result"]["protocolVersion"], "2025-11-25");
}
