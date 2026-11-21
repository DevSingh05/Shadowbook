//! `POST /exchange`.
//!
//! The envelope is parsed with key order preserved, the signer is recovered from what was
//! actually sent, resolved to a paper account, checked against the nonce rules and then the
//! action is mapped to an engine command. Nothing is ever forwarded to Hyperliquid.

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use rust_decimal::Decimal;
use sb_engine as eng;
use sb_signing::{Signature, Source};
use sb_types::exchange::{
    ActionStatus, ExchangeResponse, Grouping, L1Action, ModifyOid, OrderTypeWire, OrderWire, Tif,
    Tpsl, UserSignedAction,
};
use sb_types::{Action, Num};
use serde_json::Value;

use crate::config::DefaultSource;
use crate::info::Reply;
use crate::runtime::RuntimeError;
use crate::state::{AGENT_DEFAULT_LIFETIME_MS, AgentInfo, AppState};

/// Every action type the typed parser knows. A malformed action of a known type is a 422; an
/// unknown type gets a readable `status: "err"`.
const KNOWN_L1_TYPES: &[&str] = &[
    "order",
    "cancel",
    "cancelByCloid",
    "modify",
    "batchModify",
    "scheduleCancel",
    "updateLeverage",
    "updateIsolatedMargin",
    "topUpIsolatedOnlyMargin",
    "noop",
    "twapOrder",
    "twapCancel",
    "trailingStop",
    "reserveRequestWeight",
    "setReferrer",
    "createSubAccount",
    "subAccountTransfer",
    "subAccountSpotTransfer",
    "vaultTransfer",
    "claimRewards",
    "evmUserModify",
    "spotUser",
];

/// True when two JSON values serialize to the same bytes, i.e. are equal including key order.
fn same_key_order(a: &Value, b: &Value) -> bool {
    serde_json::to_vec(a).ok() == serde_json::to_vec(b).ok()
}

fn err(message: impl Into<String>) -> Reply {
    Reply::json(&ExchangeResponse::error(message))
}

fn paper_mode(what: &str) -> Reply {
    err(format!(
        "{what} is not available on Shadowbook: this is a paper exchange, no funds exist to move. Fund paper accounts through the admin API (POST /shadowbook/accounts/<address>/fund)."
    ))
}

fn unsupported(what: &str) -> Reply {
    err(format!("{what} is not supported by Shadowbook yet."))
}

