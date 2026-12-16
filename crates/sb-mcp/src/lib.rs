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
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use rust_decimal::prelude::*;
use sb_signing::Source;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};

pub mod outcomes;

/// Protocol revisions this server can speak, newest first.
const PROTOCOL_VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

const INSTRUCTIONS: &str = "Paper trading on Shadowbook: a local exchange that mirrors \
Hyperliquid's live mainnet order book and fills orders with a queue model. No real money is \
involved and nothing reaches Hyperliquid. Prices and sizes are decimal strings in Hyperliquid's \
units. Perpetuals, plus HIP-4 outcome (prediction) markets: list_outcomes shows each question \
with its Yes and No coins (#<n>), which trade in whole shares at prices between 0 and 1, paid \
from spot USDC (transfer_usdc moves it). Use session_annotate to record why you made each \
decision.";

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
    halted: AtomicBool,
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
            halted: AtomicBool::new(false),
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
                    .info(json!({"type": "clearinghouseState", "user": self.address}))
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
                    .info(json!({"type": "userFunding", "user": self.address, "startTime": start}))
                    .await?;
                Ok(json!({"payments": rows}))
            }
            "get_order_status" => {
                let oid = args
                    .get("oid")
                    .and_then(Value::as_u64)
                    .ok_or("\"oid\" must be an order id")?;
                let status = self
                    .info(json!({"type": "orderStatus", "user": self.address, "oid": oid}))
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
                let path = format!("/accounts/{}/fund", self.address);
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
        let book = self.info(json!({"type": "l2Book", "coin": coin})).await?;
        let side = |i: usize| -> Vec<Value> {
            book["levels"][i]
                .as_array()
                .map(|l| l.iter().take(depth).cloned().collect())
                .unwrap_or_default()
        };
        if asset.outcome {
            let best = |i: usize| {
                book["levels"][i][0]["px"]
                    .as_str()
                    .and_then(|p| p.parse::<Decimal>().ok())
            };
            let mid = match (best(0), best(1)) {
                (Some(b), Some(a)) => Some(((b + a) / Decimal::TWO).normalize().to_string()),
                _ => None,
            };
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
        let ctxs = self.info(json!({"type": "metaAndAssetCtxs"})).await?;
        let ctx = ctxs
            .get(1)
            .and_then(|c| c.get(asset.index))
            .cloned()
            .unwrap_or(Value::Null);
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
        // Spot USDC and outcome shares (`+enc` tokens, traded as `#enc`).
        let spot = self
            .info(json!({"type": "spotClearinghouseState", "user": self.address}))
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
        Ok(json!({
            "address": self.address,
            "server": self.cfg.url,
            "marginSummary": state["marginSummary"],
            "withdrawable": state["withdrawable"],
            "positions": positions,
            "spotBalances": spot,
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
        if asset.outcome {
            if reduce_only {
                return Err(format!(
                    "{coin} is an outcome side, held as spot shares: there is no position to \
                     reduce; sell the shares (side sell) without reduce_only"
                ));
            }
            if let Some(key) = ["trigger_px", "take_profit", "stop_loss"]
                .into_iter()
                .find(|k| given(k))
            {
                return Err(format!(
                    "{key} is not available on outcome sides (triggers and brackets are \
                     reduce-only, which spot shares cannot be); use limit or market orders"
                ));
            }
            if given("price") {
                outcomes::check_outcome_price("price", &decimal_arg(args, "price")?)?;
            }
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
        for (key, tpsl) in [("take_profit", "tp"), ("stop_loss", "sl")] {
            if given(key) {
                let leg_px = decimal_arg(args, key)?;
                let lp: Decimal = leg_px.parse().unwrap_or_default();
                // On the right side of the entry, or the leg fires at once.
                let wrong = match (tpsl, is_buy) {
                    ("tp", true) | ("sl", false) => lp <= px,
                    _ => lp >= px,
                };
                if wrong && trigger_px.is_none() {
                    let want = if (tpsl == "tp") == is_buy {
                        "above"
                    } else {
                        "below"
                    };
                    return Err(format!(
                        "{key} {leg_px} must be {want} the entry price {price} for a {} order",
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
        let outcome = outcomes::outcome_enc(&built.coin).is_some();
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
                    "{e} (outcome shares are bought with spot USDC and sold from your share \
                     balance; move USDC to spot with transfer_usdc, and see spotBalances in \
                     get_account)"
                )
            } else {
                e
            }
        })?;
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
            .info(json!({"type": "userFees", "user": self.address}))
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
        let both = self.info(json!({"type": "metaAndAssetCtxs"})).await?;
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
        Ok(json!({"sortedBy": sort, "markets": rows}))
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
            .admin_get(&format!("/accounts/{}/rules", self.address))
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
        let me = self.address.to_lowercase();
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
        let to_perp = match string_arg(args, "to")?.as_str() {
            "spot" => false,
            "perp" => true,
            other => return Err(format!("\"to\" must be spot or perp, not {other}")),
        };
        let nonce = self.nonce();
        let action = json!({
            "type": "usdClassTransfer",
            "signatureChainId": "0x66eee",
            "hyperliquidChain": "Testnet",
            "amount": amount,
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

    /// Session numbers from the account's fills: realized PnL, fees, volume, maker share, win
    /// rate of closing fills, and the current account value.
    async fn performance(&self) -> Result<Value, String> {
        let fills = self
            .info(json!({"type": "userFills", "user": self.address}))
            .await?;
        let state = self
            .info(json!({"type": "clearinghouseState", "user": self.address}))
            .await?;
        let d = |v: &Value| {
            v.as_str()
                .and_then(|s| s.parse::<Decimal>().ok())
                .unwrap_or_default()
        };
        let (mut pnl, mut fees, mut volume, mut maker_volume) =
            (Decimal::ZERO, Decimal::ZERO, Decimal::ZERO, Decimal::ZERO);
        let (mut wins, mut closes, mut n) = (0u64, 0u64, 0u64);
        for f in fills.as_array().into_iter().flatten() {
            n += 1;
            let closed = d(&f["closedPnl"]);
            pnl += closed;
            fees += d(&f["fee"]);
            let notional = d(&f["px"]) * d(&f["sz"]);
            volume += notional;
            if f["crossed"] == false {
                maker_volume += notional;
            }
            if f["dir"].as_str().is_some_and(|s| s.starts_with("Close")) {
                closes += 1;
                if closed > Decimal::ZERO {
                    wins += 1;
                }
            }
        }
        let unrealized: Decimal = state["assetPositions"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|p| d(&p["position"]["unrealizedPnl"]))
            .sum();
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
        Ok(json!({
            "fills": n,
            "realizedPnl": pnl.round_dp(4).normalize().to_string(),
            "fees": fees.round_dp(4).normalize().to_string(),
            "netRealized": (pnl - fees).round_dp(4).normalize().to_string(),
            "unrealizedPnl": unrealized.round_dp(4).normalize().to_string(),
            "volume": volume.round_dp(2).normalize().to_string(),
            "makerShare": share(maker_volume, volume),
            "winRate": share(Decimal::from(wins), Decimal::from(closes)),
            "closingFills": closes,
            "accountValue": state["marginSummary"]["accountValue"],
            "note": "fills the server keeps (latest 2000); for drawdown and queue-model share run `shadowbook report`",
        }))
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
                    .info(json!({"type": "orderStatus", "user": self.address, "oid": oid}))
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
        let mids = self.info(json!({"type": "allMids"})).await?;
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
        let mids = self.info(json!({"type": "allMids"})).await?;
        let mid: Decimal = mids[coin]
            .as_str()
            .and_then(|m| m.parse().ok())
            .ok_or_else(|| format!("no mid price for {coin}"))?;
        let factor = if is_buy {
            Decimal::ONE + slippage
        } else {
            Decimal::ONE - slippage
        };
        if asset.outcome {
            // Outcome prices are probabilities: inside (0, 1), 5 decimals at most.
            return Ok(outcomes::outcome_market_price(mid * factor).to_string());
        }
        Ok(market_price(mid * factor, asset.sz_decimals))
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
        if o.reduce_only || (outcomes::outcome_enc(&o.coin).is_some() && !o.is_buy) {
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
        if let Some(max) = limits.max_order_notional
            && notional > max
        {
            return blocked(format!(
                "order notional {} USDC is over max_order_notional {max}",
                notional.round_dp(2)
            ));
        }
        if let Some(max) = limits.max_position_notional {
            let szi = self.position(&o.coin).await.unwrap_or_default();
            let after = if o.is_buy { szi + o.size } else { szi - o.size };
            let value = after.abs() * o.px;
            if after.abs() > szi.abs() && value > max {
                return blocked(format!(
                    "the {} position would be {} USDC, over max_position_notional {max}",
                    o.coin,
                    value.round_dp(2)
                ));
            }
        }
        if let Some(max) = limits.max_open_orders {
            let open = self
                .info(json!({"type": "openOrders", "user": self.address}))
                .await?;
            let n = open.as_array().map_or(0, Vec::len) + 1 + o.legs.len();
            if n > max {
                return blocked(format!(
                    "{n} open orders would exceed max_open_orders {max}"
                ));
            }
        }
        Ok(())
    }

    async fn open_order(&self, oid: u64) -> Result<Value, String> {
        let orders = self
            .info(json!({"type": "frontendOpenOrders", "user": self.address}))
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
            .info(json!({"type": "frontendOpenOrders", "user": self.address}))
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
                .info(json!({"type": "spotClearinghouseState", "user": self.address}))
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
        let state = self
            .info(json!({"type": "clearinghouseState", "user": self.address}))
            .await?;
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
            "a": asset.index, "b": is_buy, "p": price, "s": size.to_string(), "r": !asset.outcome,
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
        let path = format!("/accounts/{}/queue", self.address);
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
            });
        }
        let meta = self.info(json!({"type": "meta"})).await?;
        let universe = meta["universe"].as_array().cloned().unwrap_or_default();
        universe
            .iter()
            .position(|a| a["name"] == coin)
            .map(|index| Asset {
                index,
                sz_decimals: universe[index]["szDecimals"].as_u64().unwrap_or(0) as u32,
                max_leverage: universe[index]["maxLeverage"].as_u64().unwrap_or(0),
                outcome: false,
            })
            .ok_or_else(|| {
                format!(
                    "{coin} is not a perpetual on this server (names are case-sensitive, e.g. \
                     BTC; outcome sides are #<n>, see list_outcomes)"
                )
            })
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

struct Asset {
    index: usize,
    sz_decimals: u32,
    max_leverage: u64,
    /// A HIP-4 outcome side (`#enc`): spot-like, whole shares, prices inside (0, 1).
    outcome: bool,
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

fn check(status: u16, value: &Value) -> Result<(), String> {
    if (200..300).contains(&status) {
        Ok(())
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
    let coin = json!({"type": "string", "description": "Perpetual name, e.g. BTC, ETH, SOL; or an outcome side #<n> from list_outcomes"});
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
            "description": "Funding the paper account paid or received over the last hours.",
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
            "description": "Every listed perpetual with mark, mid, funding, open interest, 24h volume and change, and max leverage, sorted.",
            "inputSchema": obj(json!({"sort_by": {"type": "string", "enum": ["volume", "funding", "open_interest"]}, "limit": {"type": "integer", "minimum": 1, "maximum": 300, "description": "Default 20"}}), &[]),
            "annotations": read_only,
        }),
        json!({
            "name": "get_performance",
            "description": "How the paper account is doing: realized and unrealized PnL, fees, volume, maker share, win rate of closing fills, account value.",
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
            "description": "Move paper USDC between the perp account and spot. Outcome shares and spot pairs are bought with spot USDC.",
            "inputSchema": obj(json!({"amount": dec("USDC to move"), "to": {"type": "string", "enum": ["spot", "perp"]}}), &["amount", "to"]),
            "annotations": writes,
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
