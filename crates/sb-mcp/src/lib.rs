//! A [Model Context Protocol](https://modelcontextprotocol.io) server that lets an LLM agent
//! paper-trade on a running Shadowbook.
//!
//! It speaks MCP over stdio (newline-delimited JSON-RPC 2.0) and Streamable HTTP ([`http`]), in
//! the stateless 2026-07-28 revision and the `initialize` revisions before it (2025-11-25 back
//! to 2024-11-05), chosen per request ([`Session::handle`]). It turns each tool call into the
//! same signed `/exchange` and `/info` requests a Hyperliquid SDK would send, plus a few calls to
//! Shadowbook's admin API for things only a paper venue can do: funding or resetting the account
//! and showing where a resting order sits in the queue.
//!
//! The signing key is a throwaway one the server creates on first use and keeps in a file; it
//! never holds funds anywhere. Every tool answer carries `"paper": true` so a transcript can
//! never be mistaken for real trading.

use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use rust_decimal::prelude::*;
use sb_signing::Source;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};

pub mod clients;
pub mod http;
pub mod outcomes;
mod slim;
mod tape;
mod watch;

/// Handshake-era protocol revisions (a client opens with `initialize`), newest first.
pub(crate) const PROTOCOL_VERSIONS: &[&str] =
    &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

/// Stateless protocol revisions: every request carries its version, capabilities and client in
/// `params._meta`, and there is no `initialize`. Newest first.
pub(crate) const MODERN_VERSIONS: &[&str] = &["2026-07-28"];

pub(crate) const META_VERSION: &str = "io.modelcontextprotocol/protocolVersion";
const META_CAPABILITIES: &str = "io.modelcontextprotocol/clientCapabilities";
const META_SERVER_INFO: &str = "io.modelcontextprotocol/serverInfo";
pub(crate) const META_SUBSCRIPTION: &str = "io.modelcontextprotocol/subscriptionId";

/// JSON-RPC error codes the 2026-07-28 revision defines.
pub(crate) const HEADER_MISMATCH: i64 = -32020;
const UNSUPPORTED_PROTOCOL_VERSION: i64 = -32022;

/// How long a client may cache an answer that only changes with a new server build.
const STATIC_TTL_MS: u64 = 3_600_000;

/// Whether a message speaks a stateless revision (2026-07-28 and later) rather than the
/// `initialize` handshake. The per-request version decides; `server/discover` and
/// `subscriptions/listen` exist only in the stateless revisions.
pub(crate) fn is_modern(msg: &Value) -> bool {
    msg.get("params")
        .and_then(|p| p.get("_meta"))
        .and_then(|m| m.get(META_VERSION))
        .is_some()
        || matches!(
            msg.get("method").and_then(Value::as_str),
            Some("server/discover" | "subscriptions/listen")
        )
}

/// The version a stateless request declares, once its `_meta` envelope is well formed.
pub(crate) fn modern_version(msg: &Value) -> Result<&str, RpcError> {
    let meta = msg.get("params").and_then(|p| p.get("_meta"));
    let ok = meta
        .and_then(Value::as_object)
        .is_some_and(|m| m.contains_key(META_VERSION) && m.contains_key(META_CAPABILITIES));
    if !ok {
        return Err(RpcError::new(
            -32602,
            format!("params._meta must carry {META_VERSION} and {META_CAPABILITIES}"),
        ));
    }
    meta.and_then(|m| m[META_VERSION].as_str())
        .ok_or_else(|| RpcError::new(-32602, format!("{META_VERSION} must be a string")))
}

/// Every revision this server speaks, newest first.
fn all_versions() -> Vec<&'static str> {
    MODERN_VERSIONS
        .iter()
        .chain(PROTOCOL_VERSIONS)
        .copied()
        .collect()
}

fn server_info() -> Value {
    json!({
        "name": "shadowbook",
        "title": "Shadowbook paper trading",
        "version": env!("CARGO_PKG_VERSION"),
    })
}

fn capabilities() -> Value {
    json!({
        "tools": {"listChanged": false},
        "resources": {"listChanged": false, "subscribe": true},
        "prompts": {"listChanged": false},
    })
}

/// A JSON-RPC error on its way out.
#[derive(Debug)]
pub(crate) struct RpcError {
    code: i64,
    message: String,
    data: Option<Value>,
}

impl RpcError {
    pub(crate) fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    pub(crate) fn reply(&self, id: &Value) -> Value {
        let mut e = json!({"code": self.code, "message": self.message});
        if let Some(data) = &self.data {
            e["data"] = data.clone();
        }
        json!({"jsonrpc": "2.0", "id": id, "error": e})
    }
}

const INSTRUCTIONS: &str = "Paper trading on Shadowbook: a local exchange that mirrors \
Hyperliquid's live mainnet order book and fills orders with a queue model. No real money is \
involved and nothing reaches Hyperliquid. Prices and sizes are decimal strings in Hyperliquid's \
units. Perpetuals, builder-dex (HIP-3) perps such as xyz:XYZ100, spot pairs such as @107, and \
HIP-4 outcome (prediction) markets: list_outcomes shows each question \
with its Yes and No coins (#<n>), which trade in whole shares at prices between 0 and 1, paid \
from spot USDC (transfer_usdc moves it). Use session_annotate to record why you made each \
decision before the order; get_journal shows the notes next to the fills. The \
shadowbook://rules resource lists the operator's limits and conventions. Instead of polling, \
subscribe to shadowbook://orders, fills, account or journal: the server says when a fill lands \
or an order changes state.";

/// Where the server is and which key signs.
#[derive(Debug, Clone)]
pub struct McpConfig {
    /// Shadowbook's base URL, e.g. `http://127.0.0.1:3001`.
    pub url: String,
    /// The throwaway signing key.
    pub key: [u8; 32],
    /// Bearer token for the admin API, when the server was started with one.
    pub admin_token: Option<String>,
    /// Limits the operator puts on the agent's orders.
    pub limits: RiskLimits,
}

/// Limits on what the agent may send, checked before an order leaves the MCP server.
#[derive(Debug, Clone, Default)]
pub struct RiskLimits {
    /// Largest size x price of one order, in USDC.
    pub max_order_notional: Option<Decimal>,
    /// The only coins the agent may trade.
    pub coins: Option<Vec<String>>,
    /// Largest position, size x price in USDC, an order may grow to.
    pub max_position_notional: Option<Decimal>,
    /// Highest leverage `set_leverage` may set.
    pub max_leverage: Option<u64>,
    /// Most resting orders at once (bracket legs count).
    pub max_open_orders: Option<usize>,
    /// Refuse a price more than this many basis points through the mid.
    pub price_band_bps: Option<u64>,
}

/// Reads a hex private key from `path`, or creates a random one there (mode 0600 on Unix).
pub fn load_or_create_key(path: &Path) -> Result<[u8; 32], String> {
    if path.exists() {
        let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        return parse_key(text.trim()).map_err(|e| format!("{}: {e}", path.display()));
    }
    let mut key = [0u8; 32];
    getrandom::fill(&mut key).map_err(|e| format!("no randomness: {e}"))?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    std::io::Write::write_all(&mut file, format!("0x{}\n", hex(&key)).as_bytes())
        .map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(key)
}

/// Parses a 32-byte key written as 64 hex digits, with or without `0x`.
pub fn parse_key(text: &str) -> Result<[u8; 32], String> {
    let digits = text.strip_prefix("0x").unwrap_or(text);
    if digits.len() != 64 {
        return Err("a private key is 64 hex digits".into());
    }
    let mut key = [0u8; 32];
    for (i, byte) in key.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&digits[2 * i..2 * i + 2], 16)
            .map_err(|_| "a private key is 64 hex digits".to_string())?;
    }
    Ok(key)
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Serves MCP on stdin and stdout until stdin closes.
pub async fn serve_stdio(cfg: McpConfig) -> Result<(), String> {
    serve(cfg, tokio::io::stdin(), tokio::io::stdout()).await
}

/// Serves MCP on any reader and writer (one JSON-RPC message per line).
pub async fn serve<R, W>(cfg: McpConfig, reader: R, mut writer: W) -> Result<(), String>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let session = Session::new(cfg)?;
    // Replies and pushed notifications (resource updates) share one writer.
    let (out, mut queue) = tokio::sync::mpsc::unbounded_channel::<Value>();
    session.watch.set_sink(out.clone());
    let read = async move {
        let mut lines = BufReader::new(reader).lines();
        let mut result = Ok(());
        loop {
            let line = match lines.next_line().await {
                Ok(Some(line)) => line,
                Ok(None) => break,
                Err(e) => {
                    result = Err(e.to_string());
                    break;
                }
            };
            if line.trim().is_empty() {
                continue;
            }
            let reply = match serde_json::from_str::<Value>(&line) {
                // A listen stream's acknowledgment and updates go straight to the writer.
                Ok(msg) if msg["method"] == "subscriptions/listen" => {
                    session.listen(&msg, out.clone()).err()
                }
                Ok(msg) => session.handle(&msg).await,
                Err(e) => Some(rpc_error(
                    &Value::Null,
                    -32700,
                    &format!("parse error: {e}"),
                )),
            };
            if let Some(reply) = reply
                && out.send(reply).is_err()
            {
                break;
            }
        }
        // Closing every sender ends the writer once the queue is drained.
        session.watch.stop();
        drop(session);
        drop(out);
        result
    };
    let write = async {
        while let Some(msg) = queue.recv().await {
            let mut text = msg.to_string();
            text.push('\n');
            writer
                .write_all(text.as_bytes())
                .await
                .map_err(|e| e.to_string())?;
            writer.flush().await.map_err(|e| e.to_string())?;
        }
        Ok::<(), String>(())
    };
    let (read, write) = tokio::join!(read, write);
    read.and(write)
}

