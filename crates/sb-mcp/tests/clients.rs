//! Many agents on one `shadowbook mcp --http` endpoint: each named client has its own paper
//! account, sub-account choice, journal and subscriptions, on both protocol eras, and nothing
//! of one reaches another. Also: a client keeps its account and journal across a restart, the
//! cap and idle expiry, and per-client tokens that a client id cannot override.

use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use sb_mcp::McpConfig;
use sb_mcp::clients::ClientSpec;
use sb_mcp::http::{HttpConfig, serve_http};
use sb_server::{ReplayConfig, ReplayPace, Server, ServerConfig};
use serde_json::{Value, json};

const MODERN: &str = "2026-07-28";
const META_CLIENT: &str = "io.github.devsingh05.shadowbook/client";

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
        // Fifty agents on one loopback address: the per-IP budget is not what is tested here.
        ip_rate_limit: false,
        address_rate_limit: false,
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

fn mcp_config(server: &Server) -> McpConfig {
    McpConfig {
        url: format!("http://{}", server.local_addr()),
        key: [0x42; 32],
        admin_token: None,
        limits: Default::default(),
    }
}

fn temp_dir(tag: &str) -> PathBuf {
    let mut b = [0u8; 8];
    getrandom::fill(&mut b).unwrap();
    let hex: String = b.iter().map(|x| format!("{x:02x}")).collect();
    let dir = std::env::temp_dir().join(format!("sb-mcp-clients-{tag}-{hex}"));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

async fn start(cfg: McpConfig, http: HttpConfig) -> String {
    let (tx, rx) = tokio::sync::oneshot::channel::<SocketAddr>();
    tokio::spawn(async move {
        serve_http(cfg, http, move |addr| {
            let _ = tx.send(addr);
        })
        .await
        .expect("serves");
    });
    format!("http://{}/mcp", rx.await.expect("bound"))
}

fn http_config(dir: &std::path::Path) -> HttpConfig {
    HttpConfig {
        clients_dir: Some(dir.to_path_buf()),
        ..HttpConfig::new("127.0.0.1:0".parse().unwrap())
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Era {
    Handshake,
    Stateless,
}

/// One agent on the endpoint.
struct Agent {
    http: reqwest::Client,
    url: String,
    era: Era,
    /// Sent as the `Shadowbook-Client` header, or in `_meta` when `in_meta`.
    name: Option<String>,
    in_meta: bool,
    token: Option<String>,
    session: Option<String>,
    next: u64,
}

impl Agent {
    async fn open(url: &str, era: Era, name: Option<&str>) -> Agent {
        Self::with(url, era, name, false, None).await
    }

    async fn with(
        url: &str,
        era: Era,
        name: Option<&str>,
        in_meta: bool,
        token: Option<&str>,
    ) -> Agent {
        let mut a = Agent {
            http: reqwest::Client::new(),
            url: url.to_string(),
            era,
            name: name.map(str::to_string),
            in_meta,
            token: token.map(str::to_string),
            session: None,
            next: 0,
        };
        if era == Era::Handshake {
            let (status, r, session) = a
                .send(
                    "initialize",
                    json!({"protocolVersion": "2025-11-25", "capabilities": {},
                           "clientInfo": {"name": "test", "version": "0"}}),
                )
                .await;
            assert_eq!(status, 200, "{r}");
            a.session = Some(session.expect("a session id"));
        }
        a
    }

    fn request(&mut self, method: &str, mut params: Value) -> reqwest::RequestBuilder {
        self.next += 1;
        let mut r = self
            .http
            .post(&self.url)
            .header("accept", "application/json, text/event-stream")
            .header("content-type", "application/json");
        if self.era == Era::Stateless {
            params["_meta"] = json!({
                "io.modelcontextprotocol/protocolVersion": MODERN,
                "io.modelcontextprotocol/clientCapabilities": {},
            });
            r = r
                .header("mcp-protocol-version", MODERN)
                .header("mcp-method", method);
            if let Some(n) = params["name"].as_str().or(params["uri"].as_str()) {
                r = r.header("mcp-name", n.to_string());
            }
        }
        if let Some(s) = &self.session {
            r = r
                .header("mcp-session-id", s)
                .header("mcp-protocol-version", "2025-11-25");
        }
        if let Some(name) = &self.name {
            if self.in_meta && self.era == Era::Stateless {
                params["_meta"][META_CLIENT] = json!(name);
            } else {
                r = r.header("shadowbook-client", name);
            }
        }
        if let Some(t) = &self.token {
            r = r.bearer_auth(t);
        }
        let body = json!({"jsonrpc": "2.0", "id": self.next, "method": method, "params": params});
        r.body(body.to_string())
    }

    async fn send(&mut self, method: &str, params: Value) -> (u16, Value, Option<String>) {
        let r = self.request(method, params).send().await.expect("sent");
        let status = r.status().as_u16();
        let session = r
            .headers()
            .get("mcp-session-id")
            .map(|v| v.to_str().unwrap().to_string());
        (status, r.json().await.unwrap_or(Value::Null), session)
    }

    async fn tool(&mut self, name: &str, args: Value) -> Value {
        let (status, r, _) = self
            .send("tools/call", json!({"name": name, "arguments": args}))
            .await;
        assert_eq!(status, 200, "{name}: {r}");
        assert_eq!(r["result"]["isError"], false, "{name}: {r}");
        serde_json::from_str(r["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
    }

    async fn address(&mut self) -> String {
        self.tool("get_account", json!({})).await["address"]
            .as_str()
            .unwrap()
            .to_string()
    }

    async fn notes(&mut self) -> Vec<String> {
        let j = self.tool("get_journal", json!({})).await;
        j["otherNotes"]
            .as_array()
            .map(|a| {
                a.iter()
                    .map(|n| n["text"].as_str().unwrap().to_string())
                    .collect()
            })
            .unwrap_or_default()
    }

    async fn buy(&mut self) {
        let r = self
            .tool(
                "place_order",
                json!({"coin": "BTC", "side": "buy", "size": "0.001"}),
            )
            .await;
        let status = &r["response"]["response"]["data"]["statuses"][0];
        assert!(status.get("filled").is_some(), "{r}");
    }

    async fn position(&mut self) -> String {
        let a = self.tool("get_account", json!({})).await;
        a["positions"]
            .as_array()
            .and_then(|p| p.iter().find(|p| p["coin"] == "BTC"))
            .map(|p| p["szi"].as_str().unwrap().to_string())
            .unwrap_or_else(|| "0".into())
    }

    /// An open stream of resource updates for `uri`: `subscriptions/listen` (stateless) or
    /// `resources/subscribe` plus the session's GET stream (handshake).
    async fn watch(&mut self, uri: &str) -> Updates {
        let resp = match self.era {
            Era::Stateless => {
                let r = self
                    .request(
                        "subscriptions/listen",
                        json!({"notifications": {"resourceSubscriptions": [uri]}}),
                    )
                    .send()
                    .await
                    .unwrap();
                assert_eq!(r.status(), 200);
                r
            }
            Era::Handshake => {
                let (status, r, _) = self.send("resources/subscribe", json!({"uri": uri})).await;
                assert_eq!(status, 200, "{r}");
                let mut g = self
                    .http
                    .get(&self.url)
                    .header("accept", "text/event-stream")
                    .header("mcp-session-id", self.session.as_ref().unwrap());
                if let Some(n) = &self.name {
                    g = g.header("shadowbook-client", n);
                }
                if let Some(t) = &self.token {
                    g = g.bearer_auth(t);
                }
                let r = g.send().await.unwrap();
                assert_eq!(r.status(), 200);
                r
            }
        };
        let mut u = Updates {
            resp,
            buf: String::new(),
        };
        if self.era == Era::Stateless {
            let ack = u.next(Duration::from_secs(5)).await.expect("ack");
            assert_eq!(ack["method"], "notifications/subscriptions/acknowledged");
        }
        // Let the websocket subscribe before anything trades.
        tokio::time::sleep(Duration::from_millis(400)).await;
        u
    }
}

struct Updates {
    resp: reqwest::Response,
    buf: String,
}

impl Updates {
    async fn next(&mut self, wait: Duration) -> Option<Value> {
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            while let Some(end) = self.buf.find("\n\n") {
                let event: String = self.buf.drain(..end + 2).collect();
                for line in event.lines() {
                    if let Some(data) = line.strip_prefix("data:") {
                        return Some(serde_json::from_str(data.trim()).unwrap());
                    }
                }
            }
            let chunk = tokio::time::timeout_at(deadline, self.resp.chunk())
                .await
                .ok()?
                .expect("stream")?;
            self.buf.push_str(std::str::from_utf8(&chunk).unwrap());
        }
    }

    /// The URIs updated until `wait` passes with nothing new.
    async fn drain(&mut self, wait: Duration) -> BTreeSet<String> {
        let mut uris = BTreeSet::new();
        while let Some(msg) = self.next(wait).await {
            if let Some(u) = msg["params"]["uri"].as_str() {
                uris.insert(u.to_string());
            }
        }
        uris
    }
}

/// Two agents on each era, with and without names: separate accounts, sub-accounts, journals
/// and update streams; a handshake session and a stateless request of one client share it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_clients_never_see_each_other() {
    let server = exchange().await;
    let dir = temp_dir("two");
    let url = start(mcp_config(&server), http_config(&dir)).await;
    let quiet = Duration::from_millis(700);

    for (ea, eb) in [
        (Era::Stateless, Era::Stateless),
        (Era::Handshake, Era::Handshake),
        (Era::Handshake, Era::Stateless),
    ] {
        let tag = format!("{ea:?}-{eb:?}").to_lowercase();
        let (na, nb) = (format!("alice-{tag}"), format!("bob-{tag}"));
        let mut a = Agent::open(&url, ea, Some(&na)).await;
        // Bob names himself in _meta when he can (stateless), else by header.
        let mut b = Agent::with(&url, eb, Some(&nb), true, None).await;
        let (aa, ba) = (a.address().await, b.address().await);
        assert_ne!(aa, ba, "{tag}: one account for two clients");

        // Orders and positions stay with their owner.
        a.buy().await;
        assert_eq!(a.position().await, "0.001", "{tag}");
        assert_eq!(b.position().await, "0", "{tag}: alice's fill reached bob");

        // So does the active sub-account.
        a.tool("create_sub_account", json!({"name": "scalper"}))
            .await;
        a.tool("use_account", json!({"account": "scalper"})).await;
        assert_ne!(a.address().await, aa, "{tag}");
        assert_eq!(
            b.address().await,
            ba,
            "{tag}: alice's use_account moved bob"
        );
        a.tool("use_account", json!({"account": "master"})).await;

        // And the journal.
        a.tool(
            "session_annotate",
            json!({"text": "alice waits", "link": false}),
        )
        .await;
        b.tool(
            "session_annotate",
            json!({"text": "bob waits", "link": false}),
        )
        .await;
        assert_eq!(a.notes().await, ["alice waits"], "{tag}");
        assert_eq!(b.notes().await, ["bob waits"], "{tag}");

        // And the updates.
        let mut au = a.watch("shadowbook://fills").await;
        let mut bu = b.watch("shadowbook://fills").await;
        b.buy().await;
        assert!(
            bu.drain(quiet).await.contains("shadowbook://fills"),
            "{tag}"
        );
        assert!(
            au.drain(quiet).await.is_empty(),
            "{tag}: bob's fill was pushed to alice"
        );
        a.buy().await;
        assert!(
            au.drain(quiet).await.contains("shadowbook://fills"),
            "{tag}"
        );
        assert!(
            bu.drain(quiet).await.is_empty(),
            "{tag}: alice's fill was pushed to bob"
        );

        // The same client on the other era, and on a new session, is the same account and journal.
        let other = if ea == Era::Handshake {
            Era::Stateless
        } else {
            Era::Handshake
        };
        let mut a2 = Agent::open(&url, other, Some(&na)).await;
        assert_eq!(a2.address().await, aa, "{tag}");
        assert_eq!(a2.notes().await, ["alice waits"], "{tag}");
    }

    // No name: the endpoint's key, as before.
    let mut anon = Agent::open(&url, Era::Stateless, None).await;
    let key_address = sb_mcp::Session::new(mcp_config(&server))
        .unwrap()
        .address()
        .to_string();
    assert_eq!(anon.address().await, key_address);
    let mut anon_old = Agent::open(&url, Era::Handshake, None).await;
    assert_eq!(anon_old.address().await, key_address);

    // A handshake session is used only by the client that opened it.
    let mut a = Agent::open(&url, Era::Handshake, Some("carol")).await;
    a.name = Some("mallory".into());
    let (status, r, _) = a.send("tools/list", json!({})).await;
    assert_eq!(status, 403, "{r}");
    a.name = None;
    let (status, _, _) = a.send("tools/list", json!({})).await;
    assert_eq!(status, 403);
    a.name = Some("carol".into());
    let (status, _, _) = a.send("tools/list", json!({})).await;
    assert_eq!(status, 200);

    // Names are checked, and a header and _meta that disagree are refused.
    let mut bad = Agent::open(&url, Era::Stateless, Some("../etc")).await;
    let (status, r, _) = bad.send("tools/list", json!({})).await;
    assert_eq!(status, 400, "{r}");
    // dave in _meta, erin in the header.
    let mut two = Agent::with(&url, Era::Stateless, Some("dave"), true, None).await;
    let r = two
        .request("tools/list", json!({}))
        .header("shadowbook-client", "erin")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    // The header twice (reqwest appends) is not one name.
    let mut dup = Agent::open(&url, Era::Stateless, Some("dave")).await;
    let r = dup
        .request("tools/list", json!({}))
        .header("shadowbook-client", "erin")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    std::fs::remove_dir_all(&dir).ok();
}

/// Fifty agents at once, half on each era: fifty accounts, each with exactly its own fill and
/// its own note.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn fifty_clients_at_once() {
    let server = exchange().await;
    let dir = temp_dir("fifty");
    let url = start(mcp_config(&server), http_config(&dir)).await;
    let mut tasks = Vec::new();
    for i in 0..50 {
        let url = url.clone();
        tasks.push(tokio::spawn(async move {
            let era = if i % 2 == 0 {
                Era::Stateless
            } else {
                Era::Handshake
            };
            let name = format!("agent-{i:02}");
            let mut a = Agent::open(&url, era, Some(&name)).await;
            a.buy().await;
            a.tool(
                "session_annotate",
                json!({"text": name.clone(), "link": false}),
            )
            .await;
            assert_eq!(a.position().await, "0.001", "{name}");
            assert_eq!(a.notes().await, vec![name.clone()], "{name}");
            let fills = a.tool("get_user_fills", json!({})).await;
            let n = fills["fills"]
                .as_array()
                .or(fills["rows"].as_array())
                .map_or(0, Vec::len);
            assert_eq!(n, 1, "{name}: {fills}");
            a.address().await
        }));
    }
    let mut addresses = BTreeSet::new();
    for t in tasks {
        addresses.insert(t.await.expect("an agent failed"));
    }
    assert_eq!(addresses.len(), 50);
    let on_disk = sb_mcp::clients::Store::new(dir.clone()).list().unwrap();
    assert_eq!(on_disk.len(), 50);
    let disk: BTreeSet<String> = on_disk.into_iter().map(|r| r.address).collect();
    assert_eq!(disk, addresses);
    std::fs::remove_dir_all(&dir).ok();
}

/// A restarted endpoint gives a client its account and journal back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_keeps_its_account_and_journal_across_a_restart() {
    let server = exchange().await;
    let dir = temp_dir("restart");
    let first = start(mcp_config(&server), http_config(&dir)).await;
    let mut a = Agent::open(&first, Era::Stateless, Some("alice")).await;
    let address = a.address().await;
    a.buy().await;
    a.tool(
        "session_annotate",
        json!({"text": "before the restart", "link": false}),
    )
    .await;

    // A second endpoint process on the same directory stands in for a restart.
    let second = start(mcp_config(&server), http_config(&dir)).await;
    for era in [Era::Stateless, Era::Handshake] {
        let mut again = Agent::open(&second, era, Some("alice")).await;
        assert_eq!(again.address().await, address);
        assert_eq!(again.position().await, "0.001");
        assert_eq!(again.notes().await, ["before the restart"]);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(dir.join("alice.key"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    std::fs::remove_dir_all(&dir).ok();
}

/// At the cap a new client is refused with a clear error; idle clients leave memory (not
/// those with an open session) and come back with their account.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_cap_refuses_new_clients_until_one_idles() {
    let server = exchange().await;
    let dir = temp_dir("cap");
    let http = HttpConfig {
        max_clients: 2,
        client_idle: Duration::from_millis(500),
        ..http_config(&dir)
    };
    let url = start(mcp_config(&server), http).await;
    // a holds a handshake session open; b is stateless and holds nothing.
    let mut a = Agent::open(&url, Era::Handshake, Some("a")).await;
    let mut b = Agent::open(&url, Era::Stateless, Some("b")).await;
    let b_address = b.address().await;
    a.address().await;
    let mut c = Agent::open(&url, Era::Stateless, Some("c")).await;
    let (status, r, _) = c.send("tools/list", json!({})).await;
    assert_eq!(status, 503, "{r}");
    let msg = r["error"]["message"].as_str().unwrap();
    assert!(msg.contains("already serves 2 clients"), "{msg}");
    // The default client is not a named one: it is never refused.
    let mut anon = Agent::open(&url, Era::Stateless, None).await;
    anon.address().await;

    tokio::time::sleep(Duration::from_millis(700)).await;
    // b was idle and held by nothing: it left memory, so c fits. a's session keeps a.
    assert_eq!(c.send("tools/list", json!({})).await.0, 200);
    let mut d = Agent::open(&url, Era::Stateless, Some("d")).await;
    assert_eq!(d.send("tools/list", json!({})).await.0, 503);
    assert_eq!(a.send("tools/list", json!({})).await.0, 200);

    // b's key stayed on disk: once there is room it is the same account.
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert_eq!(b.address().await, b_address);
    std::fs::remove_dir_all(&dir).ok();
}

/// With per-client tokens, the token decides the client and a different claimed name is
/// refused; without a known token nothing is served.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_token_names_its_client_and_a_claimed_name_cannot_override_it() {
    let server = exchange().await;
    let dir = temp_dir("tokens");
    let limited = sb_mcp::RiskLimits {
        max_order_notional: Some("50".parse().unwrap()),
        ..Default::default()
    };
    let http = HttpConfig {
        clients: vec![
            ClientSpec::new("alice", "token-alice-0123456789", None),
            ClientSpec::new("bob", "token-bob-0123456789", Some(limited)),
        ],
        ..http_config(&dir)
    };
    let url = start(mcp_config(&server), http).await;
    for era in [Era::Stateless, Era::Handshake] {
        let mut alice = Agent::with(&url, era, None, false, Some("token-alice-0123456789")).await;
        let alice_address = alice.address().await;
        // Claiming her own name is fine; claiming bob's is refused.
        alice.name = Some("alice".into());
        assert_eq!(alice.address().await, alice_address);
        alice.name = Some("bob".into());
        let (status, r, _) = alice.send("tools/list", json!({})).await;
        assert_eq!(status, 403, "{era:?}: {r}");
        assert!(
            r["error"]["message"]
                .as_str()
                .unwrap()
                .contains("belongs to client alice")
        );
        alice.name = None;

        let mut bob = Agent::with(&url, era, None, false, Some("token-bob-0123456789")).await;
        assert_ne!(bob.address().await, alice_address);
        // bob's own limits apply to bob only.
        let (_, r, _) = bob
            .send(
                "tools/call",
                json!({"name": "place_order",
                       "arguments": {"coin": "BTC", "side": "buy", "size": "0.01"}}),
            )
            .await;
        assert_eq!(r["result"]["isError"], true, "{r}");
        assert!(
            r["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("max_order_notional")
        );
        alice
            .tool(
                "place_order",
                json!({"coin": "BTC", "side": "buy", "size": "0.01"}),
            )
            .await;

        // Bob's token on alice's handshake session is refused.
        if era == Era::Handshake {
            let mut thief = Agent::with(&url, era, None, false, Some("token-bob-0123456789")).await;
            thief.session = alice.session.clone();
            assert_eq!(thief.send("tools/list", json!({})).await.0, 403);
        }
        let mut stranger = Agent {
            token: Some("wrong".into()),
            ..Agent::with(
                &url,
                Era::Stateless,
                Some("alice"),
                false,
                Some("token-alice-0123456789"),
            )
            .await
        };
        assert_eq!(stranger.send("tools/list", json!({})).await.0, 401);
        stranger.token = None;
        assert_eq!(stranger.send("tools/list", json!({})).await.0, 401);
    }
    std::fs::remove_dir_all(&dir).ok();
}

/// One request as `name` (header, or `_meta` when `in_meta`) with `token`: `initialize` on the
/// handshake era, `tools/call get_account` on the stateless one. Status, error message (if
/// any) and the account address (if served).
async fn try_as(
    url: &str,
    era: Era,
    name: Option<&str>,
    in_meta: bool,
    token: Option<&str>,
) -> (u16, String, Option<String>) {
    let mut a = Agent {
        http: reqwest::Client::new(),
        url: url.to_string(),
        era,
        name: name.map(str::to_string),
        in_meta,
        token: token.map(str::to_string),
        session: None,
        next: 0,
    };
    if era == Era::Handshake {
        let (status, r, session) = a
            .send(
                "initialize",
                json!({"protocolVersion": "2025-11-25", "capabilities": {},
                       "clientInfo": {"name": "test", "version": "0"}}),
            )
            .await;
        if status != 200 {
            return (
                status,
                r["error"]["message"].as_str().unwrap_or("").into(),
                None,
            );
        }
        a.session = session;
    }
    let (status, r, _) = a
        .send(
            "tools/call",
            json!({"name": "get_account", "arguments": {}}),
        )
        .await;
    if status != 200 {
        return (
            status,
            r["error"]["message"].as_str().unwrap_or("").into(),
            None,
        );
    }
    let account: Value =
        serde_json::from_str(r["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    (
        200,
        String::new(),
        account["address"].as_str().map(str::to_string),
    )
}

const SHARED: &str = "shared-token-0123456789";
const ALICE: &str = "token-alice-0123456789";

/// Every row of the policy: loopback or not, no token, the shared token, a clients file (and
/// both), the opt-out; names in the header and in `_meta`; both protocol eras. The rules of a
/// bind other than loopback are applied while listening on loopback (`assume_remote`): nothing
/// here listens beyond this machine.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn client_names_need_their_own_token_off_loopback() {
    use sb_mcp::http::Mode;
    let server = exchange().await;
    let dir = temp_dir("policy");
    let alice = || vec![ClientSpec::new("alice", ALICE, None)];
    struct Case {
        label: &'static str,
        remote: bool,
        shared: bool,
        file: bool,
        opt_out: bool,
        mode: Mode,
    }
    let case = |label, remote, shared, file, opt_out, mode| Case {
        label,
        remote,
        shared,
        file,
        opt_out,
        mode,
    };
    let cases = [
        case(
            "loopback, no token",
            false,
            false,
            false,
            false,
            Mode::Named { loopback: true },
        ),
        case(
            "loopback, shared token",
            false,
            true,
            false,
            false,
            Mode::Named { loopback: true },
        ),
        case(
            "loopback, clients file",
            false,
            false,
            true,
            false,
            Mode::PerClient {
                open_names: false,
                loopback: true,
            },
        ),
        case(
            "loopback, clients file + shared",
            false,
            true,
            true,
            false,
            Mode::PerClient {
                open_names: true,
                loopback: true,
            },
        ),
        case(
            "remote, shared token",
            true,
            true,
            false,
            false,
            Mode::Single,
        ),
        case(
            "remote, clients file",
            true,
            false,
            true,
            false,
            Mode::PerClient {
                open_names: false,
                loopback: false,
            },
        ),
        case(
            "remote, clients file + shared",
            true,
            true,
            true,
            false,
            Mode::PerClient {
                open_names: false,
                loopback: false,
            },
        ),
        case(
            "remote, shared + opt-out",
            true,
            true,
            false,
            true,
            Mode::Named { loopback: false },
        ),
        case(
            "remote, clients file + shared + opt-out",
            true,
            true,
            true,
            true,
            Mode::PerClient {
                open_names: true,
                loopback: false,
            },
        ),
    ];
    for c in cases {
        let http = HttpConfig {
            token: c.shared.then(|| SHARED.to_string()),
            clients: if c.file { alice() } else { Vec::new() },
            allow_unauthenticated_names: c.opt_out,
            assume_remote: c.remote,
            ..http_config(&dir.join(c.label.replace([' ', ',', '+'], "")))
        };
        assert_eq!(http.mode(), c.mode, "{}", c.label);
        let url = start(mcp_config(&server), http).await;
        // The token a caller without its own token holds.
        let held = c.shared.then_some(SHARED);
        // Names without a per-client token: accepted on loopback (if the bearer check lets
        // them through at all) or with the opt-out; refused with directions otherwise.
        let open = !c.remote || c.opt_out;
        for era in [Era::Stateless, Era::Handshake] {
            for in_meta in [false, true] {
                let (status, msg, carol) = try_as(&url, era, Some("carol"), in_meta, held).await;
                let at = format!("{} {era:?} in_meta={in_meta}: {msg}", c.label);
                match (held.is_some() || !c.file, open) {
                    (false, _) => assert_eq!(status, 401, "{at}"),
                    (true, true) => {
                        assert_eq!(status, 200, "{at}");
                        // carol is her own account, not the endpoint's.
                        let (_, _, default) = try_as(&url, era, None, false, held).await;
                        assert_ne!(carol, default, "{at}");
                    }
                    (true, false) => {
                        assert_eq!(status, 403, "{at}");
                        assert!(msg.contains("shadowbook mcp-clients add carol"), "{at}");
                        assert!(msg.contains("--http-clients"), "{at}");
                        assert!(!msg.contains(SHARED), "{at}");
                    }
                }
                if c.file {
                    // alice's own token is alice, on every row.
                    let (status, msg, _) =
                        try_as(&url, era, Some("alice"), in_meta, Some(ALICE)).await;
                    assert_eq!(status, 200, "{at} / alice: {msg}");
                    // Her name without her token is refused on every row, loopback included.
                    let (status, msg, _) = try_as(&url, era, Some("alice"), in_meta, held).await;
                    let expect = if held.is_some() { 403 } else { 401 };
                    assert_eq!(status, expect, "{at} / alice without her token: {msg}");
                    if status == 403 {
                        assert!(msg.contains("has its own token"), "{msg}");
                        assert!(!msg.contains(ALICE) && !msg.contains(SHARED), "{msg}");
                    }
                }
            }
            // No name: the endpoint's own account, whenever the bearer check passes.
            let (status, msg, _) = try_as(&url, era, None, false, held).await;
            let expect = if held.is_some() || !c.file { 200 } else { 401 };
            assert_eq!(status, expect, "{} {era:?} no name: {msg}", c.label);
            if c.shared || c.file {
                assert_eq!(
                    try_as(&url, era, None, false, None).await.0,
                    401,
                    "{}",
                    c.label
                );
            }
        }
    }

    // Not loopback and no token at all: refused before anything is bound.
    let err = serve_http(
        mcp_config(&server),
        HttpConfig {
            assume_remote: true,
            ..http_config(&dir)
        },
        |_| panic!("must not bind"),
    )
    .await
    .unwrap_err();
    assert!(
        err.contains("without a token") && err.contains("mcp-clients add"),
        "{err}"
    );
    std::fs::remove_dir_all(&dir).ok();
}

/// `add` writes a 0600 file holding only hashes; a running endpoint re-reads it, so a client
/// added, rotated or dropped takes effect at the next request, with no restart. A rotated
/// client keeps its account; its old token stops working.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn add_rotate_and_drop_take_effect_without_a_restart() {
    use sb_mcp::clients::ClientsFile;
    let server = exchange().await;
    let dir = temp_dir("file");
    let file = ClientsFile::new(dir.join("conf/mcp-clients.toml"));
    let mut tokens: Vec<String> = ["alice", "bob", "carol"]
        .iter()
        .map(|n| file.add(n).unwrap())
        .collect();
    assert!(tokens.iter().all(|t| t.len() == 64), "{tokens:?}");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(file.path()).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "{mode:o}");
        assert!(!file.too_open());
    }
    let text = std::fs::read_to_string(file.path()).unwrap();
    for t in &tokens {
        assert!(!text.contains(t.as_str()), "the file holds a token: {text}");
    }
    assert_eq!(text.matches("token_sha256 = ").count(), 3, "{text}");
    assert!(file.add("alice").unwrap_err().contains("rotate alice"));
    assert!(file.add("no spaces").is_err());
    assert!(
        file.rotate("nobody")
            .unwrap_err()
            .contains("mcp-clients add nobody")
    );

    // An operator's hand-written limit on bob survives rotations of others.
    let mut text = std::fs::read_to_string(file.path()).unwrap();
    text = text.replace(
        "[clients.bob]\n",
        "[clients.bob]\n# bob trades small\nmax_order_notional = 50\n",
    );
    std::fs::write(file.path(), &text).unwrap();

    let http = HttpConfig {
        clients_file: Some(file.clone()),
        assume_remote: true,
        ..http_config(&dir.join("keys"))
    };
    let url = start(mcp_config(&server), http).await;
    let mut addresses = Vec::new();
    for t in &tokens {
        let (status, msg, a) = try_as(&url, Era::Stateless, None, false, Some(t)).await;
        assert_eq!(status, 200, "{msg}");
        addresses.push(a.unwrap());
    }
    assert_eq!(addresses.iter().collect::<BTreeSet<_>>().len(), 3);

    for era in [Era::Stateless, Era::Handshake] {
        // A handshake session opened with the old token, kept across the rotation.
        let old = file.names().unwrap();
        assert_eq!(old, ["alice", "bob", "carol"]);
        let before = file.stamp();
        let mut open = Agent::with(&url, Era::Handshake, None, false, Some(&tokens[0])).await;
        let new = file.rotate("alice").unwrap();
        assert_ne!(file.stamp(), before);
        assert_ne!(new, tokens[0]);
        let (status, _, _) = try_as(&url, era, None, false, Some(&tokens[0])).await;
        assert_eq!(status, 401, "{era:?}: the old token still works");
        assert_eq!(open.send("tools/list", json!({})).await.0, 401, "{era:?}");
        let (status, msg, a) = try_as(&url, era, Some("alice"), false, Some(&new)).await;
        assert_eq!(status, 200, "{msg}");
        assert_eq!(
            a.as_deref(),
            Some(addresses[0].as_str()),
            "rotation kept her account"
        );
        // The other clients' tokens are untouched.
        assert_eq!(
            try_as(&url, era, None, false, Some(&tokens[2])).await.0,
            200
        );
        let text = std::fs::read_to_string(file.path()).unwrap();
        assert!(
            text.contains("# bob trades small\nmax_order_notional = 50"),
            "{text}"
        );
        assert_eq!(text.matches("token_sha256 = ").count(), 3, "{text}");
        // The next era rotates again, from this token.
        tokens[0] = new;
    }

    // bob's limit came from the file.
    let mut bob = Agent::with(&url, Era::Stateless, None, false, Some(&tokens[1])).await;
    let (_, r, _) = bob
        .send(
            "tools/call",
            json!({"name": "place_order",
                   "arguments": {"coin": "BTC", "side": "buy", "size": "0.01"}}),
        )
        .await;
    assert!(
        r["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("max_order_notional"),
        "{r}"
    );

    // Added while running: served at once, its own account.
    let dave = file.add("dave").unwrap();
    let (status, msg, a) = try_as(&url, Era::Handshake, None, false, Some(&dave)).await;
    assert_eq!(status, 200, "{msg}");
    assert!(!addresses.contains(&a.unwrap()));

    // A file that no longer parses keeps the clients as they were; fixed, it is read again.
    let good = std::fs::read_to_string(file.path()).unwrap();
    std::fs::write(
        file.path(),
        format!("{good}\n[clients.eve\ntoken = \"{SHARED}\"\n"),
    )
    .unwrap();
    assert_eq!(
        try_as(&url, Era::Stateless, None, false, Some(&dave))
            .await
            .0,
        200
    );
    std::fs::write(file.path(), &good).unwrap();

    // Dropped: refused at the next request.
    assert!(file.drop_client("bob").unwrap());
    assert!(!file.drop_client("bob").unwrap());
    assert_eq!(
        try_as(&url, Era::Stateless, None, false, Some(&tokens[1]))
            .await
            .0,
        401
    );
    assert_eq!(
        try_as(&url, Era::Stateless, None, false, Some(&tokens[2]))
            .await
            .0,
        200
    );

    // The file gone: every per-client token is refused, and the endpoint does not fall open.
    std::fs::rename(file.path(), dir.join("moved.toml")).unwrap();
    assert_eq!(
        try_as(&url, Era::Stateless, None, false, Some(&tokens[2]))
            .await
            .0,
        401
    );
    assert_eq!(try_as(&url, Era::Stateless, None, false, None).await.0, 401);
    assert_eq!(
        try_as(&url, Era::Stateless, Some("carol"), false, None)
            .await
            .0,
        401
    );
    std::fs::remove_dir_all(&dir).ok();
}