/// Answers one parsed `/exchange` body.
pub async fn handle(state: &AppState, body: Value) -> Reply {
    // 1. Envelope. Key order of the envelope is irrelevant; that of the action is not.
    let Some(obj) = body.as_object() else {
        return Reply::e422();
    };
    let Some(action) = obj.get("action").filter(|a| a.is_object()) else {
        return Reply::e422();
    };
    let Some(action_type) = action.get("type").and_then(Value::as_str) else {
        return Reply::e422();
    };
    let Some(nonce) = obj.get("nonce").and_then(Value::as_u64) else {
        return Reply::e422();
    };
    let Some(signature) = obj
        .get("signature")
        .and_then(|s| Signature::from_value(s).ok())
    else {
        return Reply::e422();
    };
    let Ok(vault) = sb_signing::parse_optional_address(obj.get("vaultAddress"), "vaultAddress")
    else {
        return Reply::e422();
    };
    let expires_after = match obj.get("expiresAfter") {
        None | Some(Value::Null) => None,
        Some(v) => match v.as_u64() {
            Some(t) => Some(t),
            None => return Reply::e422(),
        },
    };
    let typed = match serde_json::from_value::<Action>(action.clone()) {
        Ok(t) => t,
        Err(_) => {
            let known = KNOWN_L1_TYPES.contains(&action_type)
                || UserSignedAction::TYPES.contains(&action_type);
            return if known {
                Reply::e422()
            } else {
                err(format!(
                    "Unsupported action type \"{action_type}\": Shadowbook does not implement it."
                ))
            };
        }
    };

    // 2. Recover the signer. For L1 actions the chain is not in the request, so both sources
    // are tried, first over the action exactly as received and then over its canonical typed
    // encoding (for a client that hashed the canonical key order but posted another).
    let (candidates, default_candidate, tx_hash) = match &typed {
        Action::UserSigned(_) => match sb_signing::recover_user_signed_signer(action, &signature) {
            Ok(a) => (vec![a.to_string()], a.to_string(), None),
            Err(e) => return err(format!("Could not recover the signer: {e}")),
        },
        Action::L1(l1) => {
            let received = match sb_signing::recover_l1_candidates(
                action,
                nonce,
                vault.as_ref(),
                expires_after,
                &signature,
            ) {
                Ok(c) => c,
                Err(e) => return err(format!("Could not recover the signer: {e}")),
            };
            let tx_hash = format!(
                "0x{}",
                received
                    .action_hash
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect::<String>()
            );
            let source = match state.cfg.default_source {
                DefaultSource::Mainnet => Source::Mainnet,
                DefaultSource::Testnet => Source::Testnet,
            };
            let mut candidates = vec![received.mainnet.to_string(), received.testnet.to_string()];
            // `Value` equality ignores key order, which is exactly what matters here.
            if let Ok(canonical) = serde_json::to_value(l1)
                && !same_key_order(&canonical, action)
                && let Ok(c) = sb_signing::recover_l1_candidates(
                    &canonical,
                    nonce,
                    vault.as_ref(),
                    expires_after,
                    &signature,
                )
            {
                candidates.push(c.mainnet.to_string());
                candidates.push(c.testnet.to_string());
            }
            (candidates, received.get(source).to_string(), Some(tx_hash))
        }
    };

    // 3. Signer -> account: a known account or registered agent, else an address already seen
    // in a user-scoped /info request, else the configured default source.
    let lookup = candidates.clone();
    let known = match state
        .rt
        .view(move |e| {
            lookup
                .iter()
                .find_map(|c| e.resolve_signer(c).map(|a| (c.clone(), a.to_string())))
        })
        .await
    {
        Ok(k) => k,
        Err(e) => return err(format!("Shadowbook: {e}")),
    };
    let (signer, account) = match known {
        Some(pair) => pair,
        None => {
            let seen = {
                let reg = state.registry();
                candidates.iter().find(|c| reg.seen.contains(*c)).cloned()
            };
            let signer = seen.unwrap_or(default_candidate);
            if !state.cfg.auto_create {
                return err(format!("User or API Wallet {signer} does not exist."));
            }
            if let Err(e) = state
                .rt
                .execute(&signer, eng::Command::CreateAccount { balance: None })
                .await
            {
                return err(format!("Shadowbook: {e}"));
            }
            tracing::info!(account = %signer, "created paper account");
            (signer.clone(), signer)
        }
    };

    // 4. Nonce (per signer, against the wall clock the client's nonces come from), expiry, vault.
    let wall = state.wall_ms();
    if let Err(message) = state.registry().use_nonce(&signer, nonce, wall) {
        return err(message);
    }
    if let Some(t) = expires_after
        && t < wall
    {
        return err(format!(
            "Action expired: expiresAfter {t} is before the current time {wall}."
        ));
    }
    if let Some(v) = vault
        && v.to_string() != account
    {
        return err(format!(
            "Vault not registered: {v}. Shadowbook has no vaults or sub-accounts."
        ));
    }

    // 5. Execute.
    let exchange_offset = Offset {
        replay: state.market.is_replay(),
        wall,
    };
    match typed {
        Action::L1(l1) => l1_action(state, &account, l1, tx_hash, exchange_offset).await,
        Action::UserSigned(a) => user_signed(state, &signer, &account, a).await,
    }
}

#[derive(Clone, Copy)]
struct Offset {
    replay: bool,
    wall: u64,
}