pub(crate) fn rpc_error(id: &Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

/// The answer to a stateless request for a revision this server does not speak: the client
/// retries with one from `supported`, or falls back to `initialize` for a handshake revision.
fn unsupported_version(requested: &str) -> RpcError {
    RpcError {
        code: UNSUPPORTED_PROTOCOL_VERSION,
        message: "Unsupported protocol version".into(),
        data: Some(json!({"supported": all_versions(), "requested": requested})),
    }
}

/// What a stateless result carries besides its payload: `resultType`, the server's identity,
/// and for listings and reads how long a client may cache them. Lists and discovery only
/// change with a new build; resources show the account, which can change at any moment.
fn decorate(method: &str, result: &mut Value) {
    let Some(obj) = result.as_object_mut() else {
        return;
    };
    obj.insert("resultType".into(), json!("complete"));
    let meta = obj.entry("_meta").or_insert_with(|| json!({}));
    if let Some(meta) = meta.as_object_mut() {
        meta.insert(META_SERVER_INFO.into(), server_info());
    }
    let cache = match method {
        "server/discover"
        | "tools/list"
        | "prompts/list"
        | "resources/list"
        | "resources/templates/list" => Some((STATIC_TTL_MS, "public")),
        "resources/read" => Some((0, "private")),
        _ => None,
    };
    if let Some((ttl, scope)) = cache {
        obj.insert("ttlMs".into(), json!(ttl));
        obj.insert("cacheScope".into(), json!(scope));
    }
}

/// One agent's connection: the HTTP client, its key and address.
pub struct Session {
    cfg: McpConfig,
    http: reqwest::Client,
    address: String,
    /// The last nonce signed with this key, shared by every session in the process that signs
    /// with it: two sessions of one account must not sign the same millisecond twice.
    last_nonce: std::sync::Arc<AtomicU64>,
    halted: AtomicBool,
    /// The sub-account the tools act on (`use_account`), or `None` for the master account.
    active: Mutex<Option<SubAccount>>,
    /// Every note this session wrote (`session_annotate`), with the orders each explains.
    notes: Mutex<Vec<Note>>,
    /// Where the notes are kept between runs, for a named client; `None` keeps them in memory.
    journal: Option<std::path::PathBuf>,
    /// The last `meta` answer of each perp dex (`""` the first) and when it was read: every
    /// order and market tool needs the asset index, and `meta` weighs 20 of the 1200 a minute
    /// the server allows per IP.
    meta: Mutex<std::collections::HashMap<String, (std::time::Instant, Value)>>,
    /// Public trade tapes kept for `get_order_flow`.
    tapes: tape::Tapes,
    /// Resource subscriptions and the websocket that tells us when to push updates.
    watch: watch::Watch,
}

/// How long a `meta` answer is reused. New listings appear within this.
const META_TTL: std::time::Duration = std::time::Duration::from_secs(60);

/// A sub-account selected with `use_account`.
#[derive(Clone, Debug)]
struct SubAccount {
    name: String,
    address: String,
}

/// The nonce counter of one signing address, shared within the process.
fn nonce_for(address: &str) -> std::sync::Arc<AtomicU64> {
    static NONCES: Mutex<Option<std::collections::HashMap<String, std::sync::Arc<AtomicU64>>>> =
        Mutex::new(None);
    let mut map = NONCES.lock().expect("nonces");
    map.get_or_insert_with(Default::default)
        .entry(address.to_string())
        .or_default()
        .clone()
}

/// One note in the session journal.
#[derive(Clone, Debug)]
struct Note {
    time: u64,
    account: String,
    kind: String,
    text: String,
    tags: Vec<String>,
    /// Orders it explains: given as `oid`, or the next order placed after it.
    oids: Vec<u64>,
    /// Waiting to be linked to the next order this session places.
    pending: bool,
}

impl Note {
    fn to_json(&self) -> Value {
        json!({"time": self.time, "account": self.account, "kind": self.kind, "text": self.text,
               "tags": self.tags, "oids": self.oids, "pending": self.pending})
    }

    fn from_json(v: &Value) -> Option<Note> {
        Some(Note {
            time: v["time"].as_u64()?,
            account: v["account"].as_str()?.to_string(),
            kind: v["kind"].as_str()?.to_string(),
            text: v["text"].as_str()?.to_string(),
            tags: v["tags"]
                .as_array()?
                .iter()
                .filter_map(|t| t.as_str().map(str::to_string))
                .collect(),
            oids: v["oids"]
                .as_array()?
                .iter()
                .filter_map(Value::as_u64)
                .collect(),
            pending: v["pending"].as_bool()?,
        })
    }
}

impl Session {
    /// Keeps the journal in `path` (a JSON array of notes), loading what is there: a client
    /// that comes back finds its notes.
    pub fn with_journal(mut self, path: std::path::PathBuf) -> Result<Self, String> {
        if path.exists() {
            let text =
                std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            let list: Value =
                serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
            let notes = list
                .as_array()
                .ok_or_else(|| format!("{}: not a list of notes", path.display()))?
                .iter()
                .filter_map(Note::from_json)
                .collect();
            *self.notes.get_mut().map_err(|_| "journal lock")? = notes;
        }
        self.journal = Some(path);
        Ok(self)
    }

    /// Writes the journal to its file, if it has one (a temporary file, then a rename).
    fn save_journal(&self, notes: &[Note]) {
        let Some(path) = &self.journal else {
            return;
        };
        let text = Value::Array(notes.iter().map(Note::to_json).collect()).to_string();
        let tmp = path.with_extension("tmp");
        if std::fs::write(&tmp, text).is_ok() {
            let _ = std::fs::rename(&tmp, path);
        }
    }

    /// Derives the address and builds the HTTP client.
    pub fn new(cfg: McpConfig) -> Result<Self, String> {
        let address = sb_signing::address_from_private_key(&cfg.key)
            .map_err(|e| e.to_string())?
            .to_string();
        Ok(Self {
            cfg: McpConfig {
                url: cfg.url.trim_end_matches('/').to_string(),
                ..cfg
            },
            http: reqwest::Client::new(),
            last_nonce: nonce_for(&address),
            address,
            halted: AtomicBool::new(false),
            active: Mutex::new(None),
            notes: Mutex::new(Vec::new()),
            journal: None,
            meta: Mutex::new(Default::default()),
            tapes: Default::default(),
            watch: Default::default(),
        })
    }

    /// The server's websocket URL.
    fn ws_url(&self) -> String {
        format!(
            "{}/ws",
            self.cfg
                .url
                .replacen("https://", "wss://", 1)
                .replacen("http://", "ws://", 1)
        )
    }

    /// The paper account's address (the master account, whose key signs).
    pub fn address(&self) -> &str {
        &self.address
    }

    /// The account the tools act on: the sub-account chosen with `use_account`, else the master.
    fn user(&self) -> String {
        self.active_sub()
            .map(|s| s.address)
            .unwrap_or_else(|| self.address.clone())
    }

    fn active_sub(&self) -> Option<SubAccount> {
        self.active.lock().ok().and_then(|a| a.clone())
    }

    /// Answers one JSON-RPC message; `None` for notifications.
    ///
    /// Both protocol eras share this entry point. A request whose `params._meta` declares a
    /// stateless revision (2026-07-28) is checked and answered by that revision's rules: its
    /// version must be one this server speaks, and the result carries `resultType`, the
    /// server's identity and caching hints. Anything else follows the `initialize` handshake
    /// revisions, so clients written for 2025-11-25 and earlier see no change.
    pub async fn handle(&self, msg: &Value) -> Option<Value> {
        self.handle_on(msg, watch::STDIO).await
    }

    /// [`Session::handle`] for one handshake-era connection: `resources/subscribe` adds to
    /// `conn`'s set (from [`Session::attach`]). Several connections can share this session.
    pub(crate) async fn handle_on(&self, msg: &Value, conn: u64) -> Option<Value> {
        let method = msg.get("method").and_then(Value::as_str);
        let Some(id) = msg.get("id").filter(|id| !id.is_null()) else {
            // Notifications (`notifications/initialized`, `notifications/cancelled`, ...) and
            // responses to requests we never send need no answer. Cancelling a
            // `subscriptions/listen` request ends that stream (stdio's way to close one).
            if method == Some("notifications/cancelled")
                && let Some(request) = msg.get("params").and_then(|p| p.get("requestId"))
            {
                self.watch.cancel(request);
            }
            return None;
        };
        let Some(method) = method else {
            return Some(rpc_error(id, -32600, "missing method"));
        };
        let params = msg.get("params").cloned().unwrap_or(Value::Null);
        if !is_modern(msg) {
            return Some(match self.dispatch(method, &params, false, conn).await {
                Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
                Err(e) => e.reply(id),
            });
        }
        let outcome = match modern_version(msg) {
            Err(e) => Err(e),
            Ok(v) if !MODERN_VERSIONS.contains(&v) => Err(unsupported_version(v)),
            Ok(_) => self.dispatch(method, &params, true, conn).await,
        };
        Some(match outcome {
            Ok(mut result) => {
                decorate(method, &mut result);
                json!({"jsonrpc": "2.0", "id": id, "result": result})
            }
            Err(e) => e.reply(id),
        })
    }

    /// Opens a `subscriptions/listen` stream: checks the request, sends the acknowledgment to
    /// `sink`, and from then on sends `notifications/resources/updated` there for every
    /// subscribed resource that changes, each tagged with the request's id. Returns the
    /// stream's handle for [`watch::Watch::unlisten`], or the error reply.
    pub(crate) fn listen(
        &self,
        msg: &Value,
        sink: tokio::sync::mpsc::UnboundedSender<Value>,
    ) -> Result<u64, Value> {
        let id = msg.get("id").filter(|id| !id.is_null()).cloned();
        let Some(id) = id else {
            return Err(rpc_error(
                &Value::Null,
                -32600,
                "subscriptions/listen is a request: it needs an id",
            ));
        };
        match modern_version(msg) {
            Err(e) => return Err(e.reply(&id)),
            Ok(v) if !MODERN_VERSIONS.contains(&v) => return Err(unsupported_version(v).reply(&id)),
            Ok(_) => {}
        }
        // Only resource updates can happen here (the tool, prompt and resource lists never
        // change), and only for resources that exist: the acknowledgment names what is honored.
        let known = resource_list();
        let uris: std::collections::BTreeSet<String> =
            msg["params"]["notifications"]["resourceSubscriptions"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .filter(|u| known.iter().any(|r| r["uri"] == *u))
                .map(str::to_string)
                .collect();
        let mut honored = json!({});
        if !uris.is_empty() {
            honored["resourceSubscriptions"] = json!(uris);
        }
        let ack = json!({
            "jsonrpc": "2.0",
            "method": "notifications/subscriptions/acknowledged",
            "params": {"_meta": {META_SUBSCRIPTION: id}, "notifications": honored},
        });
        // The acknowledgment goes first: nothing is registered yet that could overtake it.
        let _ = sink.send(ack);
        let token = self.watch.listen(id, uris, sink);
        self.watch.follow(&self.ws_url(), &self.user());
        Ok(token)
    }

    /// Stops following the account (the client left memory).
    pub(crate) fn stop(&self) {
        self.watch.stop();
    }

    /// A handshake-era connection to this session whose subscription updates go to `sink`.
    pub(crate) fn attach(&self, sink: tokio::sync::mpsc::UnboundedSender<Value>) -> u64 {
        self.watch.attach(sink)
    }

    /// Ends a listen stream opened with [`Session::listen`], or a connection from
    /// [`Session::attach`].
    pub(crate) fn unlisten(&self, token: u64) {
        self.watch.unlisten(token);
    }

    /// Runs one method. `modern` is the stateless revision, which drops `ping`,
    /// `resources/subscribe` and `resources/unsubscribe`, adds `server/discover`, and reports
    /// a missing resource as invalid params rather than -32002.
    async fn dispatch(
        &self,
        method: &str,
        params: &Value,
        modern: bool,
        conn: u64,
    ) -> Result<Value, RpcError> {
        let not_found = |uri: &str| {
            RpcError::new(
                if modern { -32602 } else { -32002 },
                format!("resource not found: {uri}"),
            )
        };
        let result = match method {
            "initialize" if !modern => {
                let asked = params.get("protocolVersion").and_then(Value::as_str);
                let version = asked
                    .filter(|v| PROTOCOL_VERSIONS.contains(v))
                    .unwrap_or(PROTOCOL_VERSIONS[0]);
                json!({
                    "protocolVersion": version,
                    "capabilities": capabilities(),
                    "serverInfo": server_info(),
                    "instructions": INSTRUCTIONS,
                })
            }
            "server/discover" if modern => json!({
                "supportedVersions": MODERN_VERSIONS,
                "capabilities": capabilities(),
                "instructions": INSTRUCTIONS,
            }),
            "subscriptions/listen" if modern => {
                return Err(RpcError::new(
                    -32603,
                    "subscriptions/listen needs a stream: send it over stdio or HTTP",
                ));
            }
            "ping" if !modern => json!({}),
            "tools/list" => json!({"tools": tool_list()}),
            "resources/list" => json!({"resources": resource_list()}),
            "resources/templates/list" => json!({"resourceTemplates": []}),
            "resources/read" => {
                let Some(uri) = params.get("uri").and_then(Value::as_str) else {
                    return Err(RpcError::new(-32602, "resources/read needs a uri"));
                };
                let (mime, text) = match uri {
                    RULES_URI => ("text/markdown", self.rules_text()),
                    ACCOUNT_URI | JOURNAL_URI | ORDERS_URI | FILLS_URI => {
                        let tool = match uri {
                            ACCOUNT_URI => "get_account",
                            JOURNAL_URI => "get_journal",
                            ORDERS_URI => "get_open_orders",
                            _ => "get_user_fills",
                        };
                        match self.call_tool(tool, &json!({})).await {
                            Ok(mut v) => {
                                slim::slim(tool, &mut v);
                                v["paper"] = json!(true);
                                ("application/json", v.to_string())
                            }
                            Err(e) => return Err(RpcError::new(-32603, e)),
                        }
                    }
                    _ => return Err(not_found(uri)),
                };
                json!({"contents": [{"uri": uri, "mimeType": mime, "text": text}]})
            }
            // 2026-07-28 replaced these with subscriptions/listen.
            "resources/subscribe" | "resources/unsubscribe" if !modern => {
                let Some(uri) = params.get("uri").and_then(Value::as_str) else {
                    return Err(RpcError::new(-32602, format!("{method} needs a uri")));
                };
                if !resource_list().iter().any(|r| r["uri"] == uri) {
                    return Err(not_found(uri));
                }
                if method == "resources/subscribe" {
                    self.watch.subscribe(conn, uri);
                    self.watch.follow(&self.ws_url(), &self.user());
                } else {
                    self.watch.unsubscribe(conn, uri);
                }
                json!({})
            }
            "prompts/list" => json!({"prompts": prompt_list()}),
            "prompts/get" => {
                let name = params.get("name").and_then(Value::as_str).unwrap_or("");
                let args = params.get("arguments").cloned().unwrap_or(json!({}));
                match prompt(name, &args) {
                    Ok(p) => p,
                    Err(e) => return Err(RpcError::new(-32602, e)),
                }
            }
            "tools/call" => {
                let Some(name) = params.get("name").and_then(Value::as_str) else {
                    return Err(RpcError::new(-32602, "tools/call needs a name"));
                };
                if !tool_list().iter().any(|t| t["name"] == name) {
                    return Err(RpcError::new(-32602, format!("unknown tool {name}")));
                }
                let mut args = params.get("arguments").cloned().unwrap_or(json!({}));
                let verbose = args
                    .as_object_mut()
                    .and_then(|m| m.remove("verbose"))
                    .is_some_and(|v| v == true);
                let result = self.call_tool(name, &args).await.map(|mut v| {
                    if !verbose {
                        slim::slim(name, &mut v);
                    }
                    v
                });
                // use_account and friends can change whose updates the subscriptions follow.
                self.watch.follow(&self.ws_url(), &self.user());
                match result {
                    Ok(mut value) => {
                        if let Some(obj) = value.as_object_mut() {
                            obj.insert("paper".into(), Value::Bool(true));
                        }
                        json!({
                            "content": [{"type": "text", "text": value.to_string()}],
                            "isError": false,
                        })
                    }
                    Err(message) => json!({
                        "content": [{"type": "text", "text": message}],
                        "isError": true,
                    }),
                }
            }
            _ => {
                return Err(RpcError::new(-32601, format!("method not found: {method}")));
            }
        };
        Ok(result)
    }

    /// Runs one tool. Errors are messages for the model, not protocol errors.
    pub async fn call_tool(&self, name: &str, args: &Value) -> Result<Value, String> {
        match name {
            "get_market" => self.get_market(args).await,
            "get_account" => self.get_account().await,
            "get_open_orders" => {
                let orders = self
                    .info(json!({"type": "frontendOpenOrders", "user": self.user()}))
                    .await?;
                Ok(json!({"orders": orders}))
            }
            "get_user_fills" => {
                let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(20) as usize;
                let mut fills = self.fills(args).await?;
                let (pnl, fees) = fills.iter().fold((Decimal::ZERO, Decimal::ZERO), |acc, f| {
                    (acc.0 + dec_of(&f["closedPnl"]), acc.1 + dec_of(&f["fee"]))
                });
                let matched = fills.len();
                fills.truncate(limit);
                Ok(json!({
                    "fills": fills,
                    "matched": matched,
                    "totals": {
                        "closedPnl": usd_text(pnl),
                        "fees": usd_text(fees),
                        "net": usd_text(pnl - fees),
                    },
                    "note": "totals cover every matched fill, not only the ones shown",
                }))
            }
            "place_order" => self.place_order(args).await,
            "cancel_order" => {
                let coin = string_arg(args, "coin")?;
                let asset = self.asset(&coin).await?.index;
                let action = match (
                    args.get("oid").and_then(Value::as_u64),
                    args.get("cloid").and_then(Value::as_str),
                ) {
                    (Some(oid), _) => {
                        json!({"type": "cancel", "cancels": [{"a": asset, "o": oid}]})
                    }
                    (None, Some(cloid)) => json!({"type": "cancelByCloid",
                        "cancels": [{"asset": asset, "cloid": cloid_arg(cloid)?}]}),
                    (None, None) => return Err("give \"oid\" or \"cloid\"".into()),
                };
                Ok(json!({"response": self.exchange(action).await?}))
            }
            "cancel_all" => self.cancel_all(args).await,
            "preview_order" => self.preview_order(args).await,
            "estimate_fill" => {
                let coin = string_arg(args, "coin")?;
                let is_buy = side_arg(args)?;
                let asset = self.asset(&coin).await?;
                let size = match (args.get("size"), args.get("size_usd")) {
                    (Some(v), _) if !v.is_null() => {
                        decimal_arg(args, "size")?.parse().unwrap_or_default()
                    }
                    (_, Some(v)) if !v.is_null() => {
                        let usd: Decimal =
                            decimal_arg(args, "size_usd")?.parse().unwrap_or_default();
                        (usd / self.mid(&coin).await?)
                            .round_dp_with_strategy(asset.sz_decimals, RoundingStrategy::ToZero)
                    }
                    _ => return Err("give \"size\" or \"size_usd\"".into()),
                };
                self.walk(&coin, is_buy, size).await
            }
            "close_all" => {
                if args.get("confirm").and_then(Value::as_bool) != Some(true) {
                    return Err("close_all cancels every order and closes every position; call it again with confirm: true".into());
                }
                let cancelled = self.cancel_all(&json!({})).await?;
                let state = self
                    .info(json!({"type": "clearinghouseState", "user": self.user()}))
                    .await?;
                let coins: Vec<String> = state["assetPositions"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|p| p["position"]["coin"].as_str().map(str::to_string))
                    .collect();
                let mut closed = Vec::new();
                for coin in coins {
                    let r = self.close_position(&json!({"coin": coin})).await;
                    closed.push(
                        json!({"coin": coin, "result": r.unwrap_or_else(|e| json!({"error": e}))}),
                    );
                }
                Ok(json!({"cancelled": cancelled["cancelled"], "closed": closed}))
            }
            "halt_trading" => {
                self.halted.store(true, Ordering::Relaxed);
                let cancelled = self.cancel_all(&json!({})).await?;
                Ok(json!({"halted": true, "cancelled": cancelled["cancelled"],
                          "note": "only reduce-only orders, cancels and closes are allowed until the operator restarts the MCP server"}))
            }
            "get_recent_trades" => {
                let coin = string_arg(args, "coin")?;
                let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(20) as usize;
                let trades = self
                    .info(json!({"type": "recentTrades", "coin": coin}))
                    .await?;
                // Newest first whatever order upstream or the replay cache uses.
                let mut rows: Vec<Value> = trades.as_array().cloned().unwrap_or_default();
                rows.sort_by_key(|t| std::cmp::Reverse((t["time"].as_u64(), t["tid"].as_u64())));
                let rows: Vec<Value> = rows
                    .iter()
                    .take(limit)
                    .map(|t| json!({"time": t["time"], "px": t["px"], "sz": t["sz"], "side": t["side"]}))
                    .collect();
                Ok(json!({"coin": coin, "trades": rows}))
            }
            "list_markets" => self.list_markets(args).await,
            "list_outcomes" => self.list_outcomes(args).await,
            "challenge_status" => self.challenge_status().await,
            "leaderboard" => self.leaderboard(args).await,
            "transfer_usdc" => self.transfer_usdc(args).await,
            "get_performance" => self.performance().await,
            "wait_for" => self.wait_for(args).await,
            "modify_order" => self.modify_order(args).await,
            "close_position" => self.close_position(args).await,
            "set_position_tpsl" => self.set_position_tpsl(args).await,
            "place_trailing_stop" => self.trailing_stop(args).await,
            "place_twap" => self.twap(args).await,
            "cancel_twap" => {
                let coin = string_arg(args, "coin")?;
                let id = args
                    .get("twap_id")
                    .and_then(Value::as_u64)
                    .ok_or("\"twap_id\" is required")?;
                let asset = self.asset(&coin).await?.index;
                let r = self
                    .exchange(json!({"type": "twapCancel", "a": asset, "t": id}))
                    .await?;
                twap_status(&r)?;
                Ok(json!({"cancelled": id}))
            }
            "get_candles" => self.candles(args).await,
            "get_funding_history" => {
                let coin = string_arg(args, "coin")?;
                let hours = args
                    .get("hours")
                    .and_then(Value::as_u64)
                    .unwrap_or(24)
                    .clamp(1, 500);
                let start = now_ms().saturating_sub(hours * 3_600_000);
                let rows = self
                    .info(json!({"type": "fundingHistory", "coin": coin, "startTime": start}))
                    .await?;
                Ok(json!({"coin": coin, "funding": rows}))
            }
            "get_my_funding" => {
                let hours = args
                    .get("hours")
                    .and_then(Value::as_u64)
                    .unwrap_or(24)
                    .clamp(1, 2000);
                let start = now_ms().saturating_sub(hours * 3_600_000);
                let rows = self
                    .info(json!({"type": "userFunding", "user": self.user(), "startTime": start}))
                    .await?;
                // Per coin: what was paid (negative) or received, and how many payments.
                let mut by_coin: std::collections::BTreeMap<String, (Decimal, u64)> =
                    Default::default();
                for r in rows.as_array().into_iter().flatten() {
                    if let Some(coin) = r["delta"]["coin"].as_str() {
                        let e = by_coin.entry(coin.to_string()).or_default();
                        e.0 += dec_of(&r["delta"]["usdc"]);
                        e.1 += 1;
                    }
                }
                let total: Decimal = by_coin.values().map(|(u, _)| *u).sum();
                let per_coin: Vec<Value> = by_coin
                    .into_iter()
                    .map(|(coin, (usdc, n))| json!({"coin": coin, "usdc": usd_text(usdc), "payments": n}))
                    .collect();
                Ok(
                    json!({"payments": rows, "byCoin": per_coin, "totalUsdc": usd_text(total),
                          "note": "positive usdc was received, negative was paid"}),
                )
            }
            "get_order_status" => {
                let oid = args
                    .get("oid")
                    .and_then(Value::as_u64)
                    .ok_or("\"oid\" must be an order id")?;
                let status = self
                    .info(json!({"type": "orderStatus", "user": self.user(), "oid": oid}))
                    .await?;
                Ok(json!({"status": status}))
            }
            "schedule_cancel" => {
                let action = match args.get("seconds").and_then(Value::as_u64) {
                    Some(secs) => json!({"type": "scheduleCancel", "time": now_ms() + secs * 1000}),
                    None => json!({"type": "scheduleCancel"}),
                };
                Ok(json!({"response": self.exchange(action).await?}))
            }
            "update_isolated_margin" => {
                let coin = string_arg(args, "coin")?;
                let amount: Decimal = match args.get("amount") {
                    Some(Value::String(s)) => {
                        s.parse().map_err(|_| "\"amount\" must be a decimal")?
                    }
                    Some(Value::Number(n)) => n
                        .to_string()
                        .parse()
                        .map_err(|_| "\"amount\" must be a decimal")?,
                    _ => return Err("\"amount\" must be a decimal; negative removes margin".into()),
                };
                let ntli = (amount * Decimal::from(1_000_000))
                    .round()
                    .to_i64()
                    .ok_or("\"amount\" is out of range")?;
                let asset = self.perp_asset(&coin).await?.index;
                let action = json!({"type": "updateIsolatedMargin", "asset": asset, "isBuy": true, "ntli": ntli});
                Ok(json!({"response": self.exchange(action).await?}))
            }
            "get_risk_limits" => Ok(json!({"limits": {
                "max_order_notional": self.cfg.limits.max_order_notional.map(|d| d.to_string()),
                "coins": self.cfg.limits.coins,
                "max_position_notional": self.cfg.limits.max_position_notional.map(|d| d.to_string()),
                "max_leverage": self.cfg.limits.max_leverage,
                "max_open_orders": self.cfg.limits.max_open_orders,
                "price_band_bps": self.cfg.limits.price_band_bps,
                "halted": self.halted.load(Ordering::Relaxed),
                "set_by": "the operator, with shadowbook mcp flags; tools cannot change them",
            }})),
            "set_leverage" => {
                let coin = string_arg(args, "coin")?;
                let leverage = args
                    .get("leverage")
                    .and_then(Value::as_u64)
                    .ok_or("\"leverage\" must be a whole number")?;
                let cross = args.get("cross").and_then(Value::as_bool).unwrap_or(true);
                if let Some(max) = self.cfg.limits.max_leverage
                    && leverage > max
                {
                    return Err(format!(
                        "blocked by risk limits: leverage {leverage} is over max_leverage {max}"
                    ));
                }
                let asset = self.perp_asset(&coin).await?.index;
                let action = json!({
                    "type": "updateLeverage", "asset": asset, "isCross": cross, "leverage": leverage,
                });
                Ok(json!({"response": self.exchange(action).await?}))
            }
            "paper_fund_account" => {
                let amount = decimal_arg(args, "amount")?;
                let path = format!("/accounts/{}/fund", self.user());
                let row = self.admin(&path, json!({"amount": amount})).await?;
                Ok(json!({"account": row}))
            }
            "paper_reset_account" => {
                if args.get("confirm").and_then(Value::as_bool) != Some(true) {
                    return Err("paper_reset_account wipes positions, orders and fills; call it again with confirm: true".into());
                }
                let body = match args.get("balance") {
                    None | Some(Value::Null) => json!({}),
                    Some(_) => json!({"balance": decimal_arg(args, "balance")?}),
                };
                let path = format!("/accounts/{}/reset", self.user());
                Ok(json!({"account": self.admin(&path, body).await?}))
            }
            "paper_queue_position" => {
                let rows = self.queue().await?;
                let oid = args.get("oid").and_then(Value::as_u64);
                let rows: Vec<Value> = rows
                    .into_iter()
                    .filter(|r| oid.is_none_or(|o| r["oid"].as_u64() == Some(o)))
                    .collect();
                Ok(json!({"orders": rows}))
            }
            "session_annotate" => self.annotate(args).await,
            "get_journal" => self.journal(args).await,
            "get_portfolio_history" => self.portfolio_history(args).await,
            "get_indicators" => self.indicators(args).await,
            "get_book_summary" => self.book_summary(args).await,
            "get_order_history" => self.order_history(args).await,
            "create_sub_account" => self.create_sub_account(args).await,
            "list_sub_accounts" => self.list_sub_accounts().await,
            "sub_account_transfer" => self.sub_account_transfer(args).await,
            "use_account" => self.use_account(args).await,
            "place_orders" => self.place_orders(args).await,
            "create_vault" => self.create_vault(args).await,
            "vault_transfer" => self.vault_transfer(args).await,
            "get_vault" => self.get_vault(args).await,
            "list_vaults" => self.list_vaults().await,
            "get_rate_limit" => self.rate_limit().await,
            "get_server_time" => self.server_time().await,
            "get_order_flow" => self.order_flow(args).await,
            other => Err(format!("unknown tool {other}")),
        }
    }

    /// `place_orders`: several orders in one signed `order` action. Each is checked like
    /// `place_order` first; if any is refused nothing is sent. The exchange answers each one.
    async fn place_orders(&self, args: &Value) -> Result<Value, String> {
        let specs = args
            .get("orders")
            .and_then(Value::as_array)
            .filter(|a| !a.is_empty())
            .ok_or("\"orders\" must be a list of orders (place_order arguments)")?;
        if specs.len() > MAX_BATCH {
            return Err(format!(
                "at most {MAX_BATCH} orders in one batch, not {}",
                specs.len()
            ));
        }
        let mut built = Vec::new();
        for (i, spec) in specs.iter().enumerate() {
            if ["take_profit", "stop_loss"]
                .iter()
                .any(|k| spec.get(*k).is_some_and(|v| !v.is_null()))
            {
                return Err(format!(
                    "order {i}: take_profit/stop_loss make a bracket, which is its own action; \
                     use place_order for it"
                ));
            }
            let b = self
                .build_order(spec)
                .await
                .map_err(|e| format!("order {i}: {e}"))?;
            // The open-order cap is checked once for the whole batch below.
            self.guard_with(&b, false)
                .await
                .map_err(|e| format!("order {i}: {e}"))?;
            built.push(b);
        }
        if let Some(max) = self.cfg.limits.max_open_orders {
            let open = self
                .info(json!({"type": "openOrders", "user": self.user()}))
                .await?;
            let n = open.as_array().map_or(0, Vec::len) + built.len();
            if n > max {
                return Err(format!(
                    "blocked by risk limits: {n} open orders would exceed max_open_orders {max}; \
                     send fewer orders or cancel some first"
                ));
            }
        }
        let orders: Vec<Value> = built.iter().map(|b| b.order.clone()).collect();
        let action = json!({"type": "order", "orders": orders, "grouping": "na"});
        let vault = self.active_sub().map(|s| s.address);
        let nonce = self.nonce();
        let response = self.send_l1(action, vault.as_deref(), nonce).await?;
        let statuses = response["response"]["data"]["statuses"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let mut oids = Vec::new();
        let rows: Vec<Value> = built
            .iter()
            .zip(statuses.iter().chain(std::iter::repeat(&Value::Null)))
            .enumerate()
            .map(|(i, (b, st))| {
                let oid = st["resting"]["oid"]
                    .as_u64()
                    .or_else(|| st["filled"]["oid"].as_u64());
                oids.extend(oid);
                let outcome = if st.get("resting").is_some() {
                    "resting"
                } else if st.get("filled").is_some() {
                    "filled"
                } else if st.get("error").is_some() {
                    "rejected"
                } else {
                    "unknown"
                };
                json!({
                    "i": i, "coin": b.coin, "side": if b.is_buy { "buy" } else { "sell" },
                    "size": b.order["s"], "price": b.order["p"],
                    "result": outcome, "oid": oid, "status": st,
                })
            })
            .collect();
        let rejected = rows.iter().filter(|r| r["result"] == "rejected").count();
        self.link_pending_notes(&oids);
        Ok(json!({
            "sent": rows.len(),
            "rejected": rejected,
            "orders": rows,
            "note": "one signed action; each order succeeds or fails on its own (see result)",
        }))
    }

    /// `create_vault`: a paper vault led by the master, with the leader's first deposit.
    async fn create_vault(&self, args: &Value) -> Result<Value, String> {
        let name = string_arg(args, "name")?;
        let description = string_arg(args, "description")?;
        let usd: Decimal = decimal_arg(args, "initial_usd")?
            .parse()
            .unwrap_or_default();
        let micro = (usd * Decimal::from(1_000_000))
            .round()
            .to_u64()
            .ok_or("\"initial_usd\" is out of range")?;
        let nonce = self.nonce();
        let action = json!({"type": "createVault", "name": name, "description": description,
                            "initialUsd": micro, "nonce": nonce});
        let r = self.exchange_nonce(action, None, nonce).await?;
        Ok(json!({
            "vault": r["response"]["data"],
            "name": name,
            "deposited": usd.normalize().to_string(),
            "next": "use_account with the vault's name trades it (the master leads it); get_vault shows its equity, followers and performance",
        }))
    }

    /// A vault by address, or by name among those the master leads or holds.
    async fn find_vault(&self, who: &str) -> Result<String, String> {
        let want = who.trim().to_lowercase();
        if want.starts_with("0x") && want.len() == 42 {
            return Ok(want);
        }
        let led = self
            .info(json!({"type": "leadingVaults", "user": self.address}))
            .await?;
        led.as_array()
            .into_iter()
            .flatten()
            .find(|v| v["name"].as_str().is_some_and(|n| n.to_lowercase() == want))
            .and_then(|v| v["address"].as_str())
            .map(str::to_lowercase)
            .ok_or_else(|| {
                format!(
                    "no vault {who:?} led by this account; give the vault's address (list_vaults)"
                )
            })
    }

    /// `vault_transfer`: deposit into or withdraw from a vault (from the master's perp USDC).
    async fn vault_transfer(&self, args: &Value) -> Result<Value, String> {
        let vault = self.find_vault(&string_arg(args, "vault")?).await?;
        let is_deposit = match string_arg(args, "direction")?.as_str() {
            "deposit" => true,
            "withdraw" => false,
            other => {
                return Err(format!(
                    "\"direction\" must be deposit or withdraw, not {other}"
                ));
            }
        };
        // `usd: 0` on a withdrawal takes everything.
        let all = args.get("amount").is_none_or(Value::is_null) && !is_deposit;
        let usd = if all {
            0
        } else {
            let amount: Decimal = decimal_arg(args, "amount")?.parse().unwrap_or_default();
            if amount.is_zero() {
                return Err(
                    "\"amount\" must be above 0 (omit it on a withdrawal to take everything)"
                        .into(),
                );
            }
            (amount * Decimal::from(1_000_000))
                .round()
                .to_u64()
                .ok_or("\"amount\" is out of range")?
        };
        let action = json!({"type": "vaultTransfer", "vaultAddress": vault,
                            "isDeposit": is_deposit, "usd": usd});
        let response = self.exchange_as(action, None).await?;
        Ok(json!({
            "vault": vault,
            "direction": if is_deposit { "deposit" } else { "withdraw" },
            "usd": if all { "everything".to_string() } else { usd_text(Decimal::from(usd) / Decimal::from(1_000_000)) },
            "response": response,
            "note": "deposits are locked for a day; a leader keeps at least 5% of the vault and earns 10% of followers' profit",
        }))
    }

    /// `get_vault`: details, this account's stake, and the vault's own equity curve.
    async fn get_vault(&self, args: &Value) -> Result<Value, String> {
        let vault = self.find_vault(&string_arg(args, "vault")?).await?;
        let d = self
            .info(json!({"type": "vaultDetails", "vaultAddress": vault, "user": self.address}))
            .await?;
        if d.is_null() {
            return Err(format!("no vault at {vault}"));
        }
        let account = self
            .info(json!({"type": "clearinghouseState", "user": vault}))
            .await?;
        let p = self
            .info(json!({"type": "portfolio", "user": vault}))
            .await?;
        let points: Vec<(u64, Decimal, Decimal)> = p
            .as_array()
            .into_iter()
            .flatten()
            .find(|e| e[0] == "allTime")
            .map(|e| {
                let series = |k: &str| -> Vec<(u64, Decimal)> {
                    e[1][k]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|x| Some((x[0].as_u64()?, dec_of(&x[1]))))
                        .collect()
                };
                series("accountValueHistory")
                    .into_iter()
                    .zip(series("pnlHistory"))
                    .map(|((t, v), (_, pn))| (t, v, pn))
                    .collect()
            })
            .unwrap_or_default();
        let followers: Vec<Value> = d["followers"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|f| json!({"user": f["user"], "equity": f["vaultEquity"], "pnl": f["pnl"]}))
            .collect();
        Ok(json!({
            "vault": vault,
            "name": d["name"], "leader": d["leader"], "description": d["description"],
            "youLead": d["leader"].as_str().is_some_and(|l| l.eq_ignore_ascii_case(&self.address)),
            "accountValue": account["marginSummary"]["accountValue"],
            "positions": account["assetPositions"].as_array().map(|a| a.iter().map(|x| x["position"].clone()).collect::<Vec<_>>()),
            "leaderFraction": d["leaderFraction"],
            "leaderCommission": d["leaderCommission"],
            "yourStake": d["followerState"],
            "maxWithdrawable": d["maxWithdrawable"],
            "allowDeposits": d["allowDeposits"],
            "followers": followers,
            "performance": curve_stats(&points),
        }))
    }

    async fn list_vaults(&self) -> Result<Value, String> {
        let led = self
            .info(json!({"type": "leadingVaults", "user": self.address}))
            .await?;
        let held = self
            .info(json!({"type": "userVaultEquities", "user": self.address}))
            .await?;
        Ok(json!({
            "leading": led,
            "deposits": held,
            "note": "get_vault for details and performance; vault_transfer to deposit or withdraw; use_account with a vault you lead to trade it",
        }))
    }

    /// `get_rate_limit`: the address-based request budget (`userRateLimit`).
    async fn rate_limit(&self) -> Result<Value, String> {
        let r = self
            .info(json!({"type": "userRateLimit", "user": self.user()}))
            .await?;
        let used = r["nRequestsUsed"].as_u64().unwrap_or(0);
        let cap = r["nRequestsCap"].as_u64().unwrap_or(0);
        Ok(json!({
            "requestsUsed": used,
            "requestsCap": cap,
            "requestsLeft": cap.saturating_sub(used),
            "cumulativeVolume": r["cumVlm"],
            "surplus": r["nRequestsSurplus"],
            "note": "Hyperliquid's address budget: 10000 requests plus 1 per USDC traded; a batch of n orders counts n. Past the cap an address may send one request every 10 seconds; cancels have a larger allowance, min(cap + 100000, cap x 2).",
        }))
    }

    /// `get_server_time`: wall clock, exchange clock (the replay clock in a replay) and mode.
    async fn server_time(&self) -> Result<Value, String> {
        let local = now_ms();
        let status = self.info(json!({"type": "exchangeStatus"})).await?;
        let health = self.admin_get("/health").await?;
        let exchange = health["engine"]["timeMs"].as_u64();
        Ok(json!({
            "serverWallMs": status["time"],
            "exchangeMs": exchange,
            "exchangeBehindWallMs": exchange.map(|e| local as i64 - e as i64),
            "localMs": local,
            "mode": health["feed"]["mode"],
            "feedEnded": health["feedEnded"],
            "note": "exchangeMs is the clock orders, fills and funding use; in a replay it is the recording's time, not now",
        }))
    }

    /// `get_order_flow`: aggressive buying and selling on the public tape over a window.
    async fn order_flow(&self, args: &Value) -> Result<Value, String> {
        let coin = string_arg(args, "coin")?;
        self.asset(&coin).await?;
        let window_secs = args
            .get("window_secs")
            .and_then(Value::as_u64)
            .unwrap_or(300)
            .clamp(10, 4 * 3600);
        let buckets = args
            .get("buckets")
            .and_then(Value::as_u64)
            .unwrap_or(10)
            .clamp(1, 60);
        let ws_url = self.ws_url();
        let started = tape::ensure(&self.tapes, &ws_url, &coin, now_ms());
        // Seed with what the server has now; the stream adds every trade from here on.
        let recent = self
            .info(json!({"type": "recentTrades", "coin": coin}))
            .await
            .unwrap_or(Value::Null);
        let seed: Vec<tape::Trade> = recent
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(tape::parse)
            .collect();
        if started {
            // Give the subscription its snapshot.
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        }
        let health = self.admin_get("/health").await.unwrap_or(Value::Null);
        let (trades, started_ms, error) = {
            let mut map = self.tapes.lock().map_err(|_| "tape lock poisoned")?;
            let tape = map.entry(coin.clone()).or_default();
            tape.add(seed);
            (
                tape.trades.iter().cloned().collect::<Vec<_>>(),
                tape.started_ms,
                tape.error.clone(),
            )
        };
        // The window ends at the exchange clock (the replay clock in a replay).
        let end = health["engine"]["timeMs"]
            .as_u64()
            .unwrap_or_else(now_ms)
            .max(trades.last().map_or(0, |t| t.time));
        let start = end.saturating_sub(window_secs * 1000);
        let inside: Vec<&tape::Trade> = trades.iter().filter(|t| t.time >= start).collect();
        let (mut buy, mut sell, mut buy_usd, mut sell_usd) =
            (Decimal::ZERO, Decimal::ZERO, Decimal::ZERO, Decimal::ZERO);
        let (mut nb, mut ns) = (0u64, 0u64);
        let width = (window_secs * 1000).div_ceil(buckets).max(1);
        let mut per: Vec<(Decimal, Decimal)> =
            vec![(Decimal::ZERO, Decimal::ZERO); buckets as usize];
        for t in &inside {
            let usd = t.px * t.sz;
            let b = (((t.time - start) / width) as usize).min(buckets as usize - 1);
            if t.buy {
                buy += t.sz;
                buy_usd += usd;
                nb += 1;
                per[b].0 += t.sz;
            } else {
                sell += t.sz;
                sell_usd += usd;
                ns += 1;
                per[b].1 += t.sz;
            }
        }
        let mut cvd = Decimal::ZERO;
        let path: Vec<Value> = per
            .iter()
            .enumerate()
            .map(|(i, (b, s))| {
                cvd += *b - *s;
                json!({"start": start + i as u64 * width,
                       "delta": (*b - *s).normalize().to_string(),
                       "cvd": cvd.normalize().to_string()})
            })
            .collect();
        let volume = buy + sell;
        let vwap = if volume.is_zero() {
            None
        } else {
            Some(
                ((buy_usd + sell_usd) / volume)
                    .round_dp(8)
                    .normalize()
                    .to_string(),
            )
        };
        let mut largest: Vec<&&tape::Trade> = inside.iter().collect();
        largest.sort_by_key(|t| std::cmp::Reverse(t.px * t.sz));
        let largest: Vec<Value> = largest
            .iter()
            .take(3)
            .map(|t| {
                json!({"time": t.time, "side": if t.buy { "buy" } else { "sell" },
                            "px": t.px.normalize().to_string(), "sz": t.sz.normalize().to_string(),
                            "usd": usd_text((t.px * t.sz).round_dp(2))})
            })
            .collect();
        let oldest = trades.first().map(|t| t.time);
        let covered = oldest.is_some_and(|o| o <= start);
        let mut answer = json!({
            "coin": coin,
            "windowSecs": window_secs,
            "from": start, "to": end,
            "trades": inside.len(),
            "aggressiveBuy": {"size": buy.normalize().to_string(), "usd": usd_text(buy_usd.round_dp(2)), "trades": nb},
            "aggressiveSell": {"size": sell.normalize().to_string(), "usd": usd_text(sell_usd.round_dp(2)), "trades": ns},
            "delta": (buy - sell).normalize().to_string(),
            "deltaUsd": usd_text((buy_usd - sell_usd).round_dp(2)),
            "buyShare": (!volume.is_zero()).then(|| pct((buy / volume).to_f64().unwrap_or(0.0))),
            "vwap": vwap,
            "cvdPath": path,
            "largest": largest,
            "tapeSince": oldest,
            "windowCovered": covered,
            "note": "aggressor side from the public tape: a buy lifted the ask, a sell hit the bid. delta = buys - sells in coin units; cvdPath sums it bucket by bucket.",
        });
        if !covered {
            answer["coverage"] = json!(format!(
                "the tape holds trades only since {} (kept from the first get_order_flow call on {coin}, at {started_ms}, plus the server's recent trades); call again later for the full window",
                oldest.map_or("no trade yet".to_string(), |o| o.to_string())
            ));
        }
        if let Some(e) = error {
            answer["streamError"] = json!(e);
        }
        Ok(answer)
    }

    /// `session_annotate`: the note goes into the recorded session (when the server records)
    /// and into this session's journal, linked to an order (`oid`), to the next order placed,
    /// or to none (`link: false`).
    async fn annotate(&self, args: &Value) -> Result<Value, String> {
        let text = string_arg(args, "text")?;
        if text.trim().is_empty() {
            return Err("\"text\" is empty: say what the note is about".into());
        }
        let kind = args
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("decision")
            .to_string();
        let oid = match args.get("oid") {
            None | Some(Value::Null) => None,
            Some(v) => Some(v.as_u64().ok_or("\"oid\" must be an order id")?),
        };
        let link = args.get("link").and_then(Value::as_bool).unwrap_or(true);
        let tags: Vec<String> = match args.get("tags") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(items)) => items
                .iter()
                .map(|t| t.as_str().map(str::to_string))
                .collect::<Option<_>>()
                .ok_or("\"tags\" must be a list of strings")?,
            Some(_) => return Err("\"tags\" must be a list of strings".into()),
        };
        let user = self.user();
        let mut body =
            json!({"user": user, "kind": kind, "text": text, "tags": tags, "link": link});
        if let Some(oid) = oid {
            body["oid"] = json!(oid);
        }
        let (status, value) = self.post("/shadowbook/annotate", &body, false).await?;
        let recorded = status != 409;
        if recorded {
            check(status, &value)?;
        }
        if let Ok(mut notes) = self.notes.lock() {
            notes.push(Note {
                time: now_ms(),
                account: user,
                kind,
                text,
                tags,
                oids: oid.into_iter().collect(),
                pending: oid.is_none() && link,
            });
            self.save_journal(&notes);
        }
        let links_to = match (oid, link) {
            (Some(o), _) => format!("order {o}"),
            (None, true) => "the next order you place".into(),
            (None, false) => "no order (a decision not to trade)".into(),
        };
        let mut answer = json!({"linksTo": links_to, "inRecording": recorded});
        if recorded {
            answer["annotation"] = value;
        } else {
            answer["note"] = json!(
                "kept in this MCP session's journal (get_journal); the server is not recording \
                 a session, so `shadowbook scope` will not show it (start it without --no-record)"
            );
        }
        Ok(answer)
    }

    /// Links the notes still waiting for an order to the order(s) just placed. Returns how many.
    fn link_pending_notes(&self, oids: &[u64]) -> usize {
        if oids.is_empty() {
            return 0;
        }
        let user = self.user();
        let Ok(mut notes) = self.notes.lock() else {
            return 0;
        };
        let mut n = 0;
        for note in notes.iter_mut().filter(|n| n.pending && n.account == user) {
            note.oids.extend_from_slice(oids);
            note.pending = false;
            n += 1;
        }
        if n > 0 {
            self.save_journal(&notes);
        }
        n
    }

    /// The active account's fills, newest first: the last `hours` (`userFillsByTime`) or the
    /// latest the server keeps (`userFills`), only `coin` when given.
    async fn fills(&self, args: &Value) -> Result<Vec<Value>, String> {
        let body = match args.get("hours").and_then(Value::as_u64) {
            Some(h) => json!({"type": "userFillsByTime", "user": self.user(),
                              "startTime": now_ms().saturating_sub(h.max(1) * 3_600_000)}),
            None => json!({"type": "userFills", "user": self.user()}),
        };
        let coin = args.get("coin").and_then(Value::as_str);
        let mut fills: Vec<Value> = self
            .info(body)
            .await?
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|f| coin.is_none_or(|c| f["coin"] == c))
            .collect();
        fills.sort_by_key(|f| std::cmp::Reverse((f["time"].as_u64(), f["tid"].as_u64())));
        Ok(fills)
    }

    /// `get_journal`: each order's fills rolled into one trade (size, average price, realized
    /// PnL, fees) next to the notes that explain it.
    async fn journal(&self, args: &Value) -> Result<Value, String> {
        let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(20) as usize;
        let fills = self.fills(args).await?;
        let user = self.user();
        let notes: Vec<Note> = self
            .notes
            .lock()
            .map(|n| n.iter().filter(|n| n.account == user).cloned().collect())
            .unwrap_or_default();
        let note_json =
            |n: &Note| json!({"time": n.time, "kind": n.kind, "text": n.text, "tags": n.tags});
        // One trade per order, newest first.
        let mut order: Vec<u64> = Vec::new();
        let mut trades: std::collections::HashMap<u64, Trade> = Default::default();
        for f in &fills {
            let Some(oid) = f["oid"].as_u64() else {
                continue;
            };
            let t = trades.entry(oid).or_insert_with(|| {
                order.push(oid);
                Trade {
                    coin: f["coin"].as_str().unwrap_or_default().to_string(),
                    side: if f["side"] == "B" { "buy" } else { "sell" },
                    dir: f["dir"].as_str().unwrap_or_default().to_string(),
                    last: f["time"].as_u64().unwrap_or(0),
                    first: f["time"].as_u64().unwrap_or(0),
                    ..Default::default()
                }
            });
            let (px, sz) = (dec_of(&f["px"]), dec_of(&f["sz"]));
            t.size += sz;
            t.notional += px * sz;
            t.pnl += dec_of(&f["closedPnl"]);
            t.fees += dec_of(&f["fee"]);
            t.fills += 1;
            t.maker &= f["crossed"] == false;
            t.first = t.first.min(f["time"].as_u64().unwrap_or(0));
        }
        let mut explained = 0;
        let rows: Vec<Value> = order
            .iter()
            .map(|oid| {
                let t = &trades[oid];
                let why: Vec<Value> = notes
                    .iter()
                    .filter(|n| n.oids.contains(oid))
                    .map(note_json)
                    .collect();
                if !why.is_empty() {
                    explained += 1;
                }
                let avg = if t.size.is_zero() {
                    Decimal::ZERO
                } else {
                    t.notional / t.size
                };
                json!({
                    "oid": oid, "coin": t.coin, "side": t.side, "dir": t.dir,
                    "time": t.last, "firstFill": t.first, "fills": t.fills,
                    "size": t.size.normalize().to_string(),
                    "avgPx": avg.round_dp(8).normalize().to_string(),
                    "notional": usd_text(t.notional),
                    "closedPnl": usd_text(t.pnl), "fees": usd_text(t.fees),
                    "net": usd_text(t.pnl - t.fees),
                    "liquidity": if t.maker { "maker" } else { "taker" },
                    "notes": why,
                })
            })
            .collect();
        let shown_oids: Vec<u64> = order.iter().take(limit).copied().collect();
        let other: Vec<Value> = notes
            .iter()
            .filter(|n| !n.oids.iter().any(|o| shown_oids.contains(o)))
            .map(|n| {
                let mut v = note_json(n);
                v["orders"] = json!(n.oids);
                if n.pending {
                    v["waitingFor"] = json!("the next order you place");
                }
                v
            })
            .collect();
        let total = rows.len();
        Ok(json!({
            "account": user,
            "summary": {"trades": total, "withNotes": explained, "withoutNotes": total - explained,
                        "notes": notes.len()},
            "trades": rows.into_iter().take(limit).collect::<Vec<_>>(),
            "otherNotes": other,
            "note": "a trade is one order's fills; notes are the ones session_annotate wrote in this MCP session (with oid, or linked to the next order placed)",
        }))
    }

    /// The active account's `portfolio` series for one window as `(time, value, pnl)`.
    async fn curve(&self, window: &str) -> Result<(Vec<(u64, Decimal, Decimal)>, Value), String> {
        let p = self
            .info(json!({"type": "portfolio", "user": self.user()}))
            .await?;
        let entry = p
            .as_array()
            .into_iter()
            .flatten()
            .find(|e| e[0] == window)
            .map(|e| e[1].clone())
            .ok_or_else(|| format!("no {window} window in portfolio"))?;
        let series = |k: &str| -> Vec<(u64, Decimal)> {
            entry[k]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|p| Some((p[0].as_u64()?, dec_of(&p[1]))))
                .collect()
        };
        let pnl = series("pnlHistory");
        let points = series("accountValueHistory")
            .into_iter()
            .zip(pnl)
            .map(|((t, v), (_, p))| (t, v, p))
            .collect();
        Ok((points, entry["vlm"].clone()))
    }

    /// `get_portfolio_history`: account value and trading PnL over a window, with the return
    /// and the worst drawdown.
    async fn portfolio_history(&self, args: &Value) -> Result<Value, String> {
        let window = args.get("window").and_then(Value::as_str).unwrap_or("day");
        if !["day", "week", "month", "allTime"].contains(&window) {
            return Err("\"window\" must be day, week, month or allTime".into());
        }
        let max_points = args
            .get("max_points")
            .and_then(Value::as_u64)
            .unwrap_or(40)
            .clamp(2, 500) as usize;
        let (points, vlm) = self.curve(window).await?;
        let stats = curve_stats(&points);
        // Evenly thinned, always keeping the first and the latest sample.
        let n = points.len();
        let picked: Vec<Value> = if n <= max_points {
            points.iter().collect::<Vec<_>>()
        } else {
            (0..max_points)
                .map(|i| &points[i * (n - 1) / (max_points - 1)])
                .collect()
        }
        .into_iter()
        .map(|(t, v, p)| json!([t, usd_text(*v), usd_text(*p)]))
        .collect();
        Ok(json!({
            "account": self.user(),
            "window": window,
            "samples": n,
            "columns": ["t", "accountValue", "pnl"],
            "points": picked,
            "volume": vlm,
            "stats": stats,
            "note": "sampled every 15 minutes of exchange time plus now; pnl excludes deposits and transfers, so drawdown and return are trading only",
        }))
    }

    /// `get_indicators`: common indicators computed from closed candles.
    async fn indicators(&self, args: &Value) -> Result<Value, String> {
        let coin = string_arg(args, "coin")?;
        let interval = args.get("interval").and_then(Value::as_str).unwrap_or("1h");
        let got = self
            .candles(&json!({"coin": coin, "interval": interval, "count": 201}))
            .await?;
        let rows = got["candles"].as_array().cloned().unwrap_or_default();
        let num = |v: &Value| {
            v.as_str()
                .and_then(|s| s.parse::<f64>().ok())
                .or_else(|| v.as_f64())
        };
        let mut bars: Vec<[f64; 5]> = rows
            .iter()
            .filter_map(|r| {
                Some([
                    num(&r[1])?,
                    num(&r[2])?,
                    num(&r[3])?,
                    num(&r[4])?,
                    num(&r[5])?,
                ])
            })
            .collect();
        // The last candle is still forming: indicators use closed candles only.
        let forming = bars.pop();
        if bars.len() < 2 {
            return Err(format!(
                "only {} closed {interval} candle(s) of {coin}; try a shorter interval",
                bars.len()
            ));
        }
        let closes: Vec<f64> = bars.iter().map(|b| b[3]).collect();
        let last = *closes.last().unwrap_or(&0.0);
        let ind = ta::summary(&bars);
        let mut read = Vec::new();
        for (name, v) in [
            ("SMA20", ind.sma20),
            ("SMA50", ind.sma50),
            ("SMA200", ind.sma200),
        ] {
            if let Some(v) = v {
                let side = if last >= v { "above" } else { "below" };
                read.push(format!(
                    "close {side} {name} by {:.2}%",
                    (last / v - 1.0).abs() * 100.0
                ));
            }
        }
        if let Some(r) = ind.rsi14 {
            read.push(format!(
                "RSI14 {r:.1}{}",
                if r >= 70.0 {
                    " (70 or more: overbought by convention)"
                } else if r <= 30.0 {
                    " (30 or less: oversold by convention)"
                } else {
                    ""
                }
            ));
        }
        if let Some(h) = ind.macd_hist {
            read.push(format!(
                "MACD histogram {} (MACD {} its signal line)",
                if h >= 0.0 { "positive" } else { "negative" },
                if h >= 0.0 { "above" } else { "below" }
            ));
        }
        let missing: Vec<&str> = [
            ("SMA200", ind.sma200.is_none()),
            ("SMA50", ind.sma50.is_none()),
            ("MACD", ind.macd.is_none()),
            ("RSI14", ind.rsi14.is_none()),
            ("ATR14", ind.atr14.is_none()),
        ]
        .into_iter()
        .filter_map(|(n, m)| m.then_some(n))
        .collect();
        let mut answer = json!({
            "coin": coin,
            "interval": interval,
            "closedCandles": bars.len(),
            "lastClose": sig(last),
            "formingClose": forming.map(|b| sig(b[3])),
            "change": {
                "last": ind.change1.map(pct),
                "over10": ind.change10.map(pct),
                "overAll": pct(last / closes[0] - 1.0),
            },
            "range": {"high": sig(ind.high), "low": sig(ind.low),
                      "positionPct": ind.range_pos.map(|p| sig(p * 100.0))},
            "sma": {"20": ind.sma20.map(sig), "50": ind.sma50.map(sig), "200": ind.sma200.map(sig)},
            "ema": {"12": ind.ema12.map(sig), "26": ind.ema26.map(sig)},
            "macd": {"line": ind.macd.map(sig), "signal": ind.macd_signal.map(sig),
                     "histogram": ind.macd_hist.map(sig)},
            "rsi14": ind.rsi14.map(sig),
            "atr14": ind.atr14.map(sig),
            "atrPct": ind.atr14.map(|a| sig(a / last * 100.0)),
            "bollinger20": ind.boll.map(|(mid, up, lo)| json!({
                "middle": sig(mid), "upper": sig(up), "lower": sig(lo),
                "percentB": if up > lo { Some(sig((last - lo) / (up - lo))) } else { None },
            })),
            "volume": {"last": sig(bars[bars.len() - 1][4]), "avg20": ind.vol_avg20.map(sig)},
            "read": read,
            "method": "closed candles only; SMA/EMA of closes, EMA seeded with the SMA, RSI and ATR with Wilder's smoothing, MACD 12/26/9, Bollinger 20 with 2 standard deviations",
        });
        if !missing.is_empty() {
            answer["notEnoughCandles"] = json!(missing);
        }
        Ok(answer)
    }

    /// `get_book_summary`: spread, microprice and resting depth within bands around the mid,
    /// with the bid/ask imbalance in each.
    async fn book_summary(&self, args: &Value) -> Result<Value, String> {
        let coin = string_arg(args, "coin")?;
        let bands: Vec<u64> = match args.get("bands_bps") {
            None | Some(Value::Null) => vec![10, 25, 50, 100],
            Some(Value::Array(a)) => a
                .iter()
                .map(Value::as_u64)
                .collect::<Option<Vec<_>>>()
                .filter(|b| !b.is_empty() && b.iter().all(|x| *x > 0))
                .ok_or(
                    "\"bands_bps\" must be a list of positive whole basis points, e.g. [10, 50]",
                )?,
            Some(_) => return Err("\"bands_bps\" must be a list such as [10, 50]".into()),
        };
        let book = self.info(json!({"type": "l2Book", "coin": coin})).await?;
        let side = |i: usize| -> Vec<(Decimal, Decimal)> {
            book["levels"][i]
                .as_array()
                .into_iter()
                .flatten()
                .map(|l| (dec_of(&l["px"]), dec_of(&l["sz"])))
                .collect()
        };
        let (bids, asks) = (side(0), side(1));
        let (Some(&(bid, bid_sz)), Some(&(ask, ask_sz))) = (bids.first(), asks.first()) else {
            return Err(format!("no two-sided book for {coin}"));
        };
        let mid = (bid + ask) / Decimal::TWO;
        let bps = |d: Decimal| (d / mid * Decimal::from(10_000)).round_dp(2).normalize();
        let micro = (bid * ask_sz + ask * bid_sz) / (bid_sz + ask_sz);
        let reach = |levels: &[(Decimal, Decimal)]| {
            levels
                .last()
                .map(|(p, _)| bps((*p - mid).abs()))
                .unwrap_or_default()
        };
        let (bid_reach, ask_reach) = (reach(&bids), reach(&asks));
        let rows: Vec<Value> = bands
            .iter()
            .map(|&b| {
                let w = mid * Decimal::from(b) / Decimal::from(10_000);
                let sum = |levels: &[(Decimal, Decimal)], inside: &dyn Fn(Decimal) -> bool| {
                    levels
                        .iter()
                        .filter(|(p, _)| inside(*p))
                        .fold((Decimal::ZERO, Decimal::ZERO), |(s, n), (p, z)| {
                            (s + z, n + p * z)
                        })
                };
                let (bs, bn) = sum(&bids, &|p| p >= mid - w);
                let (a_s, an) = sum(&asks, &|p| p <= mid + w);
                let imbalance = if (bn + an).is_zero() {
                    None
                } else {
                    Some(((bn - an) / (bn + an)).round_dp(3).normalize().to_string())
                };
                let partial = Decimal::from(b) > bid_reach.min(ask_reach);
                json!({
                    "bps": b,
                    "bidSize": bs.normalize().to_string(), "askSize": a_s.normalize().to_string(),
                    "bidUsd": usd_text(bn.round_dp(0)), "askUsd": usd_text(an.round_dp(0)),
                    "imbalance": imbalance,
                    "visibleBookShorter": partial,
                })
            })
            .collect();
        Ok(json!({
            "coin": coin,
            "bestBid": bid.normalize().to_string(), "bestAsk": ask.normalize().to_string(),
            "mid": mid.normalize().to_string(),
            "spread": (ask - bid).normalize().to_string(),
            "spreadBps": bps(ask - bid).to_string(),
            "microprice": micro.round_dp(8).normalize().to_string(),
            "topImbalance": ((bid_sz - ask_sz) / (bid_sz + ask_sz)).round_dp(3).normalize().to_string(),
            "bands": rows,
            "visibleReachBps": {"bids": bid_reach.to_string(), "asks": ask_reach.to_string()},
            "levels": {"bids": bids.len(), "asks": asks.len()},
            "time": book["time"],
            "note": "imbalance is (bid USD - ask USD) / (bid USD + ask USD): +1 all bids, -1 all asks; microprice leans toward the thinner side's price. Only the visible 20 levels a side count; visibleBookShorter marks bands wider than that.",
        }))
    }

    /// `get_order_history`: the active account's orders in any state, newest change first.
    async fn order_history(&self, args: &Value) -> Result<Value, String> {
        let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(20) as usize;
        let coin = args.get("coin").and_then(Value::as_str);
        let status = args.get("status").and_then(Value::as_str);
        let all = self
            .info(json!({"type": "historicalOrders", "user": self.user()}))
            .await?;
        // `historicalOrders` has a row per status change: keep each order's latest (at the same
        // instant, a final state wins over `open`).
        let mut changes: Vec<&Value> = all.as_array().into_iter().flatten().collect();
        changes.sort_by_key(|o| {
            std::cmp::Reverse((o["statusTimestamp"].as_u64(), o["status"] != "open"))
        });
        let mut seen = std::collections::HashSet::new();
        let mut rows: Vec<Value> = changes
            .into_iter()
            .filter(|o| seen.insert(o["order"]["oid"].as_u64()))
            .filter(|o| coin.is_none_or(|c| o["order"]["coin"] == c))
            .filter(|o| status.is_none_or(|s| o["status"] == s))
            .map(|o| {
                let x = &o["order"];
                json!({
                    "oid": x["oid"], "cloid": x["cloid"], "coin": x["coin"],
                    "side": if x["side"] == "B" { "buy" } else { "sell" },
                    "orderType": x["orderType"], "tif": x["tif"],
                    "limitPx": x["limitPx"], "triggerPx": x["triggerPx"],
                    "origSz": x["origSz"], "remainingSz": x["sz"],
                    "reduceOnly": x["reduceOnly"],
                    "status": o["status"], "statusTime": o["statusTimestamp"],
                    "placedAt": x["timestamp"],
                })
            })
            .collect();
        rows.sort_by_key(|r| std::cmp::Reverse((r["statusTime"].as_u64(), r["oid"].as_u64())));
        let matched = rows.len();
        rows.truncate(limit);
        Ok(json!({"matched": matched, "orders": rows}))
    }

    /// The master's sub-accounts as `subAccounts` answers them (`null` when there are none).
    async fn sub_accounts(&self) -> Result<Vec<Value>, String> {
        let subs = self
            .info(json!({"type": "subAccounts", "user": self.address}))
            .await?;
        Ok(subs.as_array().cloned().unwrap_or_default())
    }

    /// A sub-account by name (case ignored) or address.
    async fn find_sub(&self, who: &str) -> Result<SubAccount, String> {
        let subs = self.sub_accounts().await?;
        let want = who.trim().to_lowercase();
        subs.iter()
            .find(|s| {
                s["name"].as_str().is_some_and(|n| n.to_lowercase() == want)
                    || s["subAccountUser"]
                        .as_str()
                        .is_some_and(|a| a.to_lowercase() == want)
            })
            .map(|s| SubAccount {
                name: s["name"].as_str().unwrap_or_default().to_string(),
                address: s["subAccountUser"]
                    .as_str()
                    .unwrap_or_default()
                    .to_lowercase(),
            })
            .ok_or_else(|| {
                let names: Vec<&str> = subs.iter().filter_map(|s| s["name"].as_str()).collect();
                if names.is_empty() {
                    format!(
                        "no sub-account {who:?}: this account has none yet (create_sub_account)"
                    )
                } else {
                    format!("no sub-account {who:?}; the sub-accounts are {names:?}")
                }
            })
    }

    async fn create_sub_account(&self, args: &Value) -> Result<Value, String> {
        let name = string_arg(args, "name")?;
        let r = self
            .exchange_as(json!({"type": "createSubAccount", "name": name}), None)
            .await?;
        Ok(json!({
            "name": name,
            "address": r["response"]["data"],
            "next": "fund it with sub_account_transfer, then use_account to trade it; its positions and margin are separate from the master's",
        }))
    }

    async fn list_sub_accounts(&self) -> Result<Value, String> {
        let active = self.active_sub().map(|s| s.address);
        let rows: Vec<Value> = self
            .sub_accounts()
            .await?
            .iter()
            .map(|s| {
                let addr = s["subAccountUser"]
                    .as_str()
                    .unwrap_or_default()
                    .to_lowercase();
                let ch = &s["clearinghouseState"];
                let usdc = s["spotState"]["balances"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .find(|b| b["coin"] == "USDC")
                    .map(|b| b["total"].clone())
                    .unwrap_or(json!("0.0"));
                json!({
                    "name": s["name"], "address": addr,
                    "accountValue": ch["marginSummary"]["accountValue"],
                    "withdrawable": ch["withdrawable"],
                    "positions": ch["assetPositions"].as_array().map_or(0, Vec::len),
                    "spotUsdc": usdc,
                    "active": active.as_deref() == Some(addr.as_str()),
                })
            })
            .collect();
        Ok(json!({
            "master": self.address,
            "activeAccount": self.active_sub().map_or("master".to_string(), |s| s.name),
            "subAccounts": rows,
        }))
    }

    async fn sub_account_transfer(&self, args: &Value) -> Result<Value, String> {
        let sub = self.find_sub(&string_arg(args, "sub_account")?).await?;
        let amount: Decimal = decimal_arg(args, "amount")?.parse().unwrap_or_default();
        if amount.is_zero() {
            return Err("\"amount\" must be above 0".into());
        }
        let is_deposit = match string_arg(args, "to")?.as_str() {
            "sub" | "sub_account" => true,
            "master" => false,
            other => return Err(format!("\"to\" must be sub or master, not {other}")),
        };
        let usd = (amount * Decimal::from(1_000_000))
            .round()
            .to_u64()
            .ok_or("\"amount\" is out of range")?;
        let action = json!({"type": "subAccountTransfer", "subAccountUser": sub.address,
                            "isDeposit": is_deposit, "usd": usd});
        let response = self.exchange_as(action, None).await?;
        Ok(json!({
            "moved": amount.normalize().to_string(),
            "from": if is_deposit { "master".to_string() } else { sub.name.clone() },
            "to": if is_deposit { sub.name } else { "master".to_string() },
            "response": response,
        }))
    }

    async fn use_account(&self, args: &Value) -> Result<Value, String> {
        let who = string_arg(args, "account")?;
        let chosen = if who.eq_ignore_ascii_case("master") {
            None
        } else {
            match self.find_sub(&who).await {
                Ok(sub) => Some(sub),
                Err(no_sub) => {
                    // A vault the master leads trades the same way (vaultAddress).
                    let led = self
                        .info(json!({"type": "leadingVaults", "user": self.address}))
                        .await?;
                    let want = who.trim().to_lowercase();
                    let vault = led.as_array().into_iter().flatten().find(|v| {
                        v["name"].as_str().is_some_and(|n| n.to_lowercase() == want)
                            || v["address"]
                                .as_str()
                                .is_some_and(|a| a.to_lowercase() == want)
                    });
                    match vault {
                        Some(v) => Some(SubAccount {
                            name: v["name"].as_str().unwrap_or_default().to_string(),
                            address: v["address"].as_str().unwrap_or_default().to_lowercase(),
                        }),
                        None => {
                            return Err(format!(
                                "{no_sub}; and no vault {who:?} led by this account"
                            ));
                        }
                    }
                }
            }
        };
        if let Ok(mut active) = self.active.lock() {
            *active = chosen.clone();
        }
        Ok(match chosen {
            Some(s) => json!({
                "active": s.name, "address": s.address,
                "note": "every tool now reads and trades this sub-account (the master signs for it); use_account master switches back. Risk limits and a halt apply to every account.",
            }),
            None => json!({"active": "master", "address": self.address}),
        })
    }

    /// The `shadowbook://rules` resource: how this venue behaves and the operator's limits.
    fn rules_text(&self) -> String {
        let l = &self.cfg.limits;
        let or_none = |v: Option<String>| v.unwrap_or_else(|| "none".into());
        format!(
            "# Shadowbook trading rules\n\n\
             Paper trading: no real money; orders never reach Hyperliquid. The book, prices and \
             funding mirror Hyperliquid mainnet live; fills come from a queue model.\n\n\
             ## Operator limits (only the operator changes them)\n\n\
             - max order notional (USDC): {}\n\
             - max position notional (USDC): {}\n\
             - max leverage: {}\n\
             - max open orders (bracket legs count): {}\n\
             - price band through the mid (bps): {}\n\
             - allowed coins: {}\n\
             - halted: {}\n\n\
             Reduce-only orders, cancels and closes are always allowed (they only face the \
             price band). A refused order comes back as a tool error starting `blocked by risk \
             limits:` with the largest size that would pass; an exchange rejection starts \
             `rejected:` with Hyperliquid's own text. challenge_status shows any challenge rules \
             (daily loss, drawdown, target) set on the account.\n\n\
             ## Conventions\n\n\
             - Coins are case-sensitive: perps (BTC, ETH), builder-dex perps (xyz:XYZ100), \
               spot pairs by API name (PURR/USDC, @107; list_markets market spot), outcome \
               sides `#<n>` from list_outcomes.\n\
             - Spot pairs and outcome sides are paid from spot USDC; a builder dex's perps \
               from that dex's own collateral (transfer_usdc to the dex).\n\
             - place_orders sends up to 20 orders in one action; each fills, rests or is \
               rejected on its own.\n\
             - Prices and sizes are decimal strings; a size has at most the coin's szDecimals \
               decimals; a perp price at most 5 significant figures.\n\
             - A market order is an IOC limit at the mid plus slippage (default 5%).\n\
             - modify_order is cancel-and-replace: a new oid at the back of the queue.\n\
             - Fees: preview_order shows the estimated fee; orders that rest (maker, e.g. \
               tif Alo) pay a lower rate than orders that take.\n\
             - Funding is paid hourly on perp positions (get_my_funding).\n\
             - Sub-accounts: create_sub_account, sub_account_transfer, then use_account to \
               trade one; limits and a halt cover every account.\n\n\
             ## Good practice\n\n\
             1. Read get_account, get_risk_limits and the market (get_market, \
                get_book_summary, get_indicators) before trading.\n\
             2. preview_order before a large or unusual order.\n\
             3. session_annotate why, before the order it explains; get_journal shows notes \
                next to the fills.\n\
             4. Protect positions (take_profit/stop_loss, set_position_tpsl or \
                place_trailing_stop).\n\
             5. Review with get_performance and get_portfolio_history.\n",
            or_none(l.max_order_notional.map(|d| d.to_string())),
            or_none(l.max_position_notional.map(|d| d.to_string())),
            or_none(l.max_leverage.map(|d| d.to_string())),
            or_none(l.max_open_orders.map(|d| d.to_string())),
            or_none(l.price_band_bps.map(|d| d.to_string())),
            // "none" here would read as "no coin is allowed".
            l.coins
                .as_ref()
                .map_or_else(|| "any (no restriction)".to_string(), |c| c.join(", ")),
            self.halted.load(Ordering::Relaxed),
        )
    }

    async fn get_market(&self, args: &Value) -> Result<Value, String> {
        let coin = string_arg(args, "coin")?;
        let depth = args.get("depth").and_then(Value::as_u64).unwrap_or(5) as usize;
        let asset = self.asset(&coin).await?;
        let book = self.info(json!({"type": "l2Book", "coin": coin})).await?;
        let side = |i: usize| -> Vec<Value> {
            book["levels"][i]
                .as_array()
                .map(|l| l.iter().take(depth).cloned().collect())
                .unwrap_or_default()
        };
        if asset.spot_like() {
            let best = |i: usize| {
                book["levels"][i][0]["px"]
                    .as_str()
                    .and_then(|p| p.parse::<Decimal>().ok())
            };
            let mid = match (best(0), best(1)) {
                (Some(b), Some(a)) => Some(((b + a) / Decimal::TWO).normalize().to_string()),
                _ => None,
            };
            if asset.spot {
                let ctxs = self.info(json!({"type": "spotMetaAndAssetCtxs"})).await?;
                let ctx = ctxs[1]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .find(|c| c["coin"] == coin.as_str())
                    .cloned()
                    .unwrap_or(Value::Null);
                return Ok(json!({
                    "coin": coin,
                    "kind": "spot pair: buy and sell the base token outright with the quote (spot balances, no leverage)",
                    "base": asset.base,
                    "szDecimals": asset.sz_decimals,
                    "markPx": ctx["markPx"],
                    "midPx": mid,
                    "dayNtlVlm": ctx["dayNtlVlm"],
                    "bids": side(0),
                    "asks": side(1),
                    "time": book["time"],
                }));
            }
            return Ok(json!({
                "coin": coin,
                "kind": "outcome side: whole shares, price = implied probability, pays 0 to 1 USDC at settlement",
                "szDecimals": 0,
                "midPx": mid,
                "bids": side(0),
                "asks": side(1),
                "time": book["time"],
            }));
        }
        let body = match &asset.dex {
            Some(dex) => json!({"type": "metaAndAssetCtxs", "dex": dex}),
            None => json!({"type": "metaAndAssetCtxs"}),
        };
        let ctxs = self.info(body).await?;
        let ctx = ctxs
            .get(1)
            .and_then(|c| c.get(asset.index % 10_000))
            .cloned()
            .unwrap_or(Value::Null);
        Ok(json!({
            "coin": coin,
            "dex": asset.dex,
            "szDecimals": asset.sz_decimals,
            "maxLeverage": asset.max_leverage,
            "markPx": ctx["markPx"],
            "midPx": ctx["midPx"],
            "oraclePx": ctx["oraclePx"],
            "funding": ctx["funding"],
            "openInterest": ctx["openInterest"],
            "dayNtlVlm": ctx["dayNtlVlm"],
            "bids": side(0),
            "asks": side(1),
            "time": book["time"],
        }))
    }

    async fn get_account(&self) -> Result<Value, String> {
        let state = self
            .info(json!({"type": "clearinghouseState", "user": self.user()}))
            .await?;
        let positions: Vec<Value> = state["assetPositions"]
            .as_array()
            .map(|a| a.iter().map(|p| p["position"].clone()).collect())
            .unwrap_or_default();
        // Spot USDC and outcome shares (`+enc` tokens, traded as `#enc`).
        let spot = self
            .info(json!({"type": "spotClearinghouseState", "user": self.user()}))
            .await?;
        let spot: Vec<Value> = spot["balances"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|b| {
                b["total"]
                    .as_str()
                    .and_then(|t| t.parse::<Decimal>().ok())
                    .is_some_and(|t| !t.is_zero())
            })
            .map(|b| {
                let mut row = json!({"coin": b["coin"], "total": b["total"], "hold": b["hold"],
                                     "entryNtl": b["entryNtl"]});
                if let Some(enc) = b["coin"].as_str().and_then(|c| c.strip_prefix('+')) {
                    row["tradeAs"] = json!(format!("#{enc}"));
                }
                row
            })
            .collect();
        // Builder (HIP-3) dexes hold their own margin and positions; list the ones in use.
        let mut dex_accounts = Vec::new();
        let dexs = self
            .info(json!({"type": "perpDexs"}))
            .await
            .unwrap_or(Value::Null);
        for dex in dexs
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|d| d["name"].as_str())
        {
            let Ok(st) = self
                .info(json!({"type": "clearinghouseState", "user": self.user(), "dex": dex}))
                .await
            else {
                continue;
            };
            let value = dec_of(&st["marginSummary"]["accountValue"]);
            let held: Vec<Value> = st["assetPositions"]
                .as_array()
                .map(|a| a.iter().map(|p| p["position"].clone()).collect())
                .unwrap_or_default();
            if !value.is_zero() || !held.is_empty() {
                dex_accounts.push(json!({
                    "dex": dex,
                    "marginSummary": st["marginSummary"],
                    "withdrawable": st["withdrawable"],
                    "positions": held,
                }));
            }
        }
        Ok(json!({
            "address": self.user(),
            "server": self.cfg.url,
            "marginSummary": state["marginSummary"],
            "withdrawable": state["withdrawable"],
            "positions": positions,
            "spotBalances": spot,
            "builderDexes": dex_accounts,
        }))
    }

    /// Turns `place_order` arguments into the wire order(s), without sending anything. Shared
    /// by `place_order` and `preview_order`.
    async fn build_order(&self, args: &Value) -> Result<Built, String> {
        let coin = string_arg(args, "coin")?;
        let is_buy = side_arg(args)?;
        let reduce_only = args
            .get("reduce_only")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let given = |k: &str| args.get(k).is_some_and(|v| !v.is_null());
        let asset = self.asset(&coin).await?;
        if asset.spot_like() {
            let what = if asset.outcome {
                "an outcome side, held as spot shares"
            } else {
                "a spot pair, held as a token balance"
            };
            if reduce_only {
                return Err(format!(
                    "{coin} is {what}: there is no position to reduce; sell (side sell) \
                     without reduce_only"
                ));
            }
            if let Some(key) = ["trigger_px", "take_profit", "stop_loss"]
                .into_iter()
                .find(|k| given(k))
            {
                return Err(format!(
                    "{key} is not available on {coin}, {what} (triggers and brackets are \
                     reduce-only, which spot balances cannot be); use limit or market orders"
                ));
            }
        }
        if asset.outcome && given("price") {
            outcomes::check_outcome_price("price", &decimal_arg(args, "price")?)?;
        }
        let trigger_px = if given("trigger_px") {
            Some(decimal_arg(args, "trigger_px")?)
        } else {
            None
        };
        let order_type = args
            .get("order_type")
            .and_then(Value::as_str)
            .unwrap_or(if given("price") { "limit" } else { "market" });
        let (price, t, taker) = match (order_type, &trigger_px) {
            (_, Some(tp)) => {
                let tpsl = args.get("tpsl").and_then(Value::as_str).unwrap_or("sl");
                if !["tp", "sl"].contains(&tpsl) {
                    return Err("\"tpsl\" must be tp or sl".into());
                }
                let is_market = !given("price");
                let px = if is_market {
                    tp.clone()
                } else {
                    decimal_arg(args, "price")?
                };
                let t = json!({"trigger": {"isMarket": is_market, "triggerPx": tp, "tpsl": tpsl}});
                (px, t, false)
            }
            ("limit", None) => {
                let tif = args.get("tif").and_then(Value::as_str).unwrap_or("Gtc");
                if !["Gtc", "Alo", "Ioc"].contains(&tif) {
                    return Err("\"tif\" must be Gtc, Alo or Ioc".into());
                }
                let px = decimal_arg(args, "price")?;
                (px, json!({"limit": {"tif": tif}}), tif == "Ioc")
            }
            ("market", None) => {
                let px = self.market_px(&coin, is_buy, args, &asset).await?;
                (px, json!({"limit": {"tif": "Ioc"}}), true)
            }
            (other, None) => {
                return Err(format!(
                    "\"order_type\" must be limit or market, not {other}"
                ));
            }
        };
        let px: Decimal = price.parse().map_err(|_| format!("bad price {price}"))?;
        let size = match (given("size"), given("size_usd")) {
            (true, false) => {
                let size = decimal_arg(args, "size")?;
                if asset.outcome {
                    whole_shares(&size)?;
                }
                size
            }
            (false, true) => {
                let usd: Decimal = decimal_arg(args, "size_usd")?.parse().unwrap_or_default();
                // Priced at the mid for a market order, at the limit otherwise; rounded down.
                let at = if order_type == "market" && trigger_px.is_none() {
                    self.mid(&coin).await?
                } else {
                    px
                };
                let sz = (usd / at)
                    .round_dp_with_strategy(asset.sz_decimals, RoundingStrategy::ToZero)
                    .normalize();
                if sz.is_zero() {
                    return Err(format!(
                        "{usd} USDC is less than one size step ({} decimals) of {coin}",
                        asset.sz_decimals
                    ));
                }
                sz.to_string()
            }
            _ => return Err("give exactly one of \"size\" (coin units) or \"size_usd\"".into()),
        };
        let mut order = json!({
            "a": asset.index, "b": is_buy, "p": price, "s": size, "r": reduce_only, "t": t,
        });
        if let Some(cloid) = args.get("cloid").and_then(Value::as_str) {
            order["c"] = json!(cloid_arg(cloid)?);
        }
        // Take-profit and stop-loss legs make a `normalTpsl` bracket: they wait for the parent
        // to fill, then protect what it opened.
        let mut legs = Vec::new();
        // A market order's price is its slippage limit, 5% through the mid by default; it fills
        // near the mid, so that is the entry a leg must be on the right side of.
        let is_market = order_type == "market" && trigger_px.is_none();
        let (entry, entry_name) = if is_market && (given("take_profit") || given("stop_loss")) {
            (self.mid(&coin).await?, "the mid")
        } else {
            (px, "the entry price")
        };
        for (key, tpsl) in [("take_profit", "tp"), ("stop_loss", "sl")] {
            if given(key) {
                let leg_px = decimal_arg(args, key)?;
                let lp: Decimal = leg_px.parse().unwrap_or_default();
                // On the right side of the entry, or the leg fires at once.
                let wrong = match (tpsl, is_buy) {
                    ("tp", true) | ("sl", false) => lp <= entry,
                    _ => lp >= entry,
                };
                if wrong && trigger_px.is_none() {
                    let want = if (tpsl == "tp") == is_buy {
                        "above"
                    } else {
                        "below"
                    };
                    return Err(format!(
                        "{key} {leg_px} must be {want} {entry_name} {} for a {} order",
                        entry.normalize(),
                        if is_buy { "buy" } else { "sell" }
                    ));
                }
                legs.push(trigger_order(asset.index, !is_buy, &leg_px, &size, tpsl));
            }
        }
        Ok(Built {
            coin,
            is_buy,
            size: size.parse().unwrap_or_default(),
            px,
            reduce_only,
            taker,
            order,
            legs,
        })
    }

    async fn place_order(&self, args: &Value) -> Result<Value, String> {
        let built = self.build_order(args).await?;
        self.guard(&built).await?;
        let price = built.order["p"].clone();
        let outcome = outcomes::outcome_enc(&built.coin).is_some()
            || built.coin.starts_with('@')
            || built.coin.contains('/');
        let mut orders = vec![built.order];
        let grouping = if built.legs.is_empty() {
            "na"
        } else {
            "normalTpsl"
        };
        orders.extend(built.legs);
        let action = json!({"type": "order", "orders": orders, "grouping": grouping});
        let response = self.exchange(action).await.map_err(|e| {
            if outcome && e.contains("insufficient spot balance") {
                format!(
                    "{e} (spot pairs and outcome shares are bought with spot USDC and sold \
                     from your token balance; move USDC to spot with transfer_usdc, and see \
                     spotBalances in get_account)"
                )
            } else {
                e
            }
        })?;
        let placed: Vec<u64> = response["response"]["data"]["statuses"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|s| {
                s["resting"]["oid"]
                    .as_u64()
                    .or_else(|| s["filled"]["oid"].as_u64())
            })
            .collect();
        let explained = self.link_pending_notes(&placed);
        let mut answer = json!({"response": response, "sentPx": price});
        if explained > 0 {
            answer["journal"] = json!(format!(
                "linked {explained} note(s) written with session_annotate to this order"
            ));
        }
        // A resting order: say where it sits in the queue, which no real venue can tell you.
        let resting = response["response"]["data"]["statuses"][0]["resting"]["oid"].as_u64();
        if let Some(oid) = resting
            && let Ok(rows) = self.queue().await
            && let Some(row) = rows.into_iter().find(|r| r["oid"].as_u64() == Some(oid))
        {
            answer["queue"] = row["queue"].clone();
        }
        Ok(answer)
    }

    /// What taking `size` from the book now would cost: average and worst price, slippage
    /// from the mid in basis points, and what the visible book cannot fill.
    async fn walk(&self, coin: &str, is_buy: bool, size: Decimal) -> Result<Value, String> {
        if size <= Decimal::ZERO {
            return Err("size must be above 0".into());
        }
        let book = self.info(json!({"type": "l2Book", "coin": coin})).await?;
        let side = if is_buy { 1 } else { 0 };
        let level = |l: &Value, k: &str| l[k].as_str().and_then(|v| v.parse::<Decimal>().ok());
        let best = |i: usize| book["levels"][i].get(0).and_then(|l| level(l, "px"));
        let mid = match (best(0), best(1)) {
            (Some(b), Some(a)) => (b + a) / Decimal::TWO,
            _ => return Err(format!("no two-sided book for {coin}")),
        };
        let (mut left, mut cost, mut worst, mut levels) = (size, Decimal::ZERO, None, 0);
        for l in book["levels"][side].as_array().into_iter().flatten() {
            if left.is_zero() {
                break;
            }
            let (Some(px), Some(sz)) = (level(l, "px"), level(l, "sz")) else {
                continue;
            };
            let take = left.min(sz);
            cost += take * px;
            left -= take;
            worst = Some(px);
            levels += 1;
        }
        let filled = size - left;
        let avg = if filled.is_zero() {
            None
        } else {
            Some(cost / filled)
        };
        let bps = avg.map(|a| ((a - mid) / mid * Decimal::from(10_000)).abs().round_dp(2));
        Ok(json!({
            "coin": coin, "side": if is_buy { "buy" } else { "sell" },
            "size": size.normalize().to_string(),
            "mid": mid.normalize().to_string(),
            "avgPx": avg.map(|a| a.round_dp(8).normalize().to_string()),
            "worstPx": worst.map(|w| w.normalize().to_string()),
            "slippageBps": bps.map(|b| b.normalize().to_string()),
            "levelsUsed": levels,
            "notional": cost.round_dp(2).normalize().to_string(),
            "unfilled": left.normalize().to_string(),
            "note": "visible book only (20 levels a side); paper fills walk the same book",
        }))
    }

    async fn preview_order(&self, args: &Value) -> Result<Value, String> {
        let o = self.build_order(args).await?;
        let blocked = self.guard(&o).await.err();
        let notional = o.size * o.px;
        let fees = self
            .info(json!({"type": "userFees", "user": self.user()}))
            .await?;
        let rate = |k: &str| fees[k].as_str().and_then(|r| r.parse::<Decimal>().ok());
        let mut answer = json!({
            "order": o.order, "legs": o.legs,
            "notionalAtLimitPx": notional.round_dp(2).normalize().to_string(),
            "wouldBeBlocked": blocked,
            "sent": false,
        });
        if o.order["t"].get("trigger").is_some() {
            answer["kind"] = json!("trigger: rests until the mark crosses triggerPx");
        } else if o.taker {
            let walk = self.walk(&o.coin, o.is_buy, o.size).await?;
            let fee = rate("userCrossRate").map(|r| {
                (walk["notional"]
                    .as_str()
                    .and_then(|n| n.parse::<Decimal>().ok())
                    .unwrap_or(notional)
                    * r)
                    .round_dp(4)
                    .normalize()
                    .to_string()
            });
            answer["kind"] = json!("taker: fills now against the book, up to the limit price");
            answer["fill"] = walk;
            answer["estFee"] = json!(fee);
        } else {
            // Would it cross? Otherwise, how much already rests at that price ahead of it.
            let book = self.info(json!({"type": "l2Book", "coin": o.coin})).await?;
            let px_of = |l: &Value| l["px"].as_str().and_then(|v| v.parse::<Decimal>().ok());
            let opposite_best = book["levels"][if o.is_buy { 1 } else { 0 }]
                .get(0)
                .and_then(px_of);
            let crosses =
                opposite_best.is_some_and(|b| if o.is_buy { o.px >= b } else { o.px <= b });
            let same = book["levels"][if o.is_buy { 0 } else { 1 }]
                .as_array()
                .cloned()
                .unwrap_or_default();
            let ahead = same
                .iter()
                .find(|l| px_of(l) == Some(o.px))
                .map_or("0".to_string(), |l| {
                    l["sz"].as_str().unwrap_or("0").to_string()
                });
            answer["kind"] = json!(if crosses {
                "crosses the spread: fills as taker (Alo would be rejected)"
            } else {
                "maker: rests in the book"
            });
            answer["sizeAheadAtPrice"] = json!(ahead);
            answer["estFee"] = json!(
                rate("userAddRate").map(|r| (notional * r).round_dp(4).normalize().to_string())
            );
        }
        Ok(answer)
    }

    async fn list_markets(&self, args: &Value) -> Result<Value, String> {
        let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(20) as usize;
        let sort = args
            .get("sort_by")
            .and_then(Value::as_str)
            .unwrap_or("volume");
        let market = args.get("market").and_then(Value::as_str).unwrap_or("perp");
        if market == "spot" {
            return self.list_spot(limit).await;
        }
        if market == "dexes" {
            let dexs = self.info(json!({"type": "perpDexs"})).await?;
            let rows: Vec<Value> = dexs
                .as_array()
                .into_iter()
                .flatten()
                .filter(|d| !d.is_null())
                .map(|d| json!({"dex": d["name"], "fullName": d["fullName"], "deployer": d["deployer"]}))
                .collect();
            return Ok(json!({"dexes": rows,
                "howToTrade": "list_markets with market set to a dex name lists its perps (named dex:COIN); fund the dex first with transfer_usdc to that dex"}));
        }
        let body = if market == "perp" {
            json!({"type": "metaAndAssetCtxs"})
        } else {
            json!({"type": "metaAndAssetCtxs", "dex": market})
        };
        let both = self.info(body).await.map_err(|e| {
            format!("{e} (market must be perp, spot, dexes or a builder dex name such as xyz)")
        })?;
        let universe = both[0]["universe"].as_array().cloned().unwrap_or_default();
        let ctxs = both[1].as_array().cloned().unwrap_or_default();
        let num = |v: &Value| {
            v.as_str()
                .and_then(|s| s.parse::<f64>().ok())
                .unwrap_or(0.0)
        };
        let mut rows: Vec<Value> = universe
            .iter()
            .zip(ctxs.iter())
            .filter(|(u, _)| u["isDelisted"] != true)
            .map(|(u, c)| {
                let (m, p) = (num(&c["markPx"]), num(&c["prevDayPx"]));
                let change = (p > 0.0).then(|| format!("{:.2}%", (m / p - 1.0) * 100.0));
                json!({
                    "coin": u["name"], "maxLeverage": u["maxLeverage"], "szDecimals": u["szDecimals"],
                    "markPx": c["markPx"], "midPx": c["midPx"], "funding": c["funding"],
                    "openInterest": c["openInterest"], "dayNtlVlm": c["dayNtlVlm"],
                    "change24h": change,
                })
            })
            .collect();
        let key = |r: &Value| -> f64 {
            match sort {
                "funding" => num(&r["funding"]).abs(),
                "open_interest" => num(&r["openInterest"]) * num(&r["markPx"]),
                _ => num(&r["dayNtlVlm"]),
            }
        };
        if !["volume", "funding", "open_interest"].contains(&sort) {
            return Err("\"sort_by\" must be volume, funding or open_interest".into());
        }
        rows.sort_by(|a, b| key(b).total_cmp(&key(a)));
        rows.truncate(limit);
        Ok(json!({"market": market, "sortedBy": sort, "markets": rows}))
    }

    /// `list_markets` for spot: each pair's API coin name, its readable name, prices and 24h
    /// volume, by volume.
    async fn list_spot(&self, limit: usize) -> Result<Value, String> {
        let both = self.info(json!({"type": "spotMetaAndAssetCtxs"})).await?;
        let tokens = both[0]["tokens"].as_array().cloned().unwrap_or_default();
        let name = |i: &Value| {
            i.as_u64()
                .and_then(|i| tokens.iter().find(|t| t["index"].as_u64() == Some(i)))
                .and_then(|t| t["name"].as_str())
                .unwrap_or("?")
                .to_string()
        };
        let ctxs = both[1].as_array().cloned().unwrap_or_default();
        let mut rows: Vec<Value> = both[0]["universe"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|p| {
                let coin = p["name"].as_str().unwrap_or_default();
                let ctx = ctxs
                    .iter()
                    .find(|c| c["coin"] == coin)
                    .cloned()
                    .unwrap_or(Value::Null);
                let (m, prev) = (dec_of(&ctx["markPx"]), dec_of(&ctx["prevDayPx"]));
                let change = (!prev.is_zero()).then(|| {
                    format!(
                        "{:.2}%",
                        ((m / prev - Decimal::ONE) * Decimal::ONE_HUNDRED).round_dp(2)
                    )
                });
                json!({
                    "coin": coin,
                    "pair": format!("{}/{}", name(&p["tokens"][0]), name(&p["tokens"][1])),
                    "markPx": ctx["markPx"], "midPx": ctx["midPx"],
                    "dayNtlVlm": ctx["dayNtlVlm"], "change24h": change,
                })
            })
            .collect();
        rows.sort_by(|a, b| dec_of(&b["dayNtlVlm"]).cmp(&dec_of(&a["dayNtlVlm"])));
        rows.truncate(limit);
        Ok(
            json!({"market": "spot", "sortedBy": "volume", "markets": rows,
            "howToTrade": "place_order with coin set to the coin column (e.g. @107 for HYPE/USDC), paid from spot USDC (transfer_usdc to spot first)"}),
        )
    }

    /// `list_outcomes`: HIP-4 prediction markets as plain questions, with both sides' coins and
    /// the implied probability from the mids.
    async fn list_outcomes(&self, args: &Value) -> Result<Value, String> {
        let limit = args
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(20)
            .clamp(1, 500) as usize;
        let text = |k: &str| {
            args.get(k)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        };
        let filter = outcomes::Filter {
            query: text("query"),
            underlying: text("underlying"),
            limit,
        };
        let meta = self.info(json!({"type": "outcomeMeta"})).await?;
        if meta["outcomes"].as_array().is_none() {
            return Err(format!(
                "this server has no outcome markets (outcomeMeta answered {meta})"
            ));
        }
        let mids = self.info(json!({"type": "allMids"})).await?;
        let (matched, rows) = outcomes::rows(&meta, &mids, &filter);
        Ok(json!({
            "matched": matched,
            "shown": rows.len(),
            "outcomes": rows,
            "howToTrade": "Each side is a coin: buy side 0 (Yes) or side 1 (No) with place_order \
                coin \"#<n>\", in whole shares at a price between 0 and 1 (at most 5 decimals). \
                A share pays 1 USDC if its side wins, 0 if not (a scalar's Long/Short pay a \
                fraction). Side 0's mid is the market's implied probability. Buys are paid from \
                spot USDC (transfer_usdc to spot first unless the server runs unified accounts); \
                close_position sells the shares.",
        }))
    }

    /// `challenge_status`: the operator's challenge rules on this account and where it stands.
    /// Read-only: rules are set by the operator, never by a tool.
    async fn challenge_status(&self) -> Result<Value, String> {
        let row = self
            .admin_get(&format!("/accounts/{}/rules", self.user()))
            .await?;
        let mut answer = json!({
            "rules": row["rules"],
            "status": row["status"],
            "set_by": "the operator, through the admin API; tools cannot change or clear them",
        });
        if row["rules"].is_null() {
            answer["note"] = json!("no challenge is set on this account");
        } else if row["status"]["locked"] == true {
            answer["note"] = json!(
                "the account is locked by a rule breach: new orders are refused until the operator starts a new challenge"
            );
        }
        Ok(answer)
    }

    /// `leaderboard`: every paper account on this server ranked over a window, and this
    /// account's place (`GET /shadowbook/leaderboard`).
    async fn leaderboard(&self, args: &Value) -> Result<Value, String> {
        let window = args
            .get("window")
            .and_then(Value::as_str)
            .unwrap_or("allTime");
        let sort = args.get("sort").and_then(Value::as_str).unwrap_or("pnl");
        let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(10) as usize;
        let board = self
            .admin_get(&format!("/leaderboard?window={window}&sort={sort}"))
            .await?;
        let rows = board["leaderboardRows"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let slot = ["day", "week", "month", "allTime"]
            .iter()
            .position(|w| *w == window)
            .unwrap_or(3);
        let me = self.user().to_lowercase();
        let row = |rank: usize, r: &Value| {
            let perf = &r["windowPerformances"][slot][1];
            json!({
                "rank": rank,
                "address": r["ethAddress"],
                "name": r["displayName"],
                "you": r["ethAddress"].as_str().is_some_and(|a| a.to_lowercase() == me),
                "pnl": perf["pnl"],
                "roi": perf["roi"],
                "volume": perf["vlm"],
                "account_value": r["accountValue"],
            })
        };
        let top: Vec<Value> = rows
            .iter()
            .enumerate()
            .take(limit)
            .map(|(i, r)| row(i + 1, r))
            .collect();
        let mine = rows
            .iter()
            .position(|r| {
                r["ethAddress"]
                    .as_str()
                    .is_some_and(|a| a.to_lowercase() == me)
            })
            .map(|i| row(i + 1, &rows[i]));
        Ok(json!({
            "window": window,
            "sorted_by": sort,
            "accounts": rows.len(),
            "top": top,
            "you": mine,
            "note": "pnl excludes deposits and transfers; roi is pnl over the capital that earned it",
        }))
    }

    /// `transfer_usdc`: USDC between the perp account and spot (`usdClassTransfer`).
    async fn transfer_usdc(&self, args: &Value) -> Result<Value, String> {
        let amount = decimal_arg(args, "amount")?;
        if amount.parse::<Decimal>().unwrap_or_default().is_zero() {
            return Err("\"amount\" must be above 0".into());
        }
        let to = string_arg(args, "to")?;
        let from = match args.get("from").and_then(Value::as_str) {
            Some(f) => f.to_string(),
            None if to == "perp" => "spot".to_string(),
            None => "perp".to_string(),
        };
        if from == to {
            return Err(format!("\"from\" and \"to\" are both {to}"));
        }
        let plain = |w: &str| w == "spot" || w == "perp";
        if !plain(&to) || !plain(&from) {
            return self.send_between_dexes(&amount, &from, &to).await;
        }
        let to_perp = to == "perp";
        let nonce = self.nonce();
        // On a sub-account the master names it in the amount, as Hyperliquid does.
        let wire_amount = match self.active_sub() {
            Some(sub) => format!("{amount} subaccount:{}", sub.address),
            None => amount.clone(),
        };
        let action = json!({
            "type": "usdClassTransfer",
            "signatureChainId": "0x66eee",
            "hyperliquidChain": "Testnet",
            "amount": wire_amount,
            "toPerp": to_perp,
            "nonce": nonce,
        });
        let sig = sb_signing::sign_user_signed_action(&self.cfg.key, &action)
            .map_err(|e| e.to_string())?;
        let body = json!({"action": action, "nonce": nonce, "signature": sig.to_value()});
        let (status, value) = self.post("/exchange", &body, false).await?;
        check(status, &value)?;
        if value["status"] == "err" {
            return Err(format!("rejected: {}", value["response"]));
        }
        Ok(json!({"moved": amount, "to": if to_perp { "perp" } else { "spot" }, "response": value}))
    }

    /// `transfer_usdc` to or from a builder (HIP-3) dex: a `sendAsset` of the dex's collateral
    /// token to this same account.
    async fn send_between_dexes(
        &self,
        amount: &str,
        from: &str,
        to: &str,
    ) -> Result<Value, String> {
        let dexs = self.info(json!({"type": "perpDexs"})).await?;
        let known: Vec<&str> = dexs
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|d| d["name"].as_str())
            .collect();
        let wire = |w: &str| -> Result<String, String> {
            match w {
                "perp" => Ok(String::new()),
                "spot" => Ok("spot".into()),
                d if known.contains(&d) => Ok(d.to_string()),
                d => Err(format!(
                    "{d} is not spot, perp or a builder dex on this server (dexes: {known:?})"
                )),
            }
        };
        let (source, dest) = (wire(from)?, wire(to)?);
        // The token is the builder dex's collateral (USDC on most).
        let dex = if known.contains(&to) { to } else { from };
        let meta = self.info(json!({"type": "meta", "dex": dex})).await?;
        let collateral = meta["collateralToken"].as_u64().unwrap_or(0);
        let spot = self.info(json!({"type": "spotMeta"})).await?;
        let token = spot["tokens"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|t| t["index"].as_u64() == Some(collateral))
            .ok_or_else(|| format!("{dex}'s collateral token {collateral} is not in spotMeta"))?;
        let token_name = token["name"].as_str().unwrap_or("USDC").to_string();
        let wire_token = format!(
            "{token_name}:{}",
            token["tokenId"].as_str().unwrap_or_default()
        );
        if known.contains(&to) && known.contains(&from) {
            let other = self.info(json!({"type": "meta", "dex": from})).await?;
            if other["collateralToken"].as_u64() != Some(collateral) {
                return Err(format!(
                    "{from} and {to} use different collateral; move through perp"
                ));
            }
        }
        let nonce = self.nonce();
        let action = json!({
            "type": "sendAsset",
            "signatureChainId": "0x66eee",
            "hyperliquidChain": "Testnet",
            "destination": self.user(),
            "sourceDex": source,
            "destinationDex": dest,
            "token": wire_token,
            "amount": amount,
            "fromSubAccount": self.active_sub().map(|s| s.address).unwrap_or_default(),
            "nonce": nonce,
        });
        let sig = sb_signing::sign_user_signed_action(&self.cfg.key, &action)
            .map_err(|e| e.to_string())?;
        let body = json!({"action": action, "nonce": nonce, "signature": sig.to_value()});
        let (status, value) = self.post("/exchange", &body, false).await?;
        check(status, &value)?;
        if value["status"] == "err" {
            return Err(format!("rejected: {}", value["response"]));
        }
        Ok(json!({"moved": amount, "token": token_name, "from": from, "to": to, "response": value}))
    }

    /// Session numbers from the account's fills: realized PnL, fees, volume, maker share, win
    /// rate of closing fills, and the current account value.
    async fn performance(&self) -> Result<Value, String> {
        let fills = self
            .info(json!({"type": "userFills", "user": self.user()}))
            .await?;
        let state = self
            .info(json!({"type": "clearinghouseState", "user": self.user()}))
            .await?;
        let curve = match self.curve("allTime").await {
            Ok((points, _)) => curve_stats(&points),
            Err(e) => json!({"error": e}),
        };
        let unrealized: Decimal = state["assetPositions"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|p| dec_of(&p["position"]["unrealizedPnl"]))
            .sum();
        let mut out = fill_stats(&fills);
        out["unrealizedPnl"] = json!(unrealized.round_dp(4).normalize().to_string());
        out["accountValue"] = state["marginSummary"]["accountValue"].clone();
        out["curve"] = curve;
        out["note"] = json!(
            "fill numbers cover the fills the server keeps (latest 2000); a closing fill is one that realizes PnL (a close, a flip, a liquidation, ADL or a spot sell), counted before fees; curve is the allTime portfolio history (drawdown and Sharpe of trading PnL, deposits excluded); for round trips and the queue-model share run `shadowbook report`"
        );
        Ok(out)
    }

    /// Waits up to `timeout_secs` for an order to leave the book (filled or canceled) or for
    /// the mid to cross a price, polling twice a second.
    async fn wait_for(&self, args: &Value) -> Result<Value, String> {
        let timeout = args
            .get("timeout_secs")
            .and_then(Value::as_u64)
            .unwrap_or(30)
            .clamp(1, 120);
        let oid = args.get("oid").and_then(Value::as_u64);
        let cross = match (args.get("coin").and_then(Value::as_str), args.get("price")) {
            (Some(c), Some(p)) if !p.is_null() => Some((
                c.to_string(),
                decimal_arg(args, "price")?
                    .parse::<Decimal>()
                    .unwrap_or_default(),
            )),
            _ => None,
        };
        if oid.is_none() && cross.is_none() {
            return Err("give \"oid\" to wait for an order, or \"coin\" and \"price\" to wait for the mid to reach a price".into());
        }
        let start_mid = match &cross {
            Some((c, _)) => Some(self.mid(c).await?),
            None => None,
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(timeout);
        loop {
            if let Some(oid) = oid {
                let st = self
                    .info(json!({"type": "orderStatus", "user": self.user(), "oid": oid}))
                    .await?;
                let status = st["order"]["status"].as_str().unwrap_or("unknown");
                if status != "open" && status != "unknown" {
                    return Ok(
                        json!({"event": "order", "oid": oid, "status": status, "order": st["order"]["order"]}),
                    );
                }
            }
            if let (Some((coin, px)), Some(m0)) = (&cross, start_mid) {
                let m = self.mid(coin).await?;
                if (m0 <= *px && m >= *px) || (m0 >= *px && m <= *px) {
                    return Ok(
                        json!({"event": "price", "coin": coin, "mid": m.normalize().to_string(), "target": px.normalize().to_string()}),
                    );
                }
            }
            if std::time::Instant::now() >= deadline {
                return Ok(json!({"event": "timeout", "waitedSecs": timeout}));
            }
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }
    }

    async fn mid(&self, coin: &str) -> Result<Decimal, String> {
        // The middle of the mirrored book orders walk; `allMids` when one side is empty.
        if let Ok(book) = self.info(json!({"type": "l2Book", "coin": coin})).await {
            let best = |i: usize| {
                book["levels"][i][0]["px"]
                    .as_str()
                    .and_then(|p| p.parse::<Decimal>().ok())
            };
            if let (Some(b), Some(a)) = (best(0), best(1)) {
                return Ok((b + a) / Decimal::TWO);
            }
        }
        // A builder dex's mids are their own `allMids`.
        let body = match dex_of(coin) {
            Some(dex) => json!({"type": "allMids", "dex": dex}),
            None => json!({"type": "allMids"}),
        };
        let mids = self.info(body).await?;
        mids[coin]
            .as_str()
            .and_then(|m| m.parse().ok())
            .ok_or_else(|| format!("no mid price for {coin}"))
    }

    /// The IOC price of a market order: the mid moved by `slippage` (default 5%) against us.
    async fn market_px(
        &self,
        coin: &str,
        is_buy: bool,
        args: &Value,
        asset: &Asset,
    ) -> Result<String, String> {
        let slippage: Decimal = match args.get("slippage") {
            None | Some(Value::Null) => Decimal::new(5, 2),
            Some(_) => decimal_arg(args, "slippage")?
                .parse()
                .map_err(|_| "\"slippage\" must be a fraction such as 0.01")?,
        };
        if slippage >= Decimal::ONE {
            return Err("\"slippage\" is a fraction of the price, below 1 (0.01 is 1%)".into());
        }
        let mid = self.mid(coin).await?;
        let factor = if is_buy {
            Decimal::ONE + slippage
        } else {
            Decimal::ONE - slippage
        };
        if asset.outcome {
            // Outcome prices are probabilities: inside (0, 1), 5 decimals at most.
            return Ok(outcomes::outcome_market_price(mid * factor).to_string());
        }
        Ok(market_price_for(
            mid * factor,
            asset.sz_decimals,
            asset.spot,
        ))
    }

    /// `place_twap`: a buy or sell worked over `minutes` in slices; the operator's limits apply
    /// to the whole size.
    async fn twap(&self, args: &Value) -> Result<Value, String> {
        let coin = string_arg(args, "coin")?;
        let asset = self.asset(&coin).await?;
        let is_buy = match string_arg(args, "side")?.as_str() {
            "buy" => true,
            "sell" => false,
            _ => return Err("\"side\" must be \"buy\" or \"sell\"".into()),
        };
        let minutes = args
            .get("minutes")
            .and_then(Value::as_u64)
            .ok_or("\"minutes\" is required: 5 to 10080")?;
        let px = self.mid(&coin).await?;
        let size: Decimal = match (args.get("size"), args.get("size_usd")) {
            (Some(_), None) => decimal_arg(args, "size")?.parse().unwrap_or_default(),
            (None, Some(_)) => {
                let usd: Decimal = decimal_arg(args, "size_usd")?.parse().unwrap_or_default();
                usd / px
            }
            _ => return Err("give exactly one of \"size\" or \"size_usd\"".into()),
        };
        let size = size.round_dp_with_strategy(asset.sz_decimals, RoundingStrategy::ToZero);
        let reduce_only = args
            .get("reduce_only")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let randomize = args
            .get("randomize")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        self.guard(&Built {
            coin: coin.clone(),
            is_buy,
            size,
            px,
            reduce_only,
            taker: true,
            // Slices are bounded at 3% by the exchange itself; no price band check here.
            order: json!({"t": {"trigger": {}}}),
            legs: Vec::new(),
        })
        .await?;
        let action = json!({"type": "twapOrder", "twap": {
            "a": asset.index, "b": is_buy, "s": size.normalize().to_string(),
            "r": reduce_only, "m": minutes, "t": randomize,
        }});
        let r = self.exchange(action).await?;
        let id = twap_status(&r)?;
        Ok(json!({
            "twap_id": id,
            "coin": coin,
            "side": if is_buy { "buy" } else { "sell" },
            "size": size.normalize().to_string(),
            "minutes": minutes,
            "note": "Slices go every 30 s (fewer for small orders, about 10 USDC each) as IOC \
                     orders at most 3% through the mark; missed slices catch up later. Watch it \
                     with get_user_fills; stop it with cancel_twap.",
        }))
    }

    /// `place_trailing_stop`: by default protects the whole current position (reduce-only, the
    /// closing side); with `side` and `size` it can also open.
    async fn trailing_stop(&self, args: &Value) -> Result<Value, String> {
        let coin = string_arg(args, "coin")?;
        let asset = self.perp_asset(&coin).await?;
        let retracement = match (args.get("percent"), args.get("distance")) {
            (Some(_), None) => json!({"pct": format!("{}%", decimal_arg(args, "percent")?)}),
            (None, Some(_)) => json!({"px": decimal_arg(args, "distance")?}),
            _ => {
                return Err(
                    "give exactly one of \"percent\" (1.5 means 1.5%) or \"distance\" \
                            (a price distance)"
                        .into(),
                );
            }
        };
        let szi = self.position(&coin).await.unwrap_or_default();
        let (is_buy, size) = match args.get("side").and_then(Value::as_str) {
            None if szi.is_zero() => {
                return Err(format!(
                    "no {coin} position to protect; give side and size to open with a trailing stop"
                ));
            }
            None => (szi < Decimal::ZERO, szi.abs()),
            Some(side) => {
                let is_buy = match side {
                    "buy" => true,
                    "sell" => false,
                    _ => return Err("\"side\" must be \"buy\" or \"sell\"".into()),
                };
                let size: Decimal = decimal_arg(args, "size")?.parse().unwrap_or_default();
                (is_buy, size)
            }
        };
        let size = size.round_dp_with_strategy(asset.sz_decimals, RoundingStrategy::ToZero);
        let reduce_only = !szi.is_zero() && (szi > Decimal::ZERO) != is_buy && size <= szi.abs();
        let px = self.mid(&coin).await?;
        self.guard(&Built {
            coin: coin.clone(),
            is_buy,
            size,
            px,
            reduce_only,
            taker: false,
            // A trigger order: the price band does not apply.
            order: json!({"t": {"trigger": {}}}),
            legs: Vec::new(),
        })
        .await?;
        let activation = match args.get("activation_price") {
            None | Some(Value::Null) => Value::Null,
            Some(_) => json!(decimal_arg(args, "activation_price")?),
        };
        let action = json!({
            "type": "trailingStop", "asset": asset.index, "isBuy": is_buy,
            "sz": size.normalize().to_string(), "reduceOnly": reduce_only,
            "retracement": retracement, "activationPx": activation,
        });
        let r = self.exchange(action).await?;
        if let Some(oid) = r["response"]["data"]["oid"].as_u64() {
            self.link_pending_notes(&[oid]);
        }
        Ok(json!({
            "oid": r["response"]["data"]["oid"],
            "coin": coin,
            "side": if is_buy { "buy" } else { "sell" },
            "size": size.normalize().to_string(),
            "reduce_only": reduce_only,
            "retracement": retracement,
            "activation_price": activation,
            "note": "Follows the best mark price since activation and fires as a market order when \
                     the mark retraces by the retracement. Its current trigger is in \
                     get_open_orders; cancel it with cancel_order.",
        }))
    }

    /// The operator's limits, checked before anything is sent. Reduce-only orders only face
    /// the price band: getting smaller is always allowed, even after a halt.
    async fn guard(&self, o: &Built) -> Result<(), String> {
        self.guard_with(o, true).await
    }

    /// [`Session::guard`]; `count_open` off leaves the open-order cap to the caller (a batch
    /// counts all its orders at once).
    async fn guard_with(&self, o: &Built, count_open: bool) -> Result<(), String> {
        let limits = &self.cfg.limits;
        let blocked = |why: String| Err(format!("blocked by risk limits: {why}"));
        if let Some(bps) = limits.price_band_bps
            && o.legs.is_empty()
            && o.order["t"].get("trigger").is_none()
        {
            let mid = self.mid(&o.coin).await?;
            let off = ((o.px - mid) / mid).abs() * Decimal::from(10_000);
            // Only a price that is worse than the band for us is refused: far-off passive
            // limits are harmless, crossing far through the book is not.
            let aggressive = if o.is_buy { o.px > mid } else { o.px < mid };
            if aggressive && off > Decimal::from(bps) {
                return blocked(format!(
                    "{} is {} bps through the mid {mid}; price_band_bps is {bps}",
                    o.px,
                    off.round()
                ));
            }
        }
        // Selling outcome shares only ever reduces exposure: spot cannot sell what it lacks.
        let spot_like = outcomes::outcome_enc(&o.coin).is_some()
            || o.coin.starts_with('@')
            || o.coin.contains('/');
        if o.reduce_only || (spot_like && !o.is_buy) {
            return Ok(());
        }
        if self.halted.load(Ordering::Relaxed) {
            return blocked(
                "trading was halted with halt_trading; only reduce-only orders, cancels and \
                 closes are allowed until the operator restarts the MCP server"
                    .into(),
            );
        }
        if let Some(allowed) = &limits.coins
            && !allowed.iter().any(|c| c == &o.coin)
        {
            return blocked(format!(
                "{} is not in the allowed coins {allowed:?}",
                o.coin
            ));
        }
        let notional = o.size * o.px;
        // The size step, to say how much would be allowed.
        let step = match self.asset(&o.coin).await {
            Ok(a) => a.sz_decimals,
            Err(_) => 8,
        };
        let fit = |usd: Decimal| {
            if o.px.is_zero() {
                Decimal::ZERO
            } else {
                (usd / o.px)
                    .max(Decimal::ZERO)
                    .round_dp_with_strategy(step, RoundingStrategy::ToZero)
                    .normalize()
            }
        };
        if let Some(max) = limits.max_order_notional
            && notional > max
        {
            return blocked(format!(
                "order notional {} USDC is over max_order_notional {max}; at {} the largest \
                 allowed size is {} {} (or size_usd up to {max})",
                notional.round_dp(2),
                o.px.normalize(),
                fit(max),
                o.coin
            ));
        }
        if let Some(max) = limits.max_position_notional {
            let szi = self.position(&o.coin).await.unwrap_or_default();
            let after = if o.is_buy { szi + o.size } else { szi - o.size };
            let value = after.abs() * o.px;
            if after.abs() > szi.abs() && value > max {
                // Same side: room up to the cap; the other side: close it, then up to the cap.
                let same_side = szi.is_zero() || (szi > Decimal::ZERO) == o.is_buy;
                let room = if same_side {
                    fit(max - szi.abs() * o.px)
                } else {
                    fit(max + szi.abs() * o.px)
                };
                return blocked(format!(
                    "the {} position would be {} USDC, over max_position_notional {max}; this \
                     order may be at most {room} {} (the position is {} now)",
                    o.coin,
                    value.round_dp(2),
                    o.coin,
                    szi.normalize()
                ));
            }
        }
        if let Some(max) = limits.max_open_orders.filter(|_| count_open) {
            let open = self
                .info(json!({"type": "openOrders", "user": self.user()}))
                .await?;
            let n = open.as_array().map_or(0, Vec::len) + 1 + o.legs.len();
            if n > max {
                return blocked(format!(
                    "{n} open orders would exceed max_open_orders {max} (bracket legs count); \
                     cancel some with cancel_order or cancel_all first"
                ));
            }
        }
        Ok(())
    }

    async fn open_order(&self, oid: u64) -> Result<Value, String> {
        let orders = self
            .info(json!({"type": "frontendOpenOrders", "user": self.user()}))
            .await?;
        orders
            .as_array()
            .into_iter()
            .flatten()
            .find(|o| o["oid"].as_u64() == Some(oid))
            .cloned()
            .ok_or_else(|| format!("no open order with oid {oid}"))
    }

    async fn modify_order(&self, args: &Value) -> Result<Value, String> {
        let oid = args
            .get("oid")
            .and_then(Value::as_u64)
            .ok_or("\"oid\" must be an order id")?;
        let old = self.open_order(oid).await?;
        if old["isTrigger"] == true {
            return Err(
                "modify_order changes limit orders; cancel a trigger order and place it again"
                    .into(),
            );
        }
        let coin = old["coin"].as_str().unwrap_or_default().to_string();
        let asset = self.asset(&coin).await?;
        let price = match args.get("price") {
            None | Some(Value::Null) => decimal_text(&old["limitPx"])?,
            Some(_) => decimal_arg(args, "price")?,
        };
        let size = match args.get("size") {
            None | Some(Value::Null) => decimal_text(&old["sz"])?,
            Some(_) => decimal_arg(args, "size")?,
        };
        if asset.outcome {
            outcomes::check_outcome_price("price", &price)?;
            whole_shares(&size)?;
        }
        let probe = Built {
            coin: coin.clone(),
            is_buy: old["side"] == "B",
            size: size.parse().unwrap_or_default(),
            px: price.parse().unwrap_or_default(),
            reduce_only: old["reduceOnly"].as_bool().unwrap_or(false),
            taker: false,
            order: json!({"t": {"limit": {}}}),
            legs: Vec::new(),
        };
        self.guard(&probe).await?;
        let tif = old["tif"].as_str().unwrap_or("Gtc");
        let side = old["side"].clone();
        let mut order = json!({
            "a": asset.index, "b": side == "B", "p": price, "s": size,
            "r": old["reduceOnly"].as_bool().unwrap_or(false),
            "t": {"limit": {"tif": tif}},
        });
        if let Some(cloid) = old["cloid"].as_str() {
            order["c"] = json!(cloid);
        }
        let response = self
            .exchange(json!({"type": "modify", "oid": oid, "order": order}))
            .await?;
        // The answer carries no oid: the replacement is the newest open order at the new price.
        let want: Decimal = price.parse().unwrap_or_default();
        let orders = self
            .info(json!({"type": "frontendOpenOrders", "user": self.user()}))
            .await?;
        let new_oid = orders
            .as_array()
            .into_iter()
            .flatten()
            .filter(|o| o["coin"] == coin.as_str() && o["side"] == side)
            .filter(|o| {
                o["limitPx"]
                    .as_str()
                    .and_then(|p| p.parse::<Decimal>().ok())
                    == Some(want)
            })
            .filter_map(|o| o["oid"].as_u64())
            .max();
        let mut answer = json!({"response": response, "oid": new_oid, "replaced": oid,
                                "coin": coin, "price": price, "size": size});
        if let Some(new_oid) = new_oid
            && let Ok(rows) = self.queue().await
            && let Some(row) = rows
                .into_iter()
                .find(|r| r["oid"].as_u64() == Some(new_oid))
        {
            answer["queue"] = row["queue"].clone();
        }
        Ok(answer)
    }

    async fn position(&self, coin: &str) -> Result<Decimal, String> {
        if let Some(enc) = outcomes::outcome_enc(coin) {
            // Outcome shares are a spot balance: `+enc`, always long.
            let spot = self
                .info(json!({"type": "spotClearinghouseState", "user": self.user()}))
                .await?;
            let token = format!("+{enc}");
            return spot["balances"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|b| b["coin"] == token.as_str())
                .and_then(|b| b["total"].as_str())
                .and_then(|s| s.parse::<Decimal>().ok())
                .filter(|s| !s.is_zero())
                .ok_or_else(|| format!("no {coin} shares held"));
        }
        if coin.starts_with('@') || coin.contains('/') {
            // A spot pair's holding is the base token's balance, always long.
            let base = self.spot_asset(coin).await?.base.unwrap_or_default();
            let spot = self
                .info(json!({"type": "spotClearinghouseState", "user": self.user()}))
                .await?;
            return spot["balances"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|b| b["coin"] == base.as_str())
                .and_then(|b| b["total"].as_str())
                .and_then(|s| s.parse::<Decimal>().ok())
                .filter(|s| !s.is_zero())
                .ok_or_else(|| format!("no {base} held (the base token of {coin})"));
        }
        let body = match dex_of(coin) {
            Some(dex) => json!({"type": "clearinghouseState", "user": self.user(), "dex": dex}),
            None => json!({"type": "clearinghouseState", "user": self.user()}),
        };
        let state = self.info(body).await?;
        state["assetPositions"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|p| &p["position"])
            .find(|p| p["coin"] == coin)
            .and_then(|p| p["szi"].as_str())
            .and_then(|s| s.parse::<Decimal>().ok())
            .filter(|s| !s.is_zero())
            .ok_or_else(|| format!("no open {coin} position"))
    }

    async fn close_position(&self, args: &Value) -> Result<Value, String> {
        let coin = string_arg(args, "coin")?;
        let szi = self.position(&coin).await?;
        let asset = self.asset(&coin).await?;
        let fraction: Decimal = match args.get("fraction") {
            None | Some(Value::Null) => Decimal::ONE,
            Some(_) => decimal_arg(args, "fraction")?
                .parse()
                .unwrap_or(Decimal::ONE),
        };
        if fraction.is_zero() || fraction > Decimal::ONE {
            return Err("\"fraction\" must be above 0 and at most 1".into());
        }
        let size = (szi.abs() * fraction)
            .round_dp_with_strategy(asset.sz_decimals, RoundingStrategy::ToZero)
            .normalize();
        if size.is_zero() {
            return Err(format!(
                "that fraction of the position rounds to 0 at {} decimals",
                asset.sz_decimals
            ));
        }
        let is_buy = szi.is_sign_negative();
        let price = self.market_px(&coin, is_buy, args, &asset).await?;
        // Spot sells cannot be reduce-only; selling shares can only shrink the holding anyway.
        let order = json!({
            "a": asset.index, "b": is_buy, "p": price, "s": size.to_string(), "r": !asset.spot_like(),
            "t": {"limit": {"tif": "Ioc"}},
        });
        let response = self
            .exchange(json!({"type": "order", "orders": [order], "grouping": "na"}))
            .await?;
        Ok(json!({"response": response, "closed": size.to_string(), "of": szi.abs().to_string()}))
    }

    async fn set_position_tpsl(&self, args: &Value) -> Result<Value, String> {
        let coin = string_arg(args, "coin")?;
        let asset = self.perp_asset(&coin).await?;
        let szi = self.position(&coin).await?;
        let size = szi.abs().normalize().to_string();
        let mut orders = Vec::new();
        for (key, tpsl) in [("take_profit", "tp"), ("stop_loss", "sl")] {
            if args.get(key).is_some_and(|v| !v.is_null()) {
                let px = decimal_arg(args, key)?;
                orders.push(trigger_order(
                    asset.index,
                    szi.is_sign_negative(),
                    &px,
                    &size,
                    tpsl,
                ));
            }
        }
        if orders.is_empty() {
            return Err("give take_profit, stop_loss or both".into());
        }
        let response = self
            .exchange(json!({"type": "order", "orders": orders, "grouping": "positionTpsl"}))
            .await?;
        Ok(json!({"response": response}))
    }

    async fn candles(&self, args: &Value) -> Result<Value, String> {
        let coin = string_arg(args, "coin")?;
        let interval = args.get("interval").and_then(Value::as_str).unwrap_or("1h");
        let ms = interval_ms(interval)
            .ok_or("\"interval\" must be one of 1m 3m 5m 15m 30m 1h 2h 4h 8h 12h 1d 3d 1w 1M")?;
        let count = args
            .get("count")
            .and_then(Value::as_u64)
            .unwrap_or(50)
            .clamp(1, 500);
        let end = now_ms();
        let start = end.saturating_sub(ms * count);
        let candles = self
            .info(json!({"type": "candleSnapshot", "req": {
                "coin": coin, "interval": interval, "startTime": start, "endTime": end,
            }}))
            .await?;
        // Compact rows: time, open, high, low, close, volume, trades. The last one is the
        // candle still forming.
        let all: Vec<Value> = candles.as_array().cloned().unwrap_or_default();
        let skip = all.len().saturating_sub(count as usize);
        let rows: Vec<Value> = all[skip..]
            .iter()
            .map(|c| json!([c["t"], c["o"], c["h"], c["l"], c["c"], c["v"], c["n"]]))
            .collect();
        Ok(json!({"coin": coin, "interval": interval,
                  "columns": ["t", "o", "h", "l", "c", "v", "n"], "candles": rows}))
    }

    async fn cancel_all(&self, args: &Value) -> Result<Value, String> {
        let coin = args.get("coin").and_then(Value::as_str);
        let orders = self
            .info(json!({"type": "frontendOpenOrders", "user": self.user()}))
            .await?;
        let mut cancels = Vec::new();
        for o in orders.as_array().into_iter().flatten() {
            let Some(c) = o["coin"].as_str() else {
                continue;
            };
            if coin.is_some_and(|want| want != c) {
                continue;
            }
            let Some(oid) = o["oid"].as_u64() else {
                continue;
            };
            cancels.push(json!({"a": self.asset(c).await?.index, "o": oid}));
        }
        if cancels.is_empty() {
            return Ok(json!({"cancelled": 0}));
        }
        let n = cancels.len();
        let response = self
            .exchange(json!({"type": "cancel", "cancels": cancels}))
            .await?;
        Ok(json!({"cancelled": n, "response": response}))
    }

    async fn queue(&self) -> Result<Vec<Value>, String> {
        let path = format!("/accounts/{}/queue", self.user());
        let value = self.admin_get(&path).await?;
        Ok(value.as_array().cloned().unwrap_or_default())
    }

    async fn asset(&self, coin: &str) -> Result<Asset, String> {
        if let Some(enc) = outcomes::outcome_enc(coin) {
            // HIP-4 outcome side: spot-like, whole shares, asset id 100000000 + enc.
            return Ok(Asset {
                index: (outcomes::OUTCOME_ASSET_OFFSET + enc) as usize,
                sz_decimals: 0,
                max_leverage: 1,
                outcome: true,
                ..Asset::default()
            });
        }
        if coin.starts_with('@') || coin.contains('/') {
            return self.spot_asset(coin).await;
        }
        // A builder-deployed (HIP-3) perp is `dex:NAME`, asset 100000 + 10000·dex + index.
        let (dex, offset) = match coin.split_once(':') {
            Some((dex, _)) => {
                let dexs = self.info(json!({"type": "perpDexs"})).await?;
                let at = dexs
                    .as_array()
                    .into_iter()
                    .flatten()
                    .position(|d| d["name"] == dex)
                    .ok_or_else(|| {
                        format!("{dex} is not a builder dex on this server (list_markets with market \"dexes\" lists them)")
                    })?;
                (Some(dex.to_string()), 100_000 + 10_000 * at)
            }
            None => (None, 0),
        };
        let body = match &dex {
            Some(d) => json!({"type": "meta", "dex": d}),
            None => json!({"type": "meta"}),
        };
        let key = dex.clone().unwrap_or_default();
        let cached = self
            .meta
            .lock()
            .ok()
            .and_then(|m| m.get(&key).cloned())
            .filter(|(at, _)| at.elapsed() < META_TTL)
            .map(|(_, v)| v);
        let meta = match cached {
            Some(v) => v,
            None => {
                let v = self.info(body).await?;
                if let Ok(mut m) = self.meta.lock() {
                    m.insert(key, (std::time::Instant::now(), v.clone()));
                }
                v
            }
        };
        let universe = meta["universe"].as_array().cloned().unwrap_or_default();
        universe
            .iter()
            .position(|a| a["name"] == coin)
            .map(|index| Asset {
                index: offset + index,
                sz_decimals: universe[index]["szDecimals"].as_u64().unwrap_or(0) as u32,
                max_leverage: universe[index]["maxLeverage"].as_u64().unwrap_or(0),
                dex: dex.clone(),
                ..Asset::default()
            })
            .ok_or_else(|| {
                format!(
                    "{coin} is not a market on this server (names are case-sensitive: perps like \
                     BTC, builder-dex perps like xyz:XYZ100, spot pairs like PURR/USDC or @107, \
                     outcome sides like #<n>; see list_markets and list_outcomes)"
                )
            })
    }

    /// A spot pair by its API name (`PURR/USDC`, `@107`): asset 10000 + index, sizes in the
    /// base token's decimals. `HYPE/USDC` style names of non-canonical pairs are pointed at
    /// their `@<index>` name.
    async fn spot_asset(&self, coin: &str) -> Result<Asset, String> {
        let meta = self.info(json!({"type": "spotMeta"})).await?;
        let tokens = meta["tokens"].as_array().cloned().unwrap_or_default();
        let token = |i: &Value| {
            i.as_u64()
                .and_then(|i| tokens.iter().find(|t| t["index"].as_u64() == Some(i)))
        };
        let pairs = meta["universe"].as_array().cloned().unwrap_or_default();
        let readable = |p: &Value| -> Option<String> {
            Some(format!(
                "{}/{}",
                token(&p["tokens"][0])?["name"].as_str()?,
                token(&p["tokens"][1])?["name"].as_str()?
            ))
        };
        if let Some(p) = pairs.iter().find(|p| p["name"] == coin) {
            let base = token(&p["tokens"][0]);
            return Ok(Asset {
                index: 10_000 + p["index"].as_u64().unwrap_or(0) as usize,
                sz_decimals: base.and_then(|b| b["szDecimals"].as_u64()).unwrap_or(0) as u32,
                max_leverage: 1,
                spot: true,
                base: base.and_then(|b| b["name"].as_str()).map(str::to_string),
                ..Asset::default()
            });
        }
        if let Some(p) = pairs
            .iter()
            .find(|p| readable(p).is_some_and(|r| r.eq_ignore_ascii_case(coin)))
        {
            return Err(format!(
                "{coin} trades as {} on Hyperliquid's API; use that coin name",
                p["name"].as_str().unwrap_or("?")
            ));
        }
        Err(format!(
            "{coin} is not a spot pair on this server (list_markets with market \"spot\" lists them)"
        ))
    }

    /// [`Session::asset`] for tools that only make sense on a perpetual.
    async fn perp_asset(&self, coin: &str) -> Result<Asset, String> {
        let asset = self.asset(coin).await?;
        if asset.outcome {
            return Err(format!(
                "{coin} is an outcome side: fully paid in USDC, with no leverage, margin or \
                 position to protect; sell the shares to exit"
            ));
        }
        if asset.spot {
            return Err(format!(
                "{coin} is a spot pair: fully paid, with no leverage, margin or position to \
                 protect; sell the tokens to exit"
            ));
        }
        Ok(asset)
    }

    /// `GET` on the admin API (bearer token when configured).
    async fn admin_get(&self, path: &str) -> Result<Value, String> {
        let mut req = self.http.get(format!("{}/shadowbook{path}", self.cfg.url));
        if let Some(token) = &self.cfg.admin_token {
            req = req.bearer_auth(token);
        }
        let r = req.send().await.map_err(unreachable_server)?;
        let status = r.status().as_u16();
        let text = r.text().await.map_err(|e| e.to_string())?;
        let value = serde_json::from_str(&text).unwrap_or(Value::String(text));
        check(status, &value)?;
        Ok(value)
    }

    /// POSTs `body`. A `429` (the server's per-IP rate limit, shared by every client on the
    /// machine, or an injected fault) was not processed, so it is sent again after a second, up
    /// to [`RATE_LIMIT_RETRIES`] times; the bucket refills 20 weight a second.
    async fn post(&self, path: &str, body: &Value, admin: bool) -> Result<(u16, Value), String> {
        let mut attempt = 0;
        loop {
            let mut req = self.http.post(format!("{}{path}", self.cfg.url)).json(body);
            if admin && let Some(token) = &self.cfg.admin_token {
                req = req.bearer_auth(token);
            }
            let r = req.send().await.map_err(unreachable_server)?;
            let status = r.status().as_u16();
            let text = r.text().await.map_err(|e| e.to_string())?;
            if status == 429 && attempt < RATE_LIMIT_RETRIES {
                attempt += 1;
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                continue;
            }
            return Ok((
                status,
                serde_json::from_str(&text).unwrap_or(Value::String(text)),
            ));
        }
    }

    async fn info(&self, body: Value) -> Result<Value, String> {
        let (status, value) = self.post("/info", &body, false).await?;
        check(status, &value)?;
        Ok(value)
    }

    async fn admin(&self, path: &str, body: Value) -> Result<Value, String> {
        let (status, value) = self
            .post(&format!("/shadowbook{path}"), &body, true)
            .await?;
        check(status, &value)?;
        Ok(value)
    }

    /// Signs and sends an L1 action the way the SDKs do against a non-mainnet URL.
    /// On a sub-account chosen with `use_account`, the master signs with the sub-account as
    /// `vaultAddress`, as the SDKs do.
    async fn exchange(&self, action: Value) -> Result<Value, String> {
        let vault = self.active_sub().map(|s| s.address);
        self.exchange_as(action, vault.as_deref()).await
    }

    /// [`Session::exchange`] acting for `vault` (`None`: the master itself).
    async fn exchange_as(&self, action: Value, vault: Option<&str>) -> Result<Value, String> {
        let nonce = self.nonce();
        self.exchange_nonce(action, vault, nonce).await
    }

    /// [`Session::exchange_as`] with the nonce given (`createVault` repeats it in the action).
    async fn exchange_nonce(
        &self,
        action: Value,
        vault: Option<&str>,
        nonce: u64,
    ) -> Result<Value, String> {
        let value = self.send_l1(action, vault, nonce).await?;
        // An order or cancel batch answers "ok" with a per-item error inside; to the model a
        // rejected order is a failed call.
        let errors: Vec<&str> = value["response"]["data"]["statuses"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|s| s["error"].as_str())
            .collect();
        if !errors.is_empty() {
            return Err(format!("rejected: {}", errors.join("; ")));
        }
        Ok(value)
    }

    /// Signs and sends an L1 action; only a whole-action error is an `Err` (per-item statuses
    /// are left to the caller).
    async fn send_l1(
        &self,
        action: Value,
        vault: Option<&str>,
        nonce: u64,
    ) -> Result<Value, String> {
        let vault_address = vault
            .map(|v| sb_signing::Address::parse_named(v, "vaultAddress"))
            .transpose()
            .map_err(|e| e.to_string())?;
        let sig = sb_signing::sign_l1_action(
            &self.cfg.key,
            &action,
            nonce,
            vault_address.as_ref(),
            None,
            Source::Testnet,
        )
        .map_err(|e| e.to_string())?;
        let body = json!({
            "action": action, "nonce": nonce, "signature": sig.to_value(),
            "vaultAddress": vault.map(str::to_lowercase), "expiresAfter": null,
        });
        let (status, value) = self.post("/exchange", &body, false).await?;
        check(status, &value)?;
        if value["status"] == "err" {
            return Err(format!("rejected: {}", value["response"]));
        }
        Ok(value)
    }

    /// Milliseconds since the epoch, strictly increasing within the session.
    fn nonce(&self) -> u64 {
        let now = now_ms();
        let mut last = self.last_nonce.load(Ordering::Relaxed);
        loop {
            let next = now.max(last + 1);
            match self
                .last_nonce
                .compare_exchange(last, next, Ordering::Relaxed, Ordering::Relaxed)
            {
                Ok(_) => return next,
                Err(seen) => last = seen,
            }
        }
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// One order's fills rolled up for the journal.
#[derive(Default)]
struct Trade {
    coin: String,
    side: &'static str,
    dir: String,
    first: u64,
    last: u64,
    size: Decimal,
    notional: Decimal,
    pnl: Decimal,
    fees: Decimal,
    fills: u64,
    maker: bool,
}

/// A decimal string (or number) as a `Decimal`; 0 when it is neither.
fn dec_of(v: &Value) -> Decimal {
    v.as_str()
        .and_then(|s| s.parse::<Decimal>().ok())
        .or_else(|| v.as_f64().and_then(Decimal::from_f64))
        .unwrap_or_default()
}

/// USDC to 4 decimals, no trailing zeros.
fn usd_text(d: Decimal) -> String {
    d.round_dp(4).normalize().to_string()
}

/// A float rounded to 6 significant figures, as a JSON number.
fn sig(x: f64) -> Value {
    if !x.is_finite() {
        return Value::Null;
    }
    if x == 0.0 {
        return json!(0.0);
    }
    let digits = 6 - 1 - x.abs().log10().floor() as i32;
    let scale = 10f64.powi(digits);
    json!((x * scale).round() / scale)
}

/// Whether a fill realizes PnL: a close, a flip (`Long > Short`), a liquidation, ADL or a spot
/// sell. Opening fills and spot buys do not.
fn is_closing(dir: &str) -> bool {
    dir.starts_with("Close")
        || dir.contains(" > ")
        || dir.starts_with("Liquidated")
        || dir == "Auto-Deleveraging"
        || dir == "Sell"
}

/// Session numbers from `userFills`: realized PnL, fees, volume, maker share, and over the
/// closing fills ([`is_closing`]) the win rate, average and largest win and loss and the profit
/// factor (gross closed profit over gross closed loss, both before fees).
fn fill_stats(fills: &Value) -> Value {
    let (mut pnl, mut fees, mut volume, mut maker_volume) =
        (Decimal::ZERO, Decimal::ZERO, Decimal::ZERO, Decimal::ZERO);
    let (mut wins, mut closes, mut n) = (0u64, 0u64, 0u64);
    let (mut gross_win, mut gross_loss) = (Decimal::ZERO, Decimal::ZERO);
    let (mut best, mut worst) = (Decimal::ZERO, Decimal::ZERO);
    let mut losses = 0u64;
    for f in fills.as_array().into_iter().flatten() {
        n += 1;
        let closed = dec_of(&f["closedPnl"]);
        if f["dir"].as_str().is_some_and(is_closing) {
            closes += 1;
            if closed > Decimal::ZERO {
                gross_win += closed;
                wins += 1;
            } else if closed < Decimal::ZERO {
                gross_loss -= closed;
                losses += 1;
            }
            best = best.max(closed);
            worst = worst.min(closed);
        }
        pnl += closed;
        fees += dec_of(&f["fee"]);
        let notional = dec_of(&f["px"]) * dec_of(&f["sz"]);
        volume += notional;
        if f["crossed"] == false {
            maker_volume += notional;
        }
    }
    let share = |a: Decimal, b: Decimal| {
        if b.is_zero() {
            None
        } else {
            Some(format!(
                "{:.1}%",
                (a / b * Decimal::ONE_HUNDRED).round_dp(1)
            ))
        }
    };
    json!({
        "fills": n,
        "realizedPnl": pnl.round_dp(4).normalize().to_string(),
        "fees": fees.round_dp(4).normalize().to_string(),
        "netRealized": (pnl - fees).round_dp(4).normalize().to_string(),
        "volume": volume.round_dp(2).normalize().to_string(),
        "makerShare": share(maker_volume, volume),
        "winRate": share(Decimal::from(wins), Decimal::from(closes)),
        "closingFills": closes,
        "avgWin": (wins > 0).then(|| usd_text(gross_win / Decimal::from(wins))),
        "avgLoss": (losses > 0).then(|| usd_text(-gross_loss / Decimal::from(losses))),
        "largestWin": usd_text(best),
        "largestLoss": usd_text(worst),
        "profitFactor": (!gross_loss.is_zero()).then(|| (gross_win / gross_loss).round_dp(2).normalize().to_string()),
    })
}

/// A fraction as a percentage string with two decimals.
fn pct(x: f64) -> Value {
    if x.is_finite() {
        json!(format!("{:.2}%", x * 100.0))
    } else {
        Value::Null
    }
}

/// Return, worst drawdown and an hourly Sharpe ratio of a `(time, value, pnl)` curve, one
/// `portfolio` window (its PnL already measured from the window's start). PnL, not value,
/// drives them so deposits and transfers are not gains or losses.
///
/// - `pnl`: the last point's PnL, the window's PnL as `portfolio` and the leaderboard give it.
/// - `returnPct`: the leaderboard's ROI, `pnl / max(value - pnl)` over the points (the most
///   capital at work in the window); none when that is not positive.
/// - `maxDrawdown`: the largest fall of the PnL from its running peak; `maxDrawdownPct` that
///   fall over the account value at the peak.
/// - `sharpeHourlyAnnualized`: from the last point of each hour, the return of each step
///   `r = Δpnl / value before` over `dt` hours (older samples are hours apart). The drift is
///   `μ = Σr / Σdt` and the variance per hour `σ² = Σ (r - μ·dt)² / dt / (n - 1)`, which for
///   one-hour steps are the usual mean and sample variance; the ratio `μ / σ` is scaled by
///   `√8760`.
fn curve_stats(points: &[(u64, Decimal, Decimal)]) -> Value {
    let (Some(first), Some(last)) = (points.first(), points.last()) else {
        return json!({"note": "no samples yet"});
    };
    let f = |d: Decimal| d.to_f64().unwrap_or(0.0);
    let capital = points
        .iter()
        .map(|(_, v, p)| *v - *p)
        .max()
        .unwrap_or_default();
    let roi = if capital > Decimal::ZERO {
        pct(f(last.2) / f(capital))
    } else {
        Value::Null
    };
    // Drawdown of the PnL curve from its running peak.
    let (mut peak, mut peak_t, mut peak_v) = (f(first.2), first.0, f(first.1));
    let (mut dd, mut dd_pct, mut dd_at) = (0.0, 0.0, None);
    for &(t, v, p) in points {
        let p = f(p);
        if p > peak {
            peak = p;
            peak_t = t;
            peak_v = f(v);
        }
        let d = peak - p;
        if d > dd {
            dd = d;
            dd_pct = if peak_v > 0.0 { d / peak_v } else { 0.0 };
            dd_at = Some((peak_t, t));
        }
    }
    // Returns between the last points of successive hours, each over its length in hours.
    let mut hourly: Vec<(u64, f64, f64)> = Vec::new();
    for &(t, v, p) in points {
        let h = t / 3_600_000;
        match hourly.last_mut() {
            Some(last) if last.0 == h => *last = (h, f(v), f(p)),
            _ => hourly.push((h, f(v), f(p))),
        }
    }
    let steps: Vec<(f64, f64)> = hourly
        .windows(2)
        .filter(|w| w[0].1 > 0.0)
        .map(|w| ((w[1].2 - w[0].2) / w[0].1, (w[1].0 - w[0].0) as f64))
        .collect();
    let sharpe = if steps.len() >= 2 {
        let n = steps.len() as f64;
        let mu = steps.iter().map(|s| s.0).sum::<f64>() / steps.iter().map(|s| s.1).sum::<f64>();
        let var = steps
            .iter()
            .map(|(r, dt)| (r - mu * dt).powi(2) / dt)
            .sum::<f64>()
            / (n - 1.0);
        (var > 0.0).then(|| sig(mu / var.sqrt() * (24.0f64 * 365.0).sqrt()))
    } else {
        None
    };
    json!({
        "startValue": usd_text(first.1),
        "endValue": usd_text(last.1),
        "pnl": usd_text(last.2),
        "returnPct": roi,
        "maxDrawdown": sig(dd),
        "maxDrawdownPct": pct(dd_pct),
        "maxDrawdownFromTo": dd_at.map(|(a, b)| json!([a, b])),
        "hourlyReturns": steps.len(),
        "sharpeHourlyAnnualized": sharpe,
    })
}

/// Indicators from OHLCV bars `[open, high, low, close, volume]`, oldest first.
mod ta {
    /// What `get_indicators` reports; `None` when there are too few bars.
    pub struct Summary {
        pub sma20: Option<f64>,
        pub sma50: Option<f64>,
        pub sma200: Option<f64>,
        pub ema12: Option<f64>,
        pub ema26: Option<f64>,
        pub macd: Option<f64>,
        pub macd_signal: Option<f64>,
        pub macd_hist: Option<f64>,
        pub rsi14: Option<f64>,
        pub atr14: Option<f64>,
        /// (middle, upper, lower)
        pub boll: Option<(f64, f64, f64)>,
        pub vol_avg20: Option<f64>,
        pub change1: Option<f64>,
        pub change10: Option<f64>,
        pub high: f64,
        pub low: f64,
        /// Where the last close sits between low (0) and high (1).
        pub range_pos: Option<f64>,
    }

    pub fn sma(xs: &[f64], n: usize) -> Option<f64> {
        (n > 0 && xs.len() >= n).then(|| xs[xs.len() - n..].iter().sum::<f64>() / n as f64)
    }

    /// The EMA series, seeded with the SMA of the first `n` values (empty if too few).
    pub fn ema_series(xs: &[f64], n: usize) -> Vec<f64> {
        if n == 0 || xs.len() < n {
            return Vec::new();
        }
        let k = 2.0 / (n as f64 + 1.0);
        let mut out = vec![xs[..n].iter().sum::<f64>() / n as f64];
        for x in &xs[n..] {
            let prev = out[out.len() - 1];
            out.push(x * k + prev * (1.0 - k));
        }
        out
    }

    /// Wilder's RSI.
    pub fn rsi(closes: &[f64], n: usize) -> Option<f64> {
        if closes.len() < n + 1 {
            return None;
        }
        let changes: Vec<f64> = closes.windows(2).map(|w| w[1] - w[0]).collect();
        let mut gain = changes[..n].iter().filter(|c| **c > 0.0).sum::<f64>() / n as f64;
        let mut loss = -changes[..n].iter().filter(|c| **c < 0.0).sum::<f64>() / n as f64;
        for c in &changes[n..] {
            gain = (gain * (n as f64 - 1.0) + c.max(0.0)) / n as f64;
            loss = (loss * (n as f64 - 1.0) + (-c).max(0.0)) / n as f64;
        }
        Some(if loss == 0.0 {
            if gain == 0.0 { 50.0 } else { 100.0 }
        } else {
            100.0 - 100.0 / (1.0 + gain / loss)
        })
    }

    /// Wilder's average true range.
    pub fn atr(bars: &[[f64; 5]], n: usize) -> Option<f64> {
        if bars.len() < n + 1 {
            return None;
        }
        let tr: Vec<f64> = bars
            .windows(2)
            .map(|w| {
                let (h, l, pc) = (w[1][1], w[1][2], w[0][3]);
                (h - l).max((h - pc).abs()).max((l - pc).abs())
            })
            .collect();
        let mut atr = tr[..n].iter().sum::<f64>() / n as f64;
        for t in &tr[n..] {
            atr = (atr * (n as f64 - 1.0) + t) / n as f64;
        }
        Some(atr)
    }

    pub fn summary(bars: &[[f64; 5]]) -> Summary {
        let closes: Vec<f64> = bars.iter().map(|b| b[3]).collect();
        let vols: Vec<f64> = bars.iter().map(|b| b[4]).collect();
        let last = closes[closes.len() - 1];
        let e12 = ema_series(&closes, 12);
        let e26 = ema_series(&closes, 26);
        // MACD line over the bars where both EMAs exist, then its 9-EMA.
        let macd_line: Vec<f64> = if e26.is_empty() {
            Vec::new()
        } else {
            let off = e12.len() - e26.len();
            e26.iter()
                .enumerate()
                .map(|(i, s)| e12[i + off] - s)
                .collect()
        };
        let signal = ema_series(&macd_line, 9);
        let macd = macd_line.last().copied();
        let macd_signal = signal.last().copied();
        let boll = sma(&closes, 20).map(|m| {
            let w = &closes[closes.len() - 20..];
            let sd = (w.iter().map(|c| (c - m).powi(2)).sum::<f64>() / 20.0).sqrt();
            (m, m + 2.0 * sd, m - 2.0 * sd)
        });
        let high = bars.iter().map(|b| b[1]).fold(f64::MIN, f64::max);
        let low = bars.iter().map(|b| b[2]).fold(f64::MAX, f64::min);
        let back = |k: usize| (closes.len() > k).then(|| last / closes[closes.len() - 1 - k] - 1.0);
        Summary {
            sma20: sma(&closes, 20),
            sma50: sma(&closes, 50),
            sma200: sma(&closes, 200),
            ema12: e12.last().copied(),
            ema26: e26.last().copied(),
            macd: macd_signal.and(macd),
            macd_signal,
            macd_hist: macd.zip(macd_signal).map(|(m, s)| m - s),
            rsi14: rsi(&closes, 14),
            atr14: atr(bars, 14),
            boll,
            vol_avg20: sma(&vols, 20),
            change1: back(1),
            change10: back(10),
            high,
            low,
            range_pos: (high > low).then(|| (last - low) / (high - low)),
        }
    }
}

fn side_arg(args: &Value) -> Result<bool, String> {
    match string_arg(args, "side")?.to_ascii_lowercase().as_str() {
        "buy" | "b" | "long" => Ok(true),
        "sell" | "s" | "a" | "short" => Ok(false),
        other => Err(format!("\"side\" must be buy or sell, not {other}")),
    }
}

/// A client order id: 16 bytes as 0x plus 32 hex digits.
fn cloid_arg(text: &str) -> Result<String, String> {
    let digits = text.strip_prefix("0x").unwrap_or(text);
    if digits.len() == 32 && digits.chars().all(|c| c.is_ascii_hexdigit()) {
        Ok(format!("0x{}", digits.to_ascii_lowercase()))
    } else {
        Err("\"cloid\" is 0x followed by 32 hex digits".into())
    }
}

/// A reduce-only market trigger order (a take-profit or stop-loss leg).
fn trigger_order(asset: usize, is_buy: bool, px: &str, size: &str, tpsl: &str) -> Value {
    json!({"a": asset, "b": is_buy, "p": px, "s": size, "r": true,
           "t": {"trigger": {"isMarket": true, "triggerPx": px, "tpsl": tpsl}}})
}

fn decimal_text(v: &Value) -> Result<String, String> {
    v.as_str()
        .and_then(|s| s.parse::<Decimal>().ok())
        .map(|d| d.normalize().to_string())
        .ok_or_else(|| format!("unexpected number {v}"))
}

fn interval_ms(interval: &str) -> Option<u64> {
    const M: u64 = 60_000;
    Some(match interval {
        "1m" => M,
        "3m" => 3 * M,
        "5m" => 5 * M,
        "15m" => 15 * M,
        "30m" => 30 * M,
        "1h" => 60 * M,
        "2h" => 120 * M,
        "4h" => 240 * M,
        "8h" => 480 * M,
        "12h" => 720 * M,
        "1d" => 1440 * M,
        "3d" => 3 * 1440 * M,
        "1w" => 7 * 1440 * M,
        "1M" => 30 * 1440 * M,
        _ => return None,
    })
}

/// An order ready to send, with what the guard and the preview need to know about it.
struct Built {
    coin: String,
    is_buy: bool,
    size: Decimal,
    px: Decimal,
    reduce_only: bool,
    /// Takes liquidity at once (market or IOC limit).
    taker: bool,
    order: Value,
    legs: Vec<Value>,
}

#[derive(Default)]
struct Asset {
    index: usize,
    sz_decimals: u32,
    max_leverage: u64,
    /// A HIP-4 outcome side (`#enc`): spot-like, whole shares, prices inside (0, 1).
    outcome: bool,
    /// A spot pair (`PURR/USDC`, `@107`): fully paid, held as a token balance.
    spot: bool,
    /// The spot pair's base token, e.g. `HYPE` for `@107`.
    base: Option<String>,
    /// The builder dex of a HIP-3 perp (`xyz` for `xyz:XYZ100`).
    dex: Option<String>,
}

impl Asset {
    /// Bought and sold outright from a spot balance: no reduce-only, triggers or leverage.
    fn spot_like(&self) -> bool {
        self.outcome || self.spot
    }
}

/// The builder dex of a coin name (`xyz` for `xyz:XYZ100`).
fn dex_of(coin: &str) -> Option<&str> {
    coin.split_once(':').map(|(d, _)| d)
}

/// Outcome shares are whole.
fn whole_shares(size: &str) -> Result<(), String> {
    let d: Decimal = size.parse().map_err(|_| "\"size\" must be a decimal")?;
    if d.fract().is_zero() {
        Ok(())
    } else {
        Err(format!(
            "outcome shares are whole: size {size} is not a whole number"
        ))
    }
}

fn unreachable_server(e: reqwest::Error) -> String {
    format!("cannot reach Shadowbook ({e}); is `shadowbook serve` running?")
}

/// How many times a `429` is retried, a second apart, before the tool reports it.
const RATE_LIMIT_RETRIES: u32 = 5;

fn check(status: u16, value: &Value) -> Result<(), String> {
    if (200..300).contains(&status) {
        Ok(())
    } else if status == 429 {
        Err(format!(
            "rate limited (HTTP 429), still after {RATE_LIMIT_RETRIES} retries a second apart: \
             the server applies mainnet's limit of 1200 request weight a minute per IP, and every \
             bot and agent on this machine shares it. Nothing was done; wait and call again, \
             make fewer calls, or start the server with --no-rate-limit"
        ))
    } else {
        let detail = value.get("error").unwrap_or(value);
        Err(format!("HTTP {status}: {detail}"))
    }
}

/// The `data.status` of a `twapOrder` / `twapCancel` answer: the TWAP id when running, an
/// error for `{"error": ...}`.
fn twap_status(r: &Value) -> Result<Option<u64>, String> {
    let status = &r["response"]["data"]["status"];
    if let Some(e) = status["error"].as_str() {
        return Err(format!("rejected: {e}"));
    }
    Ok(status["running"]["twapId"].as_u64())
}

fn string_arg(args: &Value, name: &str) -> Result<String, String> {
    args.get(name)
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| format!("\"{name}\" is required"))
}

/// A decimal argument given as a string or a JSON number, in wire form (no trailing zeros).
fn decimal_arg(args: &Value, name: &str) -> Result<String, String> {
    let text = match args.get(name) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => return Err(format!("\"{name}\" must be a decimal, e.g. \"0.01\"")),
    };
    let d = Decimal::from_str(text.trim())
        .or_else(|_| Decimal::from_scientific(text.trim()))
        .map_err(|_| format!("\"{name}\" must be a decimal, not {text}"))?;
    if d.is_sign_negative() {
        return Err(format!("\"{name}\" must not be negative"));
    }
    Ok(d.normalize().to_string())
}

