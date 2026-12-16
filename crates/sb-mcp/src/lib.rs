//! A [Model Context Protocol](https://modelcontextprotocol.io) server that lets an LLM agent
//! paper-trade on a running Shadowbook.
//!
//! It speaks MCP over stdio (newline-delimited JSON-RPC 2.0) and turns each tool call into the
//! same signed `/exchange` and `/info` requests a Hyperliquid SDK would send, plus a few calls to
//! Shadowbook's admin API for things only a paper venue can do: funding or resetting the account
//! and showing where a resting order sits in the queue.
//!
//! The signing key is a throwaway one the server creates on first use and keeps in a file; it
//! never holds funds anywhere. Every tool answer carries `"paper": true` so a transcript can
//! never be mistaken for real trading.

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use rust_decimal::prelude::*;
use sb_signing::Source;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};

/// Protocol revisions this server can speak, newest first.
const PROTOCOL_VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

const INSTRUCTIONS: &str = "Paper trading on Shadowbook: a local exchange that mirrors \
Hyperliquid's live mainnet order book and fills orders with a queue model. No real money is \
involved and nothing reaches Hyperliquid. Prices and sizes are decimal strings in Hyperliquid's \
units. Perpetuals only. Use session_annotate to record why you made each decision.";

/// Where the server is and which key signs.
#[derive(Debug, Clone)]
pub struct McpConfig {
    /// Shadowbook's base URL, e.g. `http://127.0.0.1:3001`.
    pub url: String,
    /// The throwaway signing key.
    pub key: [u8; 32],
    /// Bearer token for the admin API, when the server was started with one.
    pub admin_token: Option<String>,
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

fn hex(bytes: &[u8]) -> String {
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
    let mut lines = BufReader::new(reader).lines();
    while let Some(line) = lines.next_line().await.map_err(|e| e.to_string())? {
        if line.trim().is_empty() {
            continue;
        }
        let reply = match serde_json::from_str::<Value>(&line) {
            Ok(msg) => session.handle(&msg).await,
            Err(e) => Some(rpc_error(
                &Value::Null,
                -32700,
                &format!("parse error: {e}"),
            )),
        };
        if let Some(reply) = reply {
            let mut text = reply.to_string();
            text.push('\n');
            writer
                .write_all(text.as_bytes())
                .await
                .map_err(|e| e.to_string())?;
            writer.flush().await.map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

fn rpc_error(id: &Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

/// One agent's connection: the HTTP client, its key and address.
pub struct Session {
    cfg: McpConfig,
    http: reqwest::Client,
    address: String,
    last_nonce: AtomicU64,
}

impl Session {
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
            address,
            last_nonce: AtomicU64::new(0),
        })
    }

    /// The paper account's address.
    pub fn address(&self) -> &str {
        &self.address
    }

    /// Answers one JSON-RPC message; `None` for notifications.
    pub async fn handle(&self, msg: &Value) -> Option<Value> {
        let method = msg.get("method").and_then(Value::as_str);
        let Some(id) = msg.get("id").filter(|id| !id.is_null()) else {
            // Notifications (`notifications/initialized`, `notifications/cancelled`, ...) and
            // responses to requests we never send need no answer.
            return None;
        };
        let Some(method) = method else {
            return Some(rpc_error(id, -32600, "missing method"));
        };
        let params = msg.get("params").cloned().unwrap_or(Value::Null);
        let result = match method {
            "initialize" => {
                let asked = params.get("protocolVersion").and_then(Value::as_str);
                let version = asked
                    .filter(|v| PROTOCOL_VERSIONS.contains(v))
                    .unwrap_or(PROTOCOL_VERSIONS[0]);
                json!({
                    "protocolVersion": version,
                    "capabilities": {"tools": {"listChanged": false}},
                    "serverInfo": {
                        "name": "shadowbook",
                        "title": "Shadowbook paper trading",
                        "version": env!("CARGO_PKG_VERSION"),
                    },
                    "instructions": INSTRUCTIONS,
                })
            }
            "ping" => json!({}),
            "tools/list" => json!({"tools": tool_list()}),
            "tools/call" => {
                let Some(name) = params.get("name").and_then(Value::as_str) else {
                    return Some(rpc_error(id, -32602, "tools/call needs a name"));
                };
                if !tool_list().iter().any(|t| t["name"] == name) {
                    return Some(rpc_error(id, -32602, &format!("unknown tool {name}")));
                }
                let args = params.get("arguments").cloned().unwrap_or(json!({}));
                match self.call_tool(name, &args).await {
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
                return Some(rpc_error(
                    id,
                    -32601,
                    &format!("method not found: {method}"),
                ));
            }
        };
        Some(json!({"jsonrpc": "2.0", "id": id, "result": result}))
    }

    /// Runs one tool. Errors are messages for the model, not protocol errors.
    pub async fn call_tool(&self, name: &str, args: &Value) -> Result<Value, String> {
        match name {
            "get_market" => self.get_market(args).await,
            "get_account" => self.get_account().await,
            "get_open_orders" => {
                let orders = self
                    .info(json!({"type": "frontendOpenOrders", "user": self.address}))
                    .await?;
                Ok(json!({"orders": orders}))
            }
            "get_user_fills" => {
                let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(20) as usize;
                let fills = self
                    .info(json!({"type": "userFills", "user": self.address}))
                    .await?;
                let fills: Vec<Value> = fills
                    .as_array()
                    .map(|a| a.iter().take(limit).cloned().collect())
                    .unwrap_or_default();
                Ok(json!({"fills": fills}))
            }
            "place_order" => self.place_order(args).await,
            "cancel_order" => {
                let coin = string_arg(args, "coin")?;
                let oid = args
                    .get("oid")
                    .and_then(Value::as_u64)
                    .ok_or("\"oid\" must be an order id")?;
                let asset = self.asset(&coin).await?.index;
                let action = json!({"type": "cancel", "cancels": [{"a": asset, "o": oid}]});
                Ok(json!({"response": self.exchange(action).await?}))
            }
            "cancel_all" => self.cancel_all(args).await,
            "set_leverage" => {
                let coin = string_arg(args, "coin")?;
                let leverage = args
                    .get("leverage")
                    .and_then(Value::as_u64)
                    .ok_or("\"leverage\" must be a whole number")?;
                let cross = args.get("cross").and_then(Value::as_bool).unwrap_or(true);
                let asset = self.asset(&coin).await?.index;
                let action = json!({
                    "type": "updateLeverage", "asset": asset, "isCross": cross, "leverage": leverage,
                });
                Ok(json!({"response": self.exchange(action).await?}))
            }
            "paper_fund_account" => {
                let amount = decimal_arg(args, "amount")?;
                let path = format!("/accounts/{}/fund", self.address);
                let row = self.admin(&path, json!({"amount": amount})).await?;
                Ok(json!({"account": row}))
            }
            "paper_reset_account" => {
                let body = match args.get("balance") {
                    None | Some(Value::Null) => json!({}),
                    Some(_) => json!({"balance": decimal_arg(args, "balance")?}),
                };
                let path = format!("/accounts/{}/reset", self.address);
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
            "session_annotate" => {
                let text = string_arg(args, "text")?;
                let kind = args
                    .get("kind")
                    .and_then(Value::as_str)
                    .unwrap_or("decision");
                let body = json!({"user": self.address, "kind": kind, "text": text});
                let (status, value) = self.post("/shadowbook/annotate", &body, false).await?;
                if status == 409 {
                    return Err(
                        "this server is not recording a session, so notes cannot be \
                                stored (start it without --no-record)"
                            .into(),
                    );
                }
                check(status, &value)?;
                Ok(json!({"annotation": value}))
            }
            other => Err(format!("unknown tool {other}")),
        }
    }

    async fn get_market(&self, args: &Value) -> Result<Value, String> {
        let coin = string_arg(args, "coin")?;
        let depth = args.get("depth").and_then(Value::as_u64).unwrap_or(5) as usize;
        let asset = self.asset(&coin).await?;
        let ctxs = self.info(json!({"type": "metaAndAssetCtxs"})).await?;
        let ctx = ctxs
            .get(1)
            .and_then(|c| c.get(asset.index))
            .cloned()
            .unwrap_or(Value::Null);
        let book = self.info(json!({"type": "l2Book", "coin": coin})).await?;
        let side = |i: usize| -> Vec<Value> {
            book["levels"][i]
                .as_array()
                .map(|l| l.iter().take(depth).cloned().collect())
                .unwrap_or_default()
        };
        Ok(json!({
            "coin": coin,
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
            .info(json!({"type": "clearinghouseState", "user": self.address}))
            .await?;
        let positions: Vec<Value> = state["assetPositions"]
            .as_array()
            .map(|a| a.iter().map(|p| p["position"].clone()).collect())
            .unwrap_or_default();
        Ok(json!({
            "address": self.address,
            "server": self.cfg.url,
            "marginSummary": state["marginSummary"],
            "withdrawable": state["withdrawable"],
            "positions": positions,
        }))
    }

    async fn place_order(&self, args: &Value) -> Result<Value, String> {
        let coin = string_arg(args, "coin")?;
        let is_buy = match string_arg(args, "side")?.to_ascii_lowercase().as_str() {
            "buy" | "b" | "long" => true,
            "sell" | "s" | "a" | "short" => false,
            other => return Err(format!("\"side\" must be buy or sell, not {other}")),
        };
        let size = decimal_arg(args, "size")?;
        let reduce_only = args
            .get("reduce_only")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let has_price = args.get("price").is_some_and(|p| !p.is_null());
        let order_type = args
            .get("order_type")
            .and_then(Value::as_str)
            .unwrap_or(if has_price { "limit" } else { "market" });
        let asset = self.asset(&coin).await?;
        let (price, tif) = match order_type {
            "limit" => {
                let tif = args.get("tif").and_then(Value::as_str).unwrap_or("Gtc");
                if !["Gtc", "Alo", "Ioc"].contains(&tif) {
                    return Err("\"tif\" must be Gtc, Alo or Ioc".into());
                }
                (decimal_arg(args, "price")?, tif)
            }
            "market" => {
                let slippage = match args.get("slippage") {
                    None | Some(Value::Null) => Decimal::new(5, 2),
                    Some(_) => decimal_arg(args, "slippage")?.parse().unwrap_or_default(),
                };
                let mids = self.info(json!({"type": "allMids"})).await?;
                let mid: Decimal = mids[&coin]
                    .as_str()
                    .and_then(|m| m.parse().ok())
                    .ok_or_else(|| format!("no mid price for {coin}"))?;
                let factor = if is_buy {
                    Decimal::ONE + slippage
                } else {
                    Decimal::ONE - slippage
                };
                (market_price(mid * factor, asset.sz_decimals), "Ioc")
            }
            other => {
                return Err(format!(
                    "\"order_type\" must be limit or market, not {other}"
                ));
            }
        };
        let order = json!({
            "a": asset.index, "b": is_buy, "p": price, "s": size, "r": reduce_only,
            "t": {"limit": {"tif": tif}},
        });
        let action = json!({"type": "order", "orders": [order], "grouping": "na"});
        let response = self.exchange(action).await?;
        let mut answer = json!({"response": response, "sentPx": price});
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

    async fn cancel_all(&self, args: &Value) -> Result<Value, String> {
        let coin = args.get("coin").and_then(Value::as_str);
        let orders = self
            .info(json!({"type": "frontendOpenOrders", "user": self.address}))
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
        let path = format!(
            "{}/shadowbook/accounts/{}/queue",
            self.cfg.url, self.address
        );
        let mut req = self.http.get(path);
        if let Some(token) = &self.cfg.admin_token {
            req = req.bearer_auth(token);
        }
        let r = req.send().await.map_err(unreachable_server)?;
        let status = r.status().as_u16();
        let value: Value = r.json().await.unwrap_or(Value::Null);
        check(status, &value)?;
        Ok(value.as_array().cloned().unwrap_or_default())
    }

    async fn asset(&self, coin: &str) -> Result<Asset, String> {
        let meta = self.info(json!({"type": "meta"})).await?;
        let universe = meta["universe"].as_array().cloned().unwrap_or_default();
        universe
            .iter()
            .position(|a| a["name"] == coin)
            .map(|index| Asset {
                index,
                sz_decimals: universe[index]["szDecimals"].as_u64().unwrap_or(0) as u32,
                max_leverage: universe[index]["maxLeverage"].as_u64().unwrap_or(0),
            })
            .ok_or_else(|| {
                format!(
                    "{coin} is not a perpetual on this server (names are case-sensitive, e.g. BTC)"
                )
            })
    }

    async fn post(&self, path: &str, body: &Value, admin: bool) -> Result<(u16, Value), String> {
        let mut req = self.http.post(format!("{}{path}", self.cfg.url)).json(body);
        if admin && let Some(token) = &self.cfg.admin_token {
            req = req.bearer_auth(token);
        }
        let r = req.send().await.map_err(unreachable_server)?;
        let status = r.status().as_u16();
        let text = r.text().await.map_err(|e| e.to_string())?;
        Ok((
            status,
            serde_json::from_str(&text).unwrap_or(Value::String(text)),
        ))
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
    async fn exchange(&self, action: Value) -> Result<Value, String> {
        let nonce = self.nonce();
        let sig =
            sb_signing::sign_l1_action(&self.cfg.key, &action, nonce, None, None, Source::Testnet)
                .map_err(|e| e.to_string())?;
        let body = json!({
            "action": action, "nonce": nonce, "signature": sig.to_value(),
            "vaultAddress": null, "expiresAfter": null,
        });
        let (status, value) = self.post("/exchange", &body, false).await?;
        check(status, &value)?;
        if value["status"] == "err" {
            return Err(format!("rejected: {}", value["response"]));
        }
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

    /// Milliseconds since the epoch, strictly increasing within the session.
    fn nonce(&self) -> u64 {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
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

struct Asset {
    index: usize,
    sz_decimals: u32,
    max_leverage: u64,
}

fn unreachable_server(e: reqwest::Error) -> String {
    format!("cannot reach Shadowbook ({e}); is `shadowbook serve` running?")
}

fn check(status: u16, value: &Value) -> Result<(), String> {
    if (200..300).contains(&status) {
        Ok(())
    } else {
        let detail = value.get("error").unwrap_or(value);
        Err(format!("HTTP {status}: {detail}"))
    }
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
    let max_decimals = 6u32.saturating_sub(sz_decimals);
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

fn obj(props: Value, required: &[&str]) -> Value {
    json!({"type": "object", "properties": props, "required": required})
}

/// The tools, with JSON Schemas for their arguments.
pub fn tool_list() -> Vec<Value> {
    let coin = json!({"type": "string", "description": "Perpetual name, e.g. BTC, ETH, SOL"});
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
            "description": "The paper account: address, account value, margin used, withdrawable USDC and open positions with entry price, PnL and liquidation price.",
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
            "description": "Most recent fills of the paper account, newest first, with fees and closed PnL.",
            "inputSchema": obj(json!({"limit": {"type": "integer", "minimum": 1, "maximum": 2000, "description": "How many (default 20)"}}), &[]),
            "annotations": read_only,
        }),
        json!({
            "name": "place_order",
            "description": "Place a paper order. With a price it is a limit order (tif Gtc rests, Alo is post-only, Ioc takes what it can now); without one it is a market order sent as Ioc at the mid plus slippage. Resting orders come back with their estimated place in the queue.",
            "inputSchema": obj(json!({
                "coin": coin,
                "side": {"type": "string", "enum": ["buy", "sell"]},
                "size": dec("Size in coin units, within the coin's szDecimals"),
                "price": dec("Limit price; omit for a market order"),
                "order_type": {"type": "string", "enum": ["limit", "market"]},
                "tif": {"type": "string", "enum": ["Gtc", "Alo", "Ioc"]},
                "reduce_only": {"type": "boolean"},
                "slippage": dec("Market orders only: worst price as a fraction from mid (default 0.05)"),
            }), &["coin", "side", "size"]),
            "annotations": writes,
        }),
        json!({
            "name": "cancel_order",
            "description": "Cancel one resting paper order by its oid.",
            "inputSchema": obj(json!({"coin": coin, "oid": {"type": "integer"}}), &["coin", "oid"]),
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
            "inputSchema": obj(json!({"balance": dec("Starting USDC (optional)")}), &[]),
            "annotations": {"readOnlyHint": false, "destructiveHint": true, "openWorldHint": false},
        }),
        json!({
            "name": "paper_queue_position",
            "description": "Where each resting order sits in the queue at its price: size ahead of it (a range when estimated, exact with an order-level feed).",
            "inputSchema": obj(json!({"oid": {"type": "integer", "description": "One order (default all)"}}), &[]),
            "annotations": read_only,
        }),
        json!({
            "name": "session_annotate",
            "description": "Write a note into the recorded session, e.g. why you placed an order. Notes show up next to the trades in `shadowbook scope` and `report`.",
            "inputSchema": obj(json!({
                "text": {"type": "string"},
                "kind": {"type": "string", "enum": ["decision", "observation", "note"], "description": "Default decision"},
            }), &["text"]),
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