async fn user_signed(
    state: &AppState,
    signer: &str,
    account: &str,
    action: UserSignedAction,
) -> Reply {
    if signer != account {
        return err(format!(
            "{} must be signed by the account's own wallet, not by an agent.",
            action.type_name()
        ));
    }
    match action {
        UserSignedAction::ApproveAgent(a) => {
            let Ok(agent) = sb_types::HexAddress::parse(&a.agent_address) else {
                return err("Invalid agent address.");
            };
            let agent = agent.as_str().to_string();
            if agent == account {
                return err("An account cannot be its own agent.");
            }
            let raw_name = a.agent_name.unwrap_or_default();
            let (name, valid_until) = match raw_name.split_once(" valid_until ") {
                Some((n, t)) => (n.to_string(), t.trim().parse::<u64>().ok()),
                None => (raw_name, None),
            };
            match state
                .rt
                .execute(
                    account,
                    eng::Command::RegisterAgent {
                        agent: agent.clone(),
                    },
                )
                .await
            {
                Ok(eng::CommandOutcome::Error(m)) => return err(m),
                Err(e) => return err(format!("Shadowbook: {e}")),
                Ok(_) => {}
            }
            let valid_until =
                valid_until.unwrap_or_else(|| state.wall_ms() + AGENT_DEFAULT_LIFETIME_MS);
            state.registry().agents.insert(
                agent,
                AgentInfo {
                    master: account.to_string(),
                    name,
                    valid_until,
                },
            );
            Reply::json(&ExchangeResponse::default_ok())
        }
        UserSignedAction::ApproveBuilderFee(a) => {
            let Ok(builder) = sb_types::HexAddress::parse(&a.builder) else {
                return err("Invalid builder address.");
            };
            // "0.01%" -> 1 basis point -> 10 tenths of a basis point.
            let Some(tenths) = a
                .max_fee_rate
                .trim()
                .strip_suffix('%')
                .and_then(|p| p.trim().parse::<Decimal>().ok())
                .map(|pct| pct * Decimal::from(1000))
                .filter(|t| !t.is_sign_negative() && t.fract().is_zero())
                .and_then(|t| u64::try_from(t.trunc()).ok())
            else {
                return err("Invalid max fee rate.");
            };
            state
                .registry()
                .builder_fees
                .insert(format!("{account}|{}", builder.as_str()), tenths);
            Reply::json(&ExchangeResponse::default_ok())
        }
        UserSignedAction::UsdClassTransfer(_) => paper_mode("usdClassTransfer"),
        UserSignedAction::UsdSend(_) => paper_mode("usdSend"),
        UserSignedAction::Withdraw3(_) => paper_mode("withdraw3"),
        UserSignedAction::SpotSend(_) => paper_mode("spotSend"),
        UserSignedAction::SendAsset(_) => paper_mode("sendAsset"),
    }
}

fn tif(t: Tif) -> eng::Tif {
    match t {
        Tif::Alo => eng::Tif::Alo,
        Tif::Ioc => eng::Tif::Ioc,
        Tif::Gtc => eng::Tif::Gtc,
    }
}

fn order_request(coin: String, o: &OrderWire) -> eng::OrderRequest {
    eng::OrderRequest {
        coin,
        side: if o.b {
            sb_core::Side::Bid
        } else {
            sb_core::Side::Ask
        },
        limit_px: o.p.value(),
        sz: o.s.value(),
        reduce_only: o.r,
        kind: match &o.t {
            OrderTypeWire::Limit { tif: t } => eng::OrderKind::Limit { tif: tif(*t) },
            OrderTypeWire::Trigger {
                is_market,
                trigger_px,
                tpsl,
            } => eng::OrderKind::Trigger {
                is_market: *is_market,
                trigger_px: trigger_px.value(),
                tpsl: match tpsl {
                    Tpsl::Tp => eng::Tpsl::Tp,
                    Tpsl::Sl => eng::Tpsl::Sl,
                },
            },
        },
        cloid: o.c.as_ref().map(|c| c.to_ascii_lowercase()),
    }
}

fn place_status(s: eng::PlaceStatus) -> ActionStatus {
    match s {
        eng::PlaceStatus::Resting { oid, cloid } => ActionStatus::Resting { oid, cloid },
        eng::PlaceStatus::Filled {
            oid,
            total_sz,
            avg_px,
            cloid,
        } => ActionStatus::Filled {
            total_sz: Num(total_sz.normalize()),
            avg_px: Num(avg_px.round_dp(8).normalize()),
            oid,
            cloid,
        },
        eng::PlaceStatus::Error { message, .. } => ActionStatus::Error(message),
    }
}

fn cancel_status(s: eng::CancelStatus) -> ActionStatus {
    match s {
        eng::CancelStatus::Success => ActionStatus::Success,
        eng::CancelStatus::Error(m) => ActionStatus::Error(m),
    }
}