/// A price Hyperliquid accepts for a perp: at most five significant figures and at most
/// `6 - szDecimals` decimals (whole numbers are always allowed), as the SDKs round it.
pub fn market_price(px: Decimal, sz_decimals: u32) -> String {
    market_price_for(px, sz_decimals, false)
}

/// [`market_price`] for a perp or, with `spot`, a spot pair (at most `8 - szDecimals` decimals).
pub fn market_price_for(px: Decimal, sz_decimals: u32, spot: bool) -> String {
    let max_decimals = if spot { 8u32 } else { 6 }.saturating_sub(sz_decimals);
    let px = if px >= Decimal::from(100_000) {
        px.round()
    } else {
        // Five significant figures.
        let digits = px.trunc().to_string().trim_start_matches('0').len() as u32;
        let dp = if digits == 0 {
            let mut dp = 0;
            let mut probe = px;
            while probe < Decimal::ONE && !probe.is_zero() && dp < 28 {
                probe *= Decimal::TEN;
                dp += 1;
            }
            dp + 4
        } else {
            5u32.saturating_sub(digits)
        };
        px.round_dp(dp.min(max_decimals))
    };
    px.normalize().to_string()
}

/// Most orders in one `place_orders` call.
const MAX_BATCH: usize = 20;

const RULES_URI: &str = "shadowbook://rules";
const ACCOUNT_URI: &str = "shadowbook://account";
const JOURNAL_URI: &str = "shadowbook://journal";
const ORDERS_URI: &str = "shadowbook://orders";
const FILLS_URI: &str = "shadowbook://fills";

/// The resources: the venue's rules and limits, and live views of the account and journal.
pub fn resource_list() -> Vec<Value> {
    vec![
        json!({"uri": RULES_URI, "name": "rules", "title": "Trading rules and operator limits",
               "description": "How this paper venue behaves, the operator's risk limits, the error formats and the conventions for coins, prices and sizes.",
               "mimeType": "text/markdown"}),
        json!({"uri": ACCOUNT_URI, "name": "account", "title": "Paper account",
               "description": "The active account now: value, margin, positions and spot balances (same as get_account).",
               "mimeType": "application/json"}),
        json!({"uri": JOURNAL_URI, "name": "journal", "title": "Trade journal",
               "description": "Recent trades with the notes that explain them (same as get_journal).",
               "mimeType": "application/json"}),
        json!({"uri": ORDERS_URI, "name": "orders", "title": "Open orders",
               "description": "Resting orders of the active account (same as get_open_orders).",
               "mimeType": "application/json"}),
        json!({"uri": FILLS_URI, "name": "fills", "title": "Recent fills",
               "description": "Fills of the active account, newest first (same as get_user_fills).",
               "mimeType": "application/json"}),
    ]
}

/// The prompts a client can offer its user.
pub fn prompt_list() -> Vec<Value> {
    vec![
        json!({
            "name": "trade_plan",
            "title": "Plan and place a paper trade",
            "description": "Research a coin, decide, write down why, then trade with protection.",
            "arguments": [
                {"name": "coin", "description": "e.g. BTC, ETH", "required": true},
                {"name": "budget_usd", "description": "Largest position in USDC", "required": false},
            ],
        }),
        json!({
            "name": "session_review",
            "title": "Review this paper-trading session",
            "description": "Go through performance, the equity curve and the journal; say what worked.",
            "arguments": [],
        }),
    ]
}