/// Maps an engine outcome to the response of an order, cancel or batch-modify action.
fn respond(outcome: Result<eng::CommandOutcome, RuntimeError>) -> Reply {
    let response = match outcome {
        Err(e) => ExchangeResponse::error(format!("Shadowbook: {e}; the action was not applied.")),
        Ok(eng::CommandOutcome::Order(v) | eng::CommandOutcome::Modify(v)) => {
            ExchangeResponse::order(v.into_iter().map(place_status).collect())
        }
        Ok(eng::CommandOutcome::Cancel(v)) => {
            ExchangeResponse::cancel(v.into_iter().map(cancel_status).collect())
        }
        Ok(eng::CommandOutcome::Default) => ExchangeResponse::default_ok(),
        Ok(eng::CommandOutcome::Error(m)) => ExchangeResponse::error(m),
    };
    Reply::json(&response)
}

/// The coin name of each asset id, `None` for ids the engine has no metadata for.
async fn coins_of(state: &AppState, ids: Vec<u32>) -> Result<Vec<Option<String>>, RuntimeError> {
    state
        .rt
        .view(move |e| {
            ids.iter()
                .map(|id| e.asset_by_id(*id).map(|a| a.coin.clone()))
                .collect()
        })
        .await
}

/// A name the engine cannot know, so that an order in an unknown asset is rejected per order
/// with the engine's own message instead of failing the batch.
fn unknown_coin(id: u32) -> String {
    format!("unknown-asset-{id}")
}