fn prompt(name: &str, args: &Value) -> Result<Value, String> {
    let text = match name {
        "trade_plan" => {
            let coin = args
                .get("coin")
                .and_then(Value::as_str)
                .ok_or("trade_plan needs the coin argument")?;
            let budget = args
                .get("budget_usd")
                .and_then(Value::as_str)
                .map(|b| format!(" Keep the position under {b} USDC."))
                .unwrap_or_default();
            format!(
                "Plan a paper trade in {coin} on Shadowbook.{budget}\n\
                 1. Read shadowbook://rules (or get_risk_limits) and get_account.\n\
                 2. Look at the market: get_market, get_book_summary, get_indicators on two \
                    intervals (e.g. 15m and 4h), get_funding_history.\n\
                 3. Decide long, short or no trade, with an entry, a stop and a target. If no \
                    trade, record why with session_annotate (link: false) and stop.\n\
                 4. Record the reasoning with session_annotate before the order.\n\
                 5. preview_order, then place_order with stop_loss and take_profit.\n\
                 6. Report the order, the fill or resting place, and the risk in USDC."
            )
        }
        "session_review" => "Review this Shadowbook paper-trading session.\n\
             1. get_performance: PnL, fees, win rate, profit factor, drawdown, Sharpe.\n\
             2. get_portfolio_history for the day and all time.\n\
             3. get_journal: for each trade, did the result match the note's reasoning?\n\
             4. Summarize what worked, what did not, and one rule to change next session."
            .to_string(),
        other => return Err(format!("unknown prompt {other}")),
    };
    Ok(json!({
        "description": prompt_list().into_iter().find(|p| p["name"] == name).map(|p| p["description"].clone()),
        "messages": [{"role": "user", "content": {"type": "text", "text": text}}],
    }))
}

fn obj(props: Value, required: &[&str]) -> Value {
    json!({"type": "object", "properties": props, "required": required})
}

/// The tools, with JSON Schemas for their arguments.
pub fn tool_list() -> Vec<Value> {
    let mut tools = tool_list_raw();
    for t in &mut tools {
        let name = t["name"].as_str().unwrap_or_default().to_string();
        if let Some((_, note)) = slim::NOTES.iter().find(|(n, _)| *n == name)
            && let Some(d) = t["description"].as_str()
        {
            t["description"] = json!(format!("{d} {note}"));
        }
        if let Some(props) = t["inputSchema"]["properties"].as_object_mut() {
            props.insert(
                "verbose".into(),
                json!({"type": "boolean", "description": slim::VERBOSE_DOC}),
            );
        } else {
            t["inputSchema"]["properties"] =
                json!({"verbose": {"type": "boolean", "description": slim::VERBOSE_DOC}});
        }
    }
    tools
}

fn tool_list_raw() -> Vec<Value> {
    let coin = json!({"type": "string", "description": "Market name, case-sensitive: a perp (BTC, ETH), a builder-dex perp (xyz:XYZ100), a spot pair by its API name (PURR/USDC, @107), or an outcome side #<n> from list_outcomes"});
    let dec = |d: &str| json!({"type": ["string", "number"], "description": d});
    let read_only = json!({"readOnlyHint": true, "openWorldHint": false});
    let writes = json!({"readOnlyHint": false, "destructiveHint": false, "openWorldHint": false});
    vec![
        json!({
            "name": "get_market",
            "description": "Mark, mid and oracle price, funding rate, open interest, size decimals, max leverage and the top of the live order book for one perpetual.",
            "inputSchema": obj(json!({"coin": coin, "depth": {"type": "integer", "minimum": 1, "maximum": 20, "description": "Book levels per side (default 5)"}}), &["coin"]),
            "annotations": read_only,
        }),
        json!({
            "name": "get_account",
            "description": "The paper account: address, account value, margin used, withdrawable USDC and open positions with entry price, PnL and liquidation price; spot balances; and each builder dex in use with its own margin and positions.",
            "inputSchema": obj(json!({}), &[]),
            "annotations": read_only,
        }),
        json!({
            "name": "get_open_orders",
            "description": "Resting orders of the paper account.",
            "inputSchema": obj(json!({}), &[]),
            "annotations": read_only,
        }),
        json!({
            "name": "get_user_fills",
            "description": "Fills of the paper account, newest first, with fees and closed PnL, plus totals (closed PnL, fees, net) over every matched fill. Filter by coin and by the last hours.",
            "inputSchema": obj(json!({
                "limit": {"type": "integer", "minimum": 1, "maximum": 2000, "description": "How many to show (default 20)"},
                "coin": coin,
                "hours": {"type": "integer", "minimum": 1, "description": "Only fills from the last hours (default: the latest the server keeps)"},
            }), &[]),
            "annotations": read_only,
        }),
        json!({
            "name": "place_order",
            "description": "Place a paper order. Optional take_profit/stop_loss add a bracket; trigger_px makes a stop or take-profit order. With a price it is a limit order (tif Gtc rests, Alo is post-only, Ioc takes what it can now); without one it is a market order sent as Ioc at the mid plus slippage. Resting orders come back with their estimated place in the queue.",
            "inputSchema": obj(json!({
                "coin": coin,
                "side": {"type": "string", "enum": ["buy", "sell"]},
                "size": dec("Size in coin units, within the coin's szDecimals (or give size_usd)"),
                "size_usd": dec("Size in USDC instead of coin units; rounded down to szDecimals"),
                "trigger_px": dec("Makes a trigger order (stop or take-profit) that fires when the mark crosses this price; market unless a price is also given"),
                "tpsl": {"type": "string", "enum": ["tp", "sl"], "description": "Trigger orders: take-profit or stop-loss (default sl)"},
                "price": dec("Limit price; omit for a market order"),
                "order_type": {"type": "string", "enum": ["limit", "market"]},
                "tif": {"type": "string", "enum": ["Gtc", "Alo", "Ioc"]},
                "reduce_only": {"type": "boolean"},
                "slippage": dec("Market orders only: worst price as a fraction from mid (default 0.05)"),
                "take_profit": dec("Trigger price of a take-profit leg that waits for this order to fill"),
                "stop_loss": dec("Trigger price of a stop-loss leg that waits for this order to fill"),
                "cloid": {"type": "string", "description": "Your own order id: 0x and 32 hex digits"},
            }), &["coin", "side"]),
            "annotations": writes,
        }),
        json!({
            "name": "cancel_order",
            "description": "Cancel one resting paper order by its oid or by your cloid.",
            "inputSchema": obj(json!({"coin": coin, "oid": {"type": "integer"}, "cloid": {"type": "string"}}), &["coin"]),
            "annotations": writes,
        }),
        json!({
            "name": "cancel_all",
            "description": "Cancel every resting paper order, or only those in one coin.",
            "inputSchema": obj(json!({"coin": coin}), &[]),
            "annotations": writes,
        }),
        json!({
            "name": "set_leverage",
            "description": "Set leverage and margin mode (cross by default) for one perpetual.",
            "inputSchema": obj(json!({"coin": coin, "leverage": {"type": "integer", "minimum": 1}, "cross": {"type": "boolean"}}), &["coin", "leverage"]),
            "annotations": writes,
        }),
        json!({
            "name": "paper_fund_account",
            "description": "Add paper USDC to the account. Only possible because this is a paper exchange.",
            "inputSchema": obj(json!({"amount": dec("USDC to add")}), &["amount"]),
            "annotations": writes,
        }),
        json!({
            "name": "paper_reset_account",
            "description": "Start the paper account over: positions, orders and fills cleared, balance set to the given amount or the server's starting balance.",
            "inputSchema": obj(json!({"balance": dec("Starting USDC (optional)"), "confirm": {"type": "boolean", "description": "Must be true"}}), &["confirm"]),
            "annotations": {"readOnlyHint": false, "destructiveHint": true, "openWorldHint": false},
        }),
        json!({
            "name": "paper_queue_position",
            "description": "Where each resting order sits in the queue at its price: size ahead of it (a range when estimated, exact with an order-level feed).",
            "inputSchema": obj(json!({"oid": {"type": "integer", "description": "One order (default all)"}}), &[]),
            "annotations": read_only,
        }),
        json!({
            "name": "modify_order",
            "description": "Change the price and/or size of a resting limit order. As on Hyperliquid it is cancel-and-replace: the order gets a new oid (returned) and goes to the back of the queue; attached take-profit and stop-loss legs move with it.",
            "inputSchema": obj(json!({"oid": {"type": "integer"}, "price": dec("New limit price"), "size": dec("New size")}), &["oid"]),
            "annotations": writes,
        }),
        json!({
            "name": "close_position",
            "description": "Close a position, or a fraction of it, with a reduce-only market order.",
            "inputSchema": obj(json!({"coin": coin, "fraction": dec("Share to close, 0 to 1 (default 1)"), "slippage": dec("Worst price as a fraction from mid (default 0.05)")}), &["coin"]),
            "annotations": writes,
        }),
        json!({
            "name": "set_position_tpsl",
            "description": "Attach a take-profit and/or stop-loss to the whole open position (market triggers on the mark price, sized to the position).",
            "inputSchema": obj(json!({"coin": coin, "take_profit": dec("Trigger price"), "stop_loss": dec("Trigger price")}), &["coin"]),
            "annotations": writes,
        }),
        json!({
            "name": "get_candles",
            "description": "Recent OHLCV candles from mainnet, oldest first, as compact rows [t, o, h, l, c, v, n]; the last is still forming. In a replay, built from the trades replayed so far.",
            "inputSchema": obj(json!({"coin": coin, "interval": {"type": "string", "enum": ["1m","3m","5m","15m","30m","1h","2h","4h","8h","12h","1d","3d","1w","1M"]}, "count": {"type": "integer", "minimum": 1, "maximum": 500, "description": "Default 50"}}), &["coin"]),
            "annotations": read_only,
        }),
        json!({
            "name": "get_funding_history",
            "description": "Hourly funding rates and premiums of one perpetual over the last hours. In a replay, the settlements recorded so far (premium 0.0, empty for websocket recordings).",
            "inputSchema": obj(json!({"coin": coin, "hours": {"type": "integer", "minimum": 1, "maximum": 500, "description": "Default 24"}}), &["coin"]),
            "annotations": read_only,
        }),
        json!({
            "name": "get_my_funding",
            "description": "Funding the paper account paid or received over the last hours: every payment, the total, and the total per coin.",
            "inputSchema": obj(json!({"hours": {"type": "integer", "minimum": 1, "description": "Default 24"}}), &[]),
            "annotations": read_only,
        }),
        json!({
            "name": "get_order_status",
            "description": "Status of one order by oid: open, filled, canceled, triggered or rejected, with its details.",
            "inputSchema": obj(json!({"oid": {"type": "integer"}}), &["oid"]),
            "annotations": read_only,
        }),
        json!({
            "name": "place_trailing_stop",
            "description": "Trailing stop on a perp: a stop that follows the best mark price and fires as a market order when the price retraces by percent or distance. Without side and size it protects your whole current position. activation_price delays trailing until the mark reaches it.",
            "inputSchema": obj(json!({
                "coin": coin,
                "percent": dec("Retracement in percent of the best mark: 1.5 means 1.5%"),
                "distance": dec("Retracement as a price distance (instead of percent)"),
                "activation_price": dec("Start trailing only once the mark reaches this price"),
                "side": {"type": "string", "enum": ["buy", "sell"], "description": "Only to open or size it yourself; default closes your position"},
                "size": dec("Coin units, with side"),
            }), &["coin"]),
            "annotations": writes,
        }),
        json!({
            "name": "place_twap",
            "description": "Work a large buy or sell over 5 minutes to 7 days in small slices (TWAP), to get an average price without moving the market. Slices are IOC orders at most 3% through the mark.",
            "inputSchema": obj(json!({
                "coin": coin,
                "side": {"type": "string", "enum": ["buy", "sell"]},
                "size": dec("Total coin units"),
                "size_usd": dec("Total in USDC instead of size (at least 100)"),
                "minutes": {"type": "integer", "minimum": 5, "maximum": 10080},
                "reduce_only": {"type": "boolean"},
                "randomize": {"type": "boolean", "description": "Vary slice sizes by up to 20%"},
            }), &["coin", "side", "minutes"]),
            "annotations": writes,
        }),
        json!({
            "name": "cancel_twap",
            "description": "Stop a running TWAP; slices already filled stay filled.",
            "inputSchema": obj(json!({"coin": coin, "twap_id": {"type": "integer"}}), &["coin", "twap_id"]),
            "annotations": writes,
        }),
        json!({
            "name": "schedule_cancel",
            "description": "Dead man's switch: cancel all open orders in this many seconds unless called again. Without seconds it removes the schedule.",
            "inputSchema": obj(json!({"seconds": {"type": "integer", "minimum": 5}}), &[]),
            "annotations": writes,
        }),
        json!({
            "name": "update_isolated_margin",
            "description": "Add (positive) or remove (negative) USDC margin on an isolated position.",
            "inputSchema": obj(json!({"coin": coin, "amount": dec("USDC; negative removes")}), &["coin", "amount"]),
            "annotations": writes,
        }),
        json!({
            "name": "get_risk_limits",
            "description": "The limits the operator set on your orders (max notional per order, allowed coins). Orders over them are refused before they are sent.",
            "inputSchema": obj(json!({}), &[]),
            "annotations": read_only,
        }),
        json!({
            "name": "preview_order",
            "description": "Dry run of place_order with the same arguments: the exact wire order, notional, estimated fee, whether it takes or rests, the expected fill from walking the book, size already resting at its price, and whether a risk limit would block it. Sends nothing.",
            "inputSchema": obj(json!({
                "coin": coin, "side": {"type": "string", "enum": ["buy", "sell"]},
                "size": dec("Coin units"), "size_usd": dec("USDC"), "price": dec("Limit price; omit for market"),
                "order_type": {"type": "string", "enum": ["limit", "market"]}, "tif": {"type": "string", "enum": ["Gtc", "Alo", "Ioc"]},
                "reduce_only": {"type": "boolean"}, "slippage": dec("Market orders: fraction from mid"),
                "take_profit": dec("Bracket leg"), "stop_loss": dec("Bracket leg"),
                "trigger_px": dec("Trigger order"), "tpsl": {"type": "string", "enum": ["tp", "sl"]},
            }), &["coin", "side"]),
            "annotations": read_only,
        }),
        json!({
            "name": "estimate_fill",
            "description": "What a market order of this size would get from the live book now: average and worst price, slippage from mid in bps, levels used, and any size the visible book cannot fill.",
            "inputSchema": obj(json!({"coin": coin, "side": {"type": "string", "enum": ["buy", "sell"]}, "size": dec("Coin units"), "size_usd": dec("USDC")}), &["coin", "side"]),
            "annotations": read_only,
        }),
        json!({
            "name": "get_recent_trades",
            "description": "The latest public trades in one coin, newest first.",
            "inputSchema": obj(json!({"coin": coin, "limit": {"type": "integer", "minimum": 1, "maximum": 100, "description": "Default 20"}}), &["coin"]),
            "annotations": read_only,
        }),
        json!({
            "name": "list_markets",
            "description": "Listed markets with prices, 24h volume and change: main-dex perps (default; with funding, open interest and max leverage), spot pairs (market spot: the coin name to trade and the readable pair), a builder dex's perps (market set to the dex, e.g. xyz), or the builder dexes themselves (market dexes).",
            "inputSchema": obj(json!({
                "market": {"type": "string", "description": "perp (default), spot, dexes, or a builder dex name such as xyz"},
                "sort_by": {"type": "string", "enum": ["volume", "funding", "open_interest"], "description": "Perps only; spot sorts by volume"},
                "limit": {"type": "integer", "minimum": 1, "maximum": 300, "description": "Default 20"},
            }), &[]),
            "annotations": read_only,
        }),
        json!({
            "name": "get_performance",
            "description": "Session report: realized and unrealized PnL, fees, volume, maker share, win rate, average and largest win and loss, profit factor, account value, and from the equity curve the return, max drawdown and hourly Sharpe ratio (deposits excluded).",
            "inputSchema": obj(json!({}), &[]),
            "annotations": read_only,
        }),
        json!({
            "name": "wait_for",
            "description": "Block until an order leaves the book (filled, canceled, triggered) or the mid reaches a price, or the timeout passes. Use instead of polling.",
            "inputSchema": obj(json!({"oid": {"type": "integer"}, "coin": coin, "price": dec("Wait for the mid to reach this"), "timeout_secs": {"type": "integer", "minimum": 1, "maximum": 120, "description": "Default 30"}}), &[]),
            "annotations": read_only,
        }),
        json!({
            "name": "close_all",
            "description": "Cancel every order and close every position at market.",
            "inputSchema": obj(json!({"confirm": {"type": "boolean", "description": "Must be true"}}), &["confirm"]),
            "annotations": {"readOnlyHint": false, "destructiveHint": true, "openWorldHint": false},
        }),
        json!({
            "name": "halt_trading",
            "description": "Kill switch: cancel all orders and refuse every new order that is not reduce-only until the operator restarts the MCP server. You cannot undo it.",
            "inputSchema": obj(json!({}), &[]),
            "annotations": {"readOnlyHint": false, "destructiveHint": true, "openWorldHint": false},
        }),
        json!({
            "name": "list_outcomes",
            "description": "HIP-4 prediction markets: each outcome as a plain-English question with its Yes and No coins (#<n>, traded with place_order in whole shares), the mid of each side, and the implied probability of Yes. Soonest to settle first.",
            "inputSchema": obj(json!({
                "query": {"type": "string", "description": "Only outcomes whose question or description contains this text (case ignored), e.g. NBA, FOMC, Arsenal"},
                "underlying": {"type": "string", "description": "Only price outcomes on this asset, e.g. BTC, HYPE, xyz:CL"},
                "limit": {"type": "integer", "minimum": 1, "maximum": 500, "description": "Default 20"},
            }), &[]),
            "annotations": read_only,
        }),
        json!({
            "name": "challenge_status",
            "description": "The challenge rules the operator set on this account (max daily loss, max drawdown, profit target) and where it stands: equity, PnL, today's loss, drawdown from the peak, whether a breach locked it, whether the target was reached. Read-only: only the operator sets rules.",
            "inputSchema": obj(json!({}), &[]),
            "annotations": read_only,
        }),
        json!({
            "name": "leaderboard",
            "description": "Every paper account on this Shadowbook server ranked by PnL (or ROI, volume, account value) over a day, week, month or all time, and where this account stands. PnL excludes deposits and transfers.",
            "inputSchema": obj(json!({
                "window": {"type": "string", "enum": ["day", "week", "month", "allTime"], "description": "Default allTime"},
                "sort": {"type": "string", "enum": ["pnl", "roi", "vlm", "accountValue"], "description": "Default pnl"},
                "limit": {"type": "integer", "minimum": 1, "maximum": 500, "description": "Rows in top, default 10"},
            }), &[]),
            "annotations": read_only,
        }),
        json!({
            "name": "transfer_usdc",
            "description": "Move paper USDC between the perp account, spot and builder (HIP-3) dexes. Spot pairs and outcome shares are bought with spot USDC; a builder dex's perps need collateral on that dex (its collateral token is sent).",
            "inputSchema": obj(json!({
                "amount": dec("USDC to move"),
                "to": {"type": "string", "description": "spot, perp, or a builder dex name such as xyz"},
                "from": {"type": "string", "description": "spot, perp or a dex name (default perp, or spot when to is perp)"},
            }), &["amount", "to"]),
            "annotations": writes,
        }),
        json!({
            "name": "session_annotate",
            "description": "Write down why: the note is linked to the next order you place (or to oid, or to none with link false), shown next to its fills by get_journal, and stored in the recorded session for `shadowbook scope` and `report`.",
            "inputSchema": obj(json!({
                "text": {"type": "string"},
                "kind": {"type": "string", "enum": ["decision", "observation", "note"], "description": "Default decision"},
                "oid": {"type": "integer", "description": "Link to this order already placed"},
                "link": {"type": "boolean", "description": "false: a note about no order (a decision not to trade). Default true"},
                "tags": {"type": "array", "items": {"type": "string"}, "description": "Labels, e.g. [\"breakout\", \"BTC\"]"},
            }), &["text"]),
            "annotations": writes,
        }),
        json!({
            "name": "place_orders",
            "description": "Several orders in one signed action (at most 20), e.g. a ladder of limits or both sides of a quote. Each item takes place_order's arguments (no take_profit/stop_loss). Every order is checked against the risk limits first and nothing is sent if one is refused; then each order fills, rests or is rejected on its own.",
            "inputSchema": obj(json!({
                "orders": {"type": "array", "minItems": 1, "maxItems": 20, "items": {"type": "object", "description": "place_order arguments: coin, side, size or size_usd, price, tif, reduce_only, cloid, trigger_px, tpsl, slippage"}},
            }), &["orders"]),
            "annotations": writes,
        }),
        json!({
            "name": "create_vault",
            "description": "Create a paper vault you lead, with your first deposit (at least 100 USDC). Others deposit with vault_transfer; you trade it with use_account; you keep 10% of followers' profit.",
            "inputSchema": obj(json!({
                "name": {"type": "string", "description": "3 to 50 characters"},
                "description": {"type": "string", "description": "10 to 250 characters"},
                "initial_usd": dec("Your first deposit in USDC, at least 100"),
            }), &["name", "description", "initial_usd"]),
            "annotations": writes,
        }),
        json!({
            "name": "vault_transfer",
            "description": "Deposit USDC into a vault or withdraw from it (deposits lock for a day). Omit amount on a withdrawal to take everything.",
            "inputSchema": obj(json!({
                "vault": {"type": "string", "description": "Vault address, or the name of one you lead"},
                "direction": {"type": "string", "enum": ["deposit", "withdraw"]},
                "amount": dec("USDC"),
            }), &["vault", "direction"]),
            "annotations": writes,
        }),
        json!({
            "name": "get_vault",
            "description": "A vault: leader, description, account value, positions, your stake and what you can withdraw, followers, and its performance (return, max drawdown, Sharpe of its equity curve).",
            "inputSchema": obj(json!({"vault": {"type": "string", "description": "Vault address, or the name of one you lead"}}), &["vault"]),
            "annotations": read_only,
        }),
        json!({
            "name": "list_vaults",
            "description": "The vaults you lead and your deposits in vaults.",
            "inputSchema": obj(json!({}), &[]),
            "annotations": read_only,
        }),
        json!({
            "name": "get_rate_limit",
            "description": "The account's request budget as Hyperliquid counts it: requests used, the cap (10000 plus 1 per USDC traded), what is left, and cumulative volume.",
            "inputSchema": obj(json!({}), &[]),
            "annotations": read_only,
        }),
        json!({
            "name": "get_server_time",
            "description": "The server's wall clock and the exchange clock orders and fills use (the recording's time in a replay), and whether it runs live or a replay.",
            "inputSchema": obj(json!({}), &[]),
            "annotations": read_only,
        }),
        json!({
            "name": "get_order_flow",
            "description": "Trade-tape order flow over a window: aggressive buy and sell volume (size, USDC, trades), delta and cumulative volume delta by bucket, buy share, VWAP and the largest trades. The tape is kept from the first call on a coin, so a long window fills in over time (windowCovered says so).",
            "inputSchema": obj(json!({
                "coin": coin,
                "window_secs": {"type": "integer", "minimum": 10, "maximum": 14400, "description": "Default 300"},
                "buckets": {"type": "integer", "minimum": 1, "maximum": 60, "description": "CVD path buckets, default 10"},
            }), &["coin"]),
            "annotations": read_only,
        }),
        json!({
            "name": "get_journal",
            "description": "Trade journal: each order's fills rolled into one trade (size, average price, closed PnL, fees, maker or taker) next to the session_annotate notes that explain it, plus notes about no trade.",
            "inputSchema": obj(json!({
                "limit": {"type": "integer", "minimum": 1, "maximum": 500, "description": "Trades to show (default 20)"},
                "coin": coin,
                "hours": {"type": "integer", "minimum": 1, "description": "Only trades from the last hours"},
            }), &[]),
            "annotations": read_only,
        }),
        json!({
            "name": "get_portfolio_history",
            "description": "Equity curve: account value and trading PnL over a day, week, month or all time (sampled every 15 minutes), with the return, max drawdown and hourly Sharpe ratio. Deposits and transfers are not PnL.",
            "inputSchema": obj(json!({
                "window": {"type": "string", "enum": ["day", "week", "month", "allTime"], "description": "Default day"},
                "max_points": {"type": "integer", "minimum": 2, "maximum": 500, "description": "Points returned, evenly thinned (default 40)"},
            }), &[]),
            "annotations": read_only,
        }),
        json!({
            "name": "get_indicators",
            "description": "Indicators computed from closed candles so you need not do the math: SMA 20/50/200, EMA 12/26, MACD 12/26/9, RSI 14, ATR 14 (and as % of price), Bollinger 20/2 with %B, range position, changes, volume vs its 20-bar average, and a plain reading.",
            "inputSchema": obj(json!({
                "coin": coin,
                "interval": {"type": "string", "enum": ["1m","3m","5m","15m","30m","1h","2h","4h","8h","12h","1d","3d","1w","1M"], "description": "Default 1h"},
            }), &["coin"]),
            "annotations": read_only,
        }),
        json!({
            "name": "get_book_summary",
            "description": "Order book in numbers: best bid and ask, spread in bps, microprice, and the resting size and USDC within bands around the mid (default 10/25/50/100 bps) with the bid/ask imbalance of each (+1 all bids, -1 all asks).",
            "inputSchema": obj(json!({
                "coin": coin,
                "bands_bps": {"type": "array", "items": {"type": "integer", "minimum": 1}, "description": "Band half-widths in bps, default [10, 25, 50, 100]"},
            }), &["coin"]),
            "annotations": read_only,
        }),
        json!({
            "name": "get_order_history",
            "description": "Orders in any state (filled, canceled, triggered, rejected, open), one row per order in its latest state, newest change first, with type, prices, original and remaining size.",
            "inputSchema": obj(json!({
                "limit": {"type": "integer", "minimum": 1, "maximum": 2000, "description": "Default 20"},
                "coin": coin,
                "status": {"type": "string", "description": "Only this status, e.g. filled, canceled, open, triggered, rejected"},
            }), &[]),
            "annotations": read_only,
        }),
        json!({
            "name": "create_sub_account",
            "description": "Create a paper sub-account: a separate account with its own positions and margin, e.g. one per strategy. Fund it with sub_account_transfer and trade it with use_account.",
            "inputSchema": obj(json!({"name": {"type": "string", "description": "A name for it"}}), &["name"]),
            "annotations": writes,
        }),
        json!({
            "name": "list_sub_accounts",
            "description": "The sub-accounts of this account with value, withdrawable USDC, positions and which one the tools act on now.",
            "inputSchema": obj(json!({}), &[]),
            "annotations": read_only,
        }),
        json!({
            "name": "sub_account_transfer",
            "description": "Move perp USDC between the master account and a sub-account.",
            "inputSchema": obj(json!({
                "sub_account": {"type": "string", "description": "Name or address"},
                "amount": dec("USDC"),
                "to": {"type": "string", "enum": ["sub", "master"]},
            }), &["sub_account", "amount", "to"]),
            "annotations": writes,
        }),
        json!({
            "name": "use_account",
            "description": "Choose the account every other tool reads and trades: a sub-account or a vault you lead, by name or address, or \"master\". Risk limits and a halt apply to all of them.",
            "inputSchema": obj(json!({"account": {"type": "string", "description": "Sub-account or led vault name or address, or master"}}), &["account"]),
            "annotations": writes,
        }),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn market_prices_follow_the_sdk_rounding() {
        let p = |s: &str, d| market_price(s.parse().unwrap(), d);
        assert_eq!(p("93456.789", 5), "93457");
        assert_eq!(p("123456.7", 5), "123457");
        assert_eq!(p("3123.456", 4), "3123.5");
        assert_eq!(p("187.12345", 2), "187.12");
        assert_eq!(p("1.234567", 0), "1.2346");
        assert_eq!(p("0.0123456", 0), "0.012346");
        assert_eq!(p("0.0123456", 2), "0.0123");
    }

    #[test]
    fn indicators_match_reference_values() {
        // StockCharts' RSI example closes. The first 14 changes gain 3.34 and lose 1.40 in all,
        // so RS = (3.34 / 14) / (1.40 / 14) and RSI = 100 - 100 / (1 + RS) = 70.464.
        let closes = [
            44.34, 44.09, 44.15, 43.61, 44.33, 44.83, 45.10, 45.42, 45.84, 46.08, 45.89, 46.03,
            45.61, 46.28, 46.28,
        ];
        let rsi = ta::rsi(&closes, 14).unwrap();
        assert!((rsi - 70.464).abs() < 0.001, "{rsi}");
        assert_eq!(ta::rsi(&closes[..14], 14), None);
        let up: Vec<f64> = (0..30).map(f64::from).collect();
        assert_eq!(ta::rsi(&up, 14), Some(100.0));
        assert_eq!(ta::sma(&[1.0, 2.0, 3.0, 4.0], 2), Some(3.5));
        // EMA seeded with the SMA, then k = 2 / (n + 1).
        let e = ta::ema_series(&[1.0, 2.0, 3.0, 4.0], 3);
        assert_eq!(e, vec![2.0, 3.0]);
        // A constant 2-wide range with no gaps has an ATR of 2.
        let bars: Vec<[f64; 5]> = (0..20).map(|_| [10.0, 11.0, 9.0, 10.0, 1.0]).collect();
        assert_eq!(ta::atr(&bars, 14), Some(2.0));
        let s = ta::summary(&bars);
        assert_eq!(s.boll, Some((10.0, 10.0, 10.0)));
        assert_eq!(s.sma50, None);
    }

    #[test]
    fn curve_drawdown_ignores_deposits() {
        let d = |s: &str| s.parse::<Decimal>().unwrap();
        // PnL rises to 100, falls to 40, recovers; a 5000 deposit lifts value but not PnL.
        let pts = [
            (0, d("1000"), d("0")),
            (3_600_000, d("1100"), d("100")),
            (7_200_000, d("6040"), d("40")),
            (10_800_000, d("6090"), d("90")),
        ];
        let s = curve_stats(&pts);
        assert_eq!(s["maxDrawdown"], json!(60.0), "{s}");
        assert_eq!(s["maxDrawdownPct"], "5.45%", "{s}");
        assert_eq!(s["pnl"], "90");
        // The leaderboard's ROI: 90 over the most capital at work, 6040 - 40 = 6000 after the
        // deposit, not over the 1000 the window started with.
        assert_eq!(s["returnPct"], "1.50%");
        assert_eq!(s["hourlyReturns"], 3);
        assert!(s["sharpeHourlyAnnualized"].is_number(), "{s}");
    }

    #[test]
    fn curve_stats_match_hand_calculations() {
        let d = |s: &str| s.parse::<Decimal>().unwrap();
        const H: u64 = 3_600_000;
        // Value 1000 throughout (each gain is withdrawn), hourly PnL steps +10, -5, +20: hourly
        // returns 0.01, -0.005, 0.02. Mean 0.0083333, sample sd 0.0125831, ratio 0.6622662,
        // times sqrt(8760) = 93.5949: 61.9847.
        let pts = [
            (0, d("1000"), d("0")),
            (H, d("1000"), d("10")),
            (2 * H, d("1000"), d("5")),
            (3 * H, d("1000"), d("25")),
        ];
        let s = curve_stats(&pts);
        assert_eq!(s["sharpeHourlyAnnualized"], json!(61.9847), "{s}");
        assert_eq!(s["hourlyReturns"], 3);
        // Peak PnL 10 at value 1000, then 5: a drawdown of 5, 0.50%.
        assert_eq!(s["maxDrawdown"], json!(5.0));
        assert_eq!(s["maxDrawdownPct"], "0.50%");
        assert_eq!(s["maxDrawdownFromTo"], json!([H, 2 * H]));
        // Capital max(1000 - pnl) = 1000 at the start: 25 / 1000.
        assert_eq!(s["returnPct"], "2.50%");

        // A two-hour step (older samples are thinned) is one return over two hours: returns
        // 0.01 (1h), 0.02 (2h), -0.01 (1h). mu = 0.02 / 4 = 0.005 an hour; variance
        // ((0.005)^2 + (0.01)^2 / 2 + (0.015)^2) / 2 = 0.00015, sd 0.0122474; 0.4082483 x
        // 93.5949 = 38.2099. Counting the step as one hour would give 40.8482.
        let pts = [
            (0, d("1000"), d("0")),
            (H, d("1000"), d("10")),
            (3 * H, d("1000"), d("30")),
            (4 * H, d("1000"), d("20")),
        ];
        let s = curve_stats(&pts);
        assert_eq!(s["sharpeHourlyAnnualized"], json!(38.2099), "{s}");
        // The peak's value sets the drawdown percentage: a 5000 deposit before the peak makes
        // a 60 fall 60 / 6100.
        let pts = [
            (0, d("1000"), d("0")),
            (H, d("6100"), d("100")),
            (2 * H, d("6040"), d("40")),
        ];
        let s = curve_stats(&pts);
        assert_eq!(s["maxDrawdownPct"], "0.98%", "{s}");
        // No capital at work: no return.
        let s = curve_stats(&[(0, d("0"), d("0")), (H, d("0"), d("0"))]);
        assert_eq!(s["returnPct"], Value::Null);
    }

    #[test]
    fn closing_fills_include_flips_liquidations_and_spot_sells() {
        let fill = |dir: &str, closed: &str| json!({"dir": dir, "closedPnl": closed, "fee": "1.0", "px": "100", "sz": "1", "crossed": true});
        let fills = json!([
            fill("Open Long", "0.0"),
            fill("Close Long", "30.0"),
            fill("Long > Short", "-10.0"),
            fill("Liquidated Cross Short", "-20.0"),
            fill("Auto-Deleveraging", "5.0"),
            fill("Buy", "0.0"),
            fill("Sell", "15.0"),
        ]);
        let s = fill_stats(&fills);
        // Wins 30 + 5 + 15 = 50, losses 10 + 20 = 30: profit factor 1.67, 3 of 5 won.
        assert_eq!(s["closingFills"], 5);
        assert_eq!(s["profitFactor"], "1.67");
        assert_eq!(s["winRate"], "60.0%");
        assert_eq!(s["largestLoss"], "-20");
        assert_eq!(s["avgLoss"], "-15");
        assert_eq!(s["realizedPnl"], "20");
        assert_eq!(s["netRealized"], "13");
        assert_eq!(s["fees"], "7");
    }

    #[test]
    fn keys_parse_with_or_without_prefix() {
        let k = format!("0x{}", "ab".repeat(32));
        assert_eq!(parse_key(&k).unwrap(), [0xab; 32]);
        assert_eq!(parse_key(&k[2..]).unwrap(), [0xab; 32]);
        assert!(parse_key("0x12").is_err());
        assert!(parse_key(&"zz".repeat(32)).is_err());
    }

    #[test]
    fn decimals_are_sent_in_wire_form() {
        let a = json!({"x": "0.0100", "y": 5, "z": "-1", "w": "abc"});
        assert_eq!(decimal_arg(&a, "x").unwrap(), "0.01");
        assert_eq!(decimal_arg(&a, "y").unwrap(), "5");
        assert!(decimal_arg(&a, "z").is_err());
        assert!(decimal_arg(&a, "w").is_err());
        assert!(decimal_arg(&a, "missing").is_err());
    }
}