/// Subscribes every coin on first use, waits for its first book to reach the engine and refuses
/// when the feed is down or the coin's data is stale.
async fn ensure_tradable(state: &AppState, coins: &BTreeSet<String>) -> Result<(), String> {
    for coin in coins {
        state.market.ensure_coin(coin).await.map_err(|e| {
            format!("Shadowbook: {e}; the order was not accepted rather than filled on old data.")
        })?;
        let deadline = Instant::now() + state.timeout();
        loop {
            let c = coin.clone();
            let has_book = state
                .rt
                .view(move |e| {
                    e.market(&c)
                        .is_some_and(|m| !m.bids.is_empty() || !m.asks.is_empty())
                })
                .await
                .map_err(|e| format!("Shadowbook: {e}"))?;
            if has_book {
                break;
            }
            if Instant::now() >= deadline {
                return Err(format!(
                    "Shadowbook: no live market data for {coin}: the first book has not reached the engine; the order was not accepted."
                ));
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }
    Ok(())
}

async fn l1_action(
    state: &AppState,
    account: &str,
    action: L1Action,
    tx_hash: Option<String>,
    offset: Offset,
) -> Reply {
    let timeout = state.timeout();
    match action {
        L1Action::Order(a) => {
            let ids: Vec<u32> = a.orders.iter().map(|o| o.a).collect();
            let names = match coins_of(state, ids).await {
                Ok(n) => n,
                Err(e) => return err(format!("Shadowbook: {e}")),
            };
            let known: BTreeSet<String> = names.iter().flatten().cloned().collect();
            if let Err(m) = ensure_tradable(state, &known).await {
                return err(m);
            }
            let builder = match a.builder {
                None => None,
                Some(b) => {
                    let address = b.b.to_ascii_lowercase();
                    if state.cfg.strict_builder
                        && state.registry().builder_fee(account, &address) < b.f
                    {
                        return err(eng::policy::ERR_BUILDER_FEE);
                    }
                    Some(eng::BuilderFee {
                        builder: address,
                        fee: u32::try_from(b.f).unwrap_or(u32::MAX),
                    })
                }
            };
            let orders = a
                .orders
                .iter()
                .zip(names)
                .map(|(o, name)| order_request(name.unwrap_or_else(|| unknown_coin(o.a)), o))
                .collect();
            let command = eng::Command::Order {
                orders,
                grouping: match a.grouping {
                    Grouping::Na => eng::Grouping::Na,
                    Grouping::NormalTpsl => eng::Grouping::NormalTpsl,
                    Grouping::PositionTpsl => eng::Grouping::PositionTpsl,
                },
                builder,
            };
            respond(state.rt.submit(account, command, tx_hash, timeout).await)
        }
        L1Action::Cancel(a) => {
            let ids: Vec<u32> = a.cancels.iter().map(|c| c.a).collect();
            let names = match coins_of(state, ids).await {
                Ok(n) => n,
                Err(e) => return err(format!("Shadowbook: {e}")),
            };
            let cancels: Vec<(String, u64)> = a
                .cancels
                .iter()
                .zip(names)
                .map(|(c, n)| (n.unwrap_or_else(|| unknown_coin(c.a)), c.o))
                .collect();
            // `f: true` is refused for trigger orders (`exchange.md` 11.2), per cancel.
            let fast_refused: Vec<bool> = if a.f {
                let (user, oids) = (
                    account.to_string(),
                    cancels.iter().map(|c| c.1).collect::<Vec<_>>(),
                );
                match state
                    .rt
                    .view(move |e| {
                        oids.iter()
                            .map(|o| {
                                e.order_status(&user, &eng::OrderRef::Oid(*o))
                                    .is_some_and(|o| o.trigger.is_some() && o.status.is_open())
                            })
                            .collect()
                    })
                    .await
                {
                    Ok(v) => v,
                    Err(e) => return err(format!("Shadowbook: {e}")),
                }
            } else {
                vec![false; cancels.len()]
            };
            let kept: Vec<(String, u64)> = cancels
                .iter()
                .zip(&fast_refused)
                .filter(|(_, refused)| !**refused)
                .map(|(c, _)| c.clone())
                .collect();
            if kept.is_empty() {
                let st = fast_refused
                    .iter()
                    .map(|_| ActionStatus::Error(eng::policy::ERR_FAST_CANCEL_TRIGGER.into()))
                    .collect();
                return Reply::json(&ExchangeResponse::cancel(st));
            }
            let command = eng::Command::Cancel { cancels: kept };
            match state.rt.submit(account, command, tx_hash, timeout).await {
                Ok(eng::CommandOutcome::Cancel(done)) => {
                    let mut done = done.into_iter();
                    let st = fast_refused
                        .iter()
                        .map(|refused| {
                            if *refused {
                                ActionStatus::Error(eng::policy::ERR_FAST_CANCEL_TRIGGER.into())
                            } else {
                                done.next().map(cancel_status).unwrap_or_else(|| {
                                    ActionStatus::Error("Shadowbook: missing cancel status".into())
                                })
                            }
                        })
                        .collect();
                    Reply::json(&ExchangeResponse::cancel(st))
                }
                other => respond(other),
            }
        }
        L1Action::CancelByCloid(a) => {
            let ids: Vec<u32> = a.cancels.iter().map(|c| c.asset).collect();
            let names = match coins_of(state, ids).await {
                Ok(n) => n,
                Err(e) => return err(format!("Shadowbook: {e}")),
            };
            let cancels = a
                .cancels
                .iter()
                .zip(names)
                .map(|(c, n)| {
                    (
                        n.unwrap_or_else(|| unknown_coin(c.asset)),
                        c.cloid.to_ascii_lowercase(),
                    )
                })
                .collect();
            let command = eng::Command::CancelByCloid { cancels };
            respond(state.rt.submit(account, command, tx_hash, timeout).await)
        }
        L1Action::Modify(m) => {
            let modifies = match modify_requests(state, std::slice::from_ref(&m)).await {
                Ok(v) => v,
                Err(m) => return err(m),
            };
            let Some(request) = modifies.into_iter().next() else {
                return Reply::e422();
            };
            let outcome = state
                .rt
                .submit(account, eng::Command::Modify(request), tx_hash, timeout)
                .await;
            // A single modify answers `default` on success and a whole-request error otherwise.
            match outcome {
                Ok(eng::CommandOutcome::Modify(v)) => match v.into_iter().next() {
                    Some(eng::PlaceStatus::Error { message, .. }) => err(message),
                    _ => Reply::json(&ExchangeResponse::default_ok()),
                },
                other => respond(other),
            }
        }
        L1Action::BatchModify(a) => {
            let modifies = match modify_requests(state, &a.modifies).await {
                Ok(v) => v,
                Err(m) => return err(m),
            };
            let command = eng::Command::BatchModify { modifies };
            respond(state.rt.submit(account, command, tx_hash, timeout).await)
        }
        L1Action::UpdateLeverage {
            asset,
            is_cross,
            leverage,
        } => {
            let coin = match coins_of(state, vec![asset]).await {
                Ok(mut n) => n.pop().flatten(),
                Err(e) => return err(format!("Shadowbook: {e}")),
            };
            let Some(coin) = coin else {
                return err(eng::policy::ERR_UNKNOWN_ASSET);
            };
            let command = eng::Command::UpdateLeverage {
                coin,
                is_cross,
                leverage,
            };
            respond(state.rt.submit(account, command, tx_hash, timeout).await)
        }
        L1Action::ScheduleCancel { time } => {
            // The client's time is wall-clock; in a replay exchange time is the recording's.
            let engine_now = if offset.replay {
                state.rt.view(|e| e.now()).await.unwrap_or(offset.wall)
            } else {
                offset.wall
            };
            let time = time.map(|t| {
                if engine_now >= offset.wall {
                    t.saturating_add(engine_now - offset.wall)
                } else {
                    t.saturating_sub(offset.wall - engine_now)
                }
            });
            let command = eng::Command::ScheduleCancel { time };
            respond(state.rt.submit(account, command, tx_hash, timeout).await)
        }
        L1Action::Noop => Reply::json(&ExchangeResponse::default_ok()),
        L1Action::SetReferrer { code } => {
            state.registry().referrers.insert(account.to_string(), code);
            Reply::json(&ExchangeResponse::default_ok())
        }
        L1Action::UpdateIsolatedMargin { asset, ntli, .. } => {
            let coin = match coins_of(state, vec![asset]).await {
                Ok(mut n) => n.pop().flatten(),
                Err(e) => return err(format!("Shadowbook: {e}")),
            };
            let Some(coin) = coin else {
                return err(eng::policy::ERR_UNKNOWN_ASSET);
            };
            // `ntli` is USD x 1e6 (`exchange.md` 11.8).
            let amount = Decimal::from(ntli) / Decimal::from(1_000_000);
            let command = eng::Command::UpdateIsolatedMargin { coin, amount };
            respond(state.rt.submit(account, command, tx_hash, timeout).await)
        }
        L1Action::TopUpIsolatedOnlyMargin { .. } => err(eng::policy::ERR_TOP_UP_UNSUPPORTED),
        L1Action::TwapOrder { .. } | L1Action::TwapCancel { .. } => unsupported("TWAP"),
        L1Action::TrailingStop { .. } => unsupported("Trailing stop"),
        L1Action::ReserveRequestWeight { .. } => unsupported("reserveRequestWeight"),
        L1Action::ClaimRewards => unsupported("claimRewards"),
        L1Action::EvmUserModify { .. } => unsupported("evmUserModify"),
        L1Action::CreateSubAccount { .. } => unsupported("Sub-accounts"),
        L1Action::SubAccountTransfer { .. } => paper_mode("subAccountTransfer"),
        L1Action::SubAccountSpotTransfer { .. } => paper_mode("subAccountSpotTransfer"),
        L1Action::VaultTransfer { .. } => paper_mode("vaultTransfer"),
        L1Action::SpotUser { .. } => paper_mode("spotUser classTransfer"),
    }
}

async fn modify_requests(
    state: &AppState,
    modifies: &[sb_types::exchange::ModifyWire],
) -> Result<Vec<eng::ModifyRequest>, String> {
    let ids: Vec<u32> = modifies.iter().map(|m| m.order.a).collect();
    let names = coins_of(state, ids)
        .await
        .map_err(|e| format!("Shadowbook: {e}"))?;
    let known: BTreeSet<String> = names.iter().flatten().cloned().collect();
    ensure_tradable(state, &known).await?;
    Ok(modifies
        .iter()
        .zip(names)
        .map(|(m, name)| eng::ModifyRequest {
            target: match &m.oid {
                ModifyOid::Oid(o) => eng::OrderRef::Oid(*o),
                ModifyOid::Cloid(c) => eng::OrderRef::Cloid(c.to_ascii_lowercase()),
            },
            order: order_request(name.unwrap_or_else(|| unknown_coin(m.order.a)), &m.order),
        })
        .collect())
}
