//! `POST /exchange`.
//!
//! The envelope is parsed with key order preserved, the signer is recovered from what was
//! actually sent, resolved to a paper account, checked against the nonce rules and then the
//! action is mapped to an engine command. Nothing is ever forwarded to Hyperliquid.

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use rust_decimal::Decimal;
use sb_engine as eng;
use sb_signing::{Signature, SigningError, Source};
use sb_types::exchange::{
    ActionStatus, ExchangeResponse, Grouping, L1Action, ModifyOid, OrderTypeWire, OrderWire,
    Retracement, Tif, Tpsl, UserSignedAction,
};
use sb_types::{Action, Num};
use serde_json::{Value, json};

use crate::config::DefaultSource;
use crate::info::Reply;
use crate::runtime::RuntimeError;
use crate::state::{AGENT_DEFAULT_LIFETIME_MS, AgentInfo, AppState};

pub(crate) mod multisig;

fn err(message: impl Into<String>) -> Reply {
    Reply::json(&ExchangeResponse::error(message))
}

fn paper_mode(what: &str) -> Reply {
    err(format!(
        "{what} is not available on Shadowbook: this is a paper exchange, no funds exist to move. Fund paper accounts through the admin API (POST /shadowbook/accounts/<address>/fund)."
    ))
}

/// `registerReferrer`: a code for an account that traded $10,000, one per account and owner
/// (`exchange.md` 11.13; the node's texts).
async fn register_referrer(state: &AppState, account: &str, code: String) -> Reply {
    if code.is_empty() {
        return Reply::e422();
    }
    if code.chars().count() > eng::policy::REFERRAL_CODE_MAX_CHARS {
        return err(eng::policy::ERR_REFERRAL_CODE_LONG);
    }
    let user = account.to_string();
    let vlm = state
        .rt
        .view(move |e| e.account(&user).map_or(Decimal::ZERO, |a| a.cum_vlm))
        .await
        .unwrap_or_default();
    if vlm < eng::policy::REFERRAL_CODE_VOLUME {
        return err(eng::policy::ERR_REFERRAL_VOLUME);
    }
    let mut reg = state.registry();
    if reg.referral_codes.values().any(|owner| owner == account) {
        return err(eng::policy::ERR_REFERRAL_CODE_OWNED);
    }
    if reg.referral_codes.contains_key(&code) {
        return err(eng::policy::ERR_REFERRAL_CODE_TAKEN);
    }
    reg.referral_codes.insert(code, account.to_string());
    Reply::json(&ExchangeResponse::default_ok())
}

fn unsupported(what: &str) -> Reply {
    err(format!("{what} is not supported by Shadowbook yet."))
}

/// The wording Hyperliquid uses for a signature it cannot recover an address from, for example
/// `v: 29` (testnet capture 38).
const ERR_UNRECOVERABLE: &str = "Unable to recover signer.";

/// The address an `approveAgent` names to deregister an agent.
const ZERO_ADDRESS: &str = "0x0000000000000000000000000000000000000000";

/// A user-signed action whose `hyperliquidChain` is not the mirror's network (testnet capture
/// 30; the mirror image on mainnet is presumed to use the same text, UNVERIFIED).
const ERR_WRONG_CHAIN: &str = "Mainnet and testnet require different signature.";

/// A user-signed action sent with a `vaultAddress` (a sub-account or vault): verbatim from
/// mainnet and testnet replies quoted in ccxt issue 27010 and nautilus_trader issue 3762.
const ERR_VAULT_MAY_NOT: &str = "Vault may not perform this action.";

/// Answers one parsed `/exchange` body.
///
/// The order of checks is Hyperliquid's (`docs/compat/testnet-rejections.md`): the whole body
/// deserializes or it is a 422, then the signer is recovered, then it must exist, and only then
/// come the nonce, expiry, vault and the action itself.
pub async fn handle(state: &AppState, body: Value) -> Reply {
    // 1. Envelope and action types. Any wire-type error, including an unknown action type, is
    //    the 422 class (testnet captures 07, 25, 26, 31-33, 36, 39).
    let Some(obj) = body.as_object() else {
        return Reply::e422();
    };
    let Some(action) = obj.get("action").filter(|a| a.is_object()) else {
        return Reply::e422();
    };
    let Some(nonce) = obj.get("nonce").and_then(Value::as_u64) else {
        return Reply::e422();
    };
    let Some(raw_signature) = obj.get("signature") else {
        return Reply::e422();
    };
    // A `v` that is a well-formed integer but not 0, 1, 27 or 28 deserializes; it only fails at
    // recovery (testnet capture 38). Every other malformed signature is a 422.
    let signature = match Signature::from_value(raw_signature) {
        Ok(s) => Some(s),
        Err(SigningError::InvalidRecoveryId(_))
            if raw_signature.get("v").and_then(Value::as_u64).is_some() =>
        {
            None
        }
        Err(_) => return Reply::e422(),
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
    let expected_chain = match state.cfg.default_source {
        DefaultSource::Mainnet => "Mainnet",
        DefaultSource::Testnet => "Testnet",
    };
    match action.get("type").and_then(Value::as_str) {
        Some("multiSig") => {
            return multisig::handle(state, action, signature, nonce, vault, expires_after).await;
        }
        Some("convertToMultiSigUser") => {
            return multisig::convert(state, action, signature, nonce, expected_chain).await;
        }
        // Mainnet actions Shadowbook does not model: a plain answer instead of the 422 an
        // unknown type gets, so a bot logs what is missing (types from the TypeScript SDK).
        Some(
            ty @ ("tokenDelegate"
            | "cDeposit"
            | "cWithdraw"
            | "linkStakingUser"
            | "stakingLinkDisableTradingUser"),
        ) => {
            return unsupported(&format!("Staking ({ty})"));
        }
        Some("borrowLend") => return unsupported("Borrow and lend (borrowLend)"),
        Some("userPortfolioMargin") => return unsupported("Portfolio margin"),
        Some(ty @ ("userDexAbstraction" | "agentEnableDexAbstraction")) => {
            return unsupported(&format!("Dex abstraction ({ty})"));
        }
        Some(
            ty @ ("perpDeploy"
            | "spotDeploy"
            | "activateOutcomeDeployer"
            | "finalizeEvmContract"
            | "sendToEvmWithData"
            | "cSignerAction"
            | "cValidatorAction"
            | "validatorL1Stream"
            | "gossipPriorityBid"
            | "hip3LiquidatorTransfer"
            | "authorizeAqav2Role"),
        ) => {
            return unsupported(ty);
        }
        _ => {}
    }
    let Ok(typed) = serde_json::from_value::<Action>(action.clone()) else {
        return Reply::e422();
    };
    let source = match state.cfg.default_source {
        DefaultSource::Mainnet => Source::Mainnet,
        DefaultSource::Testnet => Source::Testnet,
    };
    // A user-signed action names its network. The mirror's network is the one its clients sign
    // for, which `default_source` already states (an SDK pointed at Shadowbook signs as testnet).
    if let Action::UserSigned(a) = &typed {
        let expected = match source {
            Source::Mainnet => "Mainnet",
            Source::Testnet => "Testnet",
        };
        match a.hyperliquid_chain() {
            c if c == expected => {}
            "Mainnet" | "Testnet" => return err(ERR_WRONG_CHAIN),
            _ => return Reply::e422(),
        }
    }
    let Some(signature) = signature else {
        return err(ERR_UNRECOVERABLE);
    };

    // 2. Recover the signer. For L1 actions the chain is not in the request, so both sources are
    //    tried. Like Hyperliquid, the hash covers the action as the server parsed it, not the
    //    received text (`L1Action::canonical`): a client that signed `"50000.0"` or left out
    //    `grouping` recovers to a different address (testnet captures 21 and 34).
    let (candidates, default_candidate, tx_hash) = match &typed {
        Action::UserSigned(_) => match sb_signing::recover_user_signed_signer(action, &signature) {
            Ok(a) => (vec![a.to_string()], a.to_string(), None),
            Err(SigningError::RecoveryFailed) => return err(ERR_UNRECOVERABLE),
            Err(e) => return err(format!("Could not recover the signer: {e}")),
        },
        Action::L1(l1) => {
            let Ok(canonical) = serde_json::to_value(l1.canonical()) else {
                return Reply::e422();
            };
            let c = match sb_signing::recover_l1_candidates(
                &canonical,
                nonce,
                vault.as_ref(),
                expires_after,
                &signature,
            ) {
                Ok(c) => c,
                Err(SigningError::RecoveryFailed) => return err(ERR_UNRECOVERABLE),
                Err(e) => return err(format!("Could not recover the signer: {e}")),
            };
            let tx_hash = format!(
                "0x{}",
                c.action_hash
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect::<String>()
            );
            (
                vec![c.mainnet.to_string(), c.testnet.to_string()],
                c.get(source).to_string(),
                Some(tx_hash),
            )
        }
    };

    // 3. Signer -> account (ARCHITECTURE, Signer resolution).
    // The strategy driver signs with recording-time nonces.
    let wall = if state.cfg.strategy_clock() {
        match state.rt.view(eng::Engine::now).await {
            Ok(t) => t,
            Err(e) => return err(format!("Shadowbook: {e}")),
        }
    } else {
        state.wall_ms()
    };
    let needs_no_account = matches!(
        typed,
        Action::L1(L1Action::SetReferrer { .. } | L1Action::Noop)
    );
    // A signer that is already known resolves without the lock. Anything else (a move, a new
    // account, a pending signer) is decided under `signup` and re-checked there, because a
    // concurrent first action of the same wallet may have opened its account meanwhile.
    let mut signup = None;
    if !known_signer(state, &candidates, wall).await {
        signup = Some(
            state
                .signup
                .lock(candidates.iter().map(String::as_str))
                .await,
        );
    }
    let resolved = match resolve(state, &candidates, &default_candidate, wall).await {
        Ok(r) => r,
        Err(m) => return err(m),
    };
    let (signer, account) = match resolved {
        Resolved::Known { signer, account } => {
            drop(signup.take());
            (signer, account)
        }
        Resolved::Retired(agent) => {
            return err(format!("User or API Wallet {agent} does not exist."));
        }
        Resolved::Unknown { signer, guessed } => {
            if !state.cfg.auto_create {
                // Hyperliquid words this differently for the two signing schemes (testnet
                // captures 01 and 27/28).
                return err(match typed {
                    Action::UserSigned(_) => {
                        format!("Must deposit before performing actions. User: {signer}")
                    }
                    Action::L1(_) => format!("User or API Wallet {signer} does not exist."),
                });
            }
            if guessed && needs_no_account {
                // Neither candidate is known and the action changes nothing the engine holds:
                // remember both candidates, fund nobody, and let a read or a later action pick
                // the real one (issue #37).
                return pending_action(
                    state,
                    &typed,
                    &candidates,
                    nonce,
                    expires_after,
                    vault,
                    wall,
                );
            }
            if let Err(e) = state
                .rt
                .execute(&signer, eng::Command::CreateAccount { balance: None })
                .await
            {
                return err(format!("Shadowbook: {e}"));
            }
            {
                let mut reg = state.registry();
                reg.bind(&signer);
                if guessed && let Some(other) = candidates.iter().find(|c| **c != signer) {
                    reg.provisional.insert(signer.clone(), other.clone());
                }
            }
            tracing::info!(account = %signer, provisional = guessed, "created paper account");
            (signer.clone(), signer)
        }
    };
    // An account opened on a guessed candidate keeps the lock until this action is done: a
    // concurrent action that finds the real signer moves the account, and must not do so while
    // this action still trades on the old address.

    // 4. Nonce (per signer, against the wall clock the client's nonces come from), expiry, vault.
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
    // A `vaultAddress` naming a sub-account of the resolved master acts on the sub-account
    // ("Subaccounts and vaults do not have private keys", exchange endpoint docs). Only an L1
    // action signs `vaultAddress`; a user-signed action keeps acting for the signer.
    // A paper vault's leader (or its agents) trades the vault the same way.
    let account = match vault.map(|v| v.to_string()) {
        Some(v) if v != account => {
            let sub = v.clone();
            let master = state
                .rt
                .view(move |e| {
                    e.sub_account_master(&sub)
                        .map(str::to_string)
                        .or_else(|| e.vault(&sub).map(|x| x.leader.clone()))
                })
                .await
                .ok()
                .flatten();
            if master.as_deref() != Some(account.as_str()) {
                return err(format!(
                    "Vault not registered: {v}. It must be one of the signer's own sub-accounts or a vault it leads."
                ));
            }
            match typed {
                Action::L1(_) => v,
                // A user-signed action acts for `vaultAddress` when it is sent, and a sub-account
                // or vault cannot sign one: mainnet refuses `usdClassTransfer` for a sub-account
                // (ccxt issue 27010) and `approveBuilderFee` for a vault (nautilus_trader issue
                // 3762) with this text. The Python SDK leaves `vaultAddress` out of both.
                Action::UserSigned(_) => return err(ERR_VAULT_MAY_NOT),
            }
        }
        _ => account,
    };

    // A multi-sig user acts only through `multiSig`.
    if multisig::is_multi_sig(state, &account) {
        return err(format!(
            "Shadowbook: {account} is a multi-sig user; its actions must be sent with multiSig."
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

/// Who an exchange action is from.
enum Resolved {
    /// A live agent (acting for its master) or an existing account.
    Known { signer: String, account: String },
    /// A candidate is an agent that expired or was deregistered, and no candidate is an account.
    Retired(String),
    /// No account yet. `guessed` is true when neither candidate was known in any way and
    /// `signer` is only the configured default source's candidate.
    Unknown { signer: String, guessed: bool },
}

/// True when a candidate is a live registered agent or already holds an account: [`resolve`]
/// then only reads and needs no `signup` lock.
async fn known_signer(state: &AppState, candidates: &[String], wall: u64) -> bool {
    let lookup = candidates.to_vec();
    let accounts: Vec<bool> = state
        .rt
        .view(move |e| lookup.iter().map(|c| e.has_account(c)).collect())
        .await
        .unwrap_or_default();
    let reg = state.registry();
    candidates
        .iter()
        .zip(accounts.iter().chain(std::iter::repeat(&false)))
        .any(|(c, has)| *has || matches!(reg.agent_master(c, wall), Ok(Some(_))))
}

/// Picks the signer among the recovered candidates, in order: a live registered agent or an
/// existing account; an address a user-scoped read named; a candidate an earlier action from
/// an unknown signer also recovered to (the wrong candidate is a different random address for
/// every signature, so a repeat is the real one); the default source's candidate. A provisional
/// account opened on the wrong candidate is moved to the real one here.
async fn resolve(
    state: &AppState,
    candidates: &[String],
    default_candidate: &str,
    wall: u64,
) -> Result<Resolved, String> {
    let lookup = candidates.to_vec();
    let accounts: Vec<bool> = state
        .rt
        .view(move |e| lookup.iter().map(|c| e.has_account(c)).collect())
        .await
        .map_err(|e| format!("Shadowbook: {e}"))?;
    let mut retired = None;
    let mut known = None;
    {
        let reg = state.registry();
        for (c, has_account) in candidates.iter().zip(&accounts) {
            match reg.agent_master(c, wall) {
                Ok(Some(master)) => {
                    known = Some((c.clone(), master.to_string()));
                    break;
                }
                Err(()) if !has_account => {
                    retired.get_or_insert_with(|| c.clone());
                }
                _ if *has_account => {
                    known = Some((c.clone(), c.clone()));
                    break;
                }
                _ => {}
            }
        }
    }
    if let Some((signer, account)) = known {
        if signer == account {
            // A second signature recovering to an account confirms it.
            let binding = state.registry().bind(&signer);
            if let crate::state::Binding::Move { from } = binding {
                tracing::warn!(%from, to = %signer, "both candidates hold accounts; not moving");
            }
        }
        return Ok(Resolved::Known { signer, account });
    }
    if let Some(agent) = retired {
        return Ok(Resolved::Retired(agent));
    }
    let (seen, repeated) = {
        let reg = state.registry();
        (
            candidates.iter().find(|c| reg.seen.contains(*c)).cloned(),
            candidates
                .iter()
                .find(|c| reg.is_unbound_candidate(c))
                .cloned(),
        )
    };
    if let Some(signer) = repeated {
        let binding = state.registry().bind(&signer);
        if let crate::state::Binding::Move { from } = binding
            && state.move_account(&from, &signer).await
        {
            return Ok(Resolved::Known {
                account: signer.clone(),
                signer,
            });
        }
        return Ok(Resolved::Unknown {
            signer,
            guessed: false,
        });
    }
    if let Some(signer) = seen {
        return Ok(Resolved::Unknown {
            signer,
            guessed: false,
        });
    }
    Ok(Resolved::Unknown {
        signer: default_candidate.to_string(),
        guessed: candidates.len() > 1,
    })
}

/// Answers an action that needs no account from a signer neither of whose candidates is known:
/// the nonce is recorded for both candidates and the effect is kept with the pending signer.
fn pending_action(
    state: &AppState,
    typed: &Action,
    candidates: &[String],
    nonce: u64,
    expires_after: Option<u64>,
    vault: Option<sb_signing::Address>,
    wall: u64,
) -> Reply {
    {
        let mut reg = state.registry();
        for c in candidates {
            if let Err(message) = reg.use_nonce(c, nonce, wall) {
                return err(message);
            }
        }
    }
    if let Some(t) = expires_after
        && t < wall
    {
        return err(format!(
            "Action expired: expiresAfter {t} is before the current time {wall}."
        ));
    }
    if let Some(v) = vault {
        return err(format!(
            "Vault not registered: {v}. It must be one of the signer's own sub-accounts or a vault it leads."
        ));
    }
    let referrer = match typed {
        Action::L1(L1Action::SetReferrer { code }) => Some(code.clone()),
        _ => None,
    };
    state.registry().add_pending(candidates, referrer);
    tracing::info!(
        ?candidates,
        "unknown signer kept pending; no account created"
    );
    Reply::json(&ExchangeResponse::default_ok())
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
                return err(eng::policy::ERR_AGENT_IS_USER);
            }
            let raw_name = a.agent_name.unwrap_or_default();
            let (name, valid_until) = match raw_name.split_once(" valid_until ") {
                Some((n, t)) => (n.to_string(), t.trim().parse::<u64>().ok()),
                None => (raw_name, None),
            };
            if name.chars().count() > eng::policy::AGENT_NAME_MAX_CHARS {
                return err(eng::policy::ERR_AGENT_NAME);
            }
            if agent == ZERO_ADDRESS {
                // Approving the zero address deregisters the agent of that name (the unnamed one
                // for an empty name). What the Hyperliquid UI sends to remove an API wallet;
                // the exact semantics on mainnet are UNVERIFIED.
                let mut reg = state.registry();
                let target = reg
                    .agents
                    .iter()
                    .find(|(_, i)| i.master == account && i.name == name)
                    .map(|(a, _)| a.clone());
                if let Some(t) = target {
                    reg.remove_agent(&t);
                    tracing::info!(agent = %t, master = %account, "agent deregistered");
                }
                return Reply::json(&ExchangeResponse::default_ok());
            }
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
            let replaced = state.registry().approve_agent(
                &agent,
                AgentInfo {
                    master: account.to_string(),
                    name,
                    valid_until,
                },
            );
            if !replaced.is_empty() {
                tracing::info!(?replaced, master = %account, "agents replaced");
            }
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
            // At most the spot cap (1%), the larger of the two venue caps.
            if tenths > u64::from(eng::policy::MAX_BUILDER_FEE_SPOT) {
                return err(eng::policy::ERR_BUILDER_FEE_TOO_HIGH);
            }
            let key = format!("{account}|{}", builder.as_str());
            let mut reg = state.registry();
            if tenths == 0 {
                reg.builder_fees.remove(&key);
                return Reply::json(&ExchangeResponse::default_ok());
            }
            let prefix = format!("{account}|");
            let active = reg
                .builder_fees
                .iter()
                .filter(|(k, v)| k.starts_with(&prefix) && **v > 0)
                .count();
            if !reg.builder_fees.contains_key(&key) && active >= eng::policy::MAX_BUILDER_APPROVALS
            {
                return err(eng::policy::ERR_TOO_MANY_BUILDERS);
            }
            reg.builder_fees.insert(key, tenths);
            Reply::json(&ExchangeResponse::default_ok())
        }
        UserSignedAction::UsdClassTransfer(a) => {
            // For a sub-account the master appends ` subaccount:0x…` to `amount`
            // (`exchange.md` 11.9) and the transfer happens inside the sub-account.
            let (amount, target) = match a.amount.split_once(" subaccount:") {
                Some((amount, sub)) => {
                    let sub = sb_types::HexAddress::parse(sub.trim())
                        .map(|s| s.as_str().to_string())
                        .unwrap_or_default();
                    let probe = sub.clone();
                    let master = state
                        .rt
                        .view(move |e| e.sub_account_master(&probe).map(str::to_string))
                        .await
                        .ok()
                        .flatten();
                    if master.as_deref() != Some(account) {
                        return err(eng::policy::err_sub_account_not_registered(&sub, account));
                    }
                    (amount, sub)
                }
                None => (a.amount.as_str(), account.to_string()),
            };
            let Some(amount) =
                parse_amount(amount).and_then(|x| fit_precision(x, PERP_USD_DECIMALS))
            else {
                return err(eng::policy::ERR_INVALID_AMOUNT);
            };
            class_transfer(state, &target, amount, a.to_perp).await
        }
        UserSignedAction::UsdSend(_) => paper_mode("usdSend"),
        UserSignedAction::Withdraw3(_) => paper_mode("withdraw3"),
        UserSignedAction::SpotSend(_) => paper_mode("spotSend"),
        UserSignedAction::SendAsset(a) => send_asset(state, account, &a).await,
        UserSignedAction::UserSetAbstraction(a) => {
            // Wording of these two refusals is Shadowbook's own (mainnet's is unknown).
            let user = sb_types::HexAddress::parse(&a.user).map(|u| u.as_str().to_string());
            if user.as_deref() != Ok(account) {
                return paper_mode("userSetAbstraction for another user or a sub-account");
            }
            set_abstraction(state, account, &a.abstraction).await
        }
    }
}

/// Switches `account`'s abstraction mode, named as `userSetAbstraction` names it or by
/// `agentSetAbstraction`'s letter.
async fn set_abstraction(state: &AppState, account: &str, mode: &str) -> Reply {
    let mode = match mode {
        "unifiedAccount" | "u" => eng::Abstraction::Unified,
        "disabled" | "i" => eng::Abstraction::Disabled,
        "portfolioMargin" | "p" => return unsupported("Portfolio margin"),
        _ => return err("Invalid abstraction."),
    };
    match state
        .rt
        .execute(account, eng::Command::SetAbstraction { mode })
        .await
    {
        Ok(eng::CommandOutcome::Error(m)) => err(m),
        Ok(_) => Reply::json(&ExchangeResponse::default_ok()),
        Err(e) => err(format!("Shadowbook: {e}")),
    }
}

/// A transfer amount as the client printed it (`"100.0"`): a plain positive decimal.
fn parse_amount(s: &str) -> Option<Decimal> {
    s.trim()
        .parse::<Decimal>()
        .ok()
        .filter(|d| *d > Decimal::ZERO)
}

/// Perp balances are 6-decimal fixed point on mainnet.
const PERP_USD_DECIMALS: u32 = 6;
/// Spot balances keep at most this many decimals, fewer when the token's `weiDecimals` is lower.
const SPOT_MAX_DECIMALS: u32 = 8;

/// Truncates a transfer amount to the digits both sides can hold, so no view ever shows a
/// balance mainnet could not have (issue #46). `None` when nothing is left. Unverified: mainnet
/// may reject such an amount instead of truncating it (needs a signed testnet capture, #29);
/// truncation was picked because it never creates money and keeps perp + spot adding up.
fn fit_precision(amount: Decimal, decimals: u32) -> Option<Decimal> {
    let t = amount.trunc_with_scale(decimals).normalize();
    (t > Decimal::ZERO).then_some(t)
}

/// USDC of the first perp dex: what `usdClassTransfer` and the legacy `spotUser` move.
fn usdc() -> eng::TokenRef {
    eng::TokenRef {
        name: "USDC".into(),
        index: 0,
    }
}

/// A `sendAsset` naming a dex that does not exist. Wording is Shadowbook's own.
const ERR_UNKNOWN_DEX: &str = "Invalid dex.";
/// A `sendAsset` moving a token that is not the collateral of a perp dex it names, or a token
/// missing from `spotMeta`. Wording is Shadowbook's own.
const ERR_TOKEN_NOT_COLLATERAL: &str = "Invalid token for this dex.";

async fn transfer(
    state: &AppState,
    account: &str,
    from: eng::Pool,
    to: eng::Pool,
    token: eng::TokenRef,
    amount: Decimal,
) -> Reply {
    let command = eng::Command::Transfer {
        from,
        to,
        token,
        amount,
    };
    match state.rt.execute(account, command).await {
        Ok(eng::CommandOutcome::Error(m)) => err(m),
        Ok(_) => Reply::json(&ExchangeResponse::default_ok()),
        Err(e) => err(format!("Shadowbook: {e}")),
    }
}

/// `usdClassTransfer` / `spotUser`: USDC between the first perp dex and spot (`toPerp: true` =
/// spot to perp).
async fn class_transfer(state: &AppState, account: &str, amount: Decimal, to_perp: bool) -> Reply {
    let (from, to) = if to_perp {
        (eng::Pool::Spot, eng::Pool::Perp(String::new()))
    } else {
        (eng::Pool::Perp(String::new()), eng::Pool::Spot)
    };
    transfer(state, account, from, to, usdc(), amount).await
}

/// A spot token named `NAME:0x…` (or just `NAME`) and its `weiDecimals`, from `spotMeta`.
/// USDC is index 0 and needs no lookup.
async fn spot_token(state: &AppState, token: &str) -> Option<(eng::TokenRef, u32)> {
    let name = token.split(':').next().unwrap_or_default().to_string();
    if name == "USDC" {
        return Some((usdc(), SPOT_MAX_DECIMALS));
    }
    let request = serde_json::json!({"type": "spotMeta"});
    let up = state
        .market
        .upstream(&request, Duration::from_secs(300))
        .await;
    serde_json::from_slice::<sb_types::info::SpotMeta>(&up.body)
        .ok()
        .and_then(|m| {
            m.tokens.iter().find(|t| t.name == name).map(|t| {
                (
                    eng::TokenRef {
                        name: name.clone(),
                        index: t.index,
                    },
                    t.wei_decimals,
                )
            })
        })
}

/// `createSubAccount`: derive the next address of `master`, open it, and answer it in
/// `{"type":"createSubAccount","data":"0x…"}` (shape of the `nktkas/hyperliquid` SDK's
/// `CreateSubAccountResponse`; the official docs do not document it).
async fn create_sub_account(state: &AppState, master: &str, name: String) -> Reply {
    let _creating = state.sub_account_create.lock().await;
    let owner = master.to_string();
    let index = match state
        .rt
        .view(move |e| e.sub_accounts_of(&owner).len() as u64)
        .await
    {
        Ok(n) => n,
        Err(e) => return err(format!("Shadowbook: {e}")),
    };
    let Some(sub) = sub_account_address(master, index) else {
        return err("Shadowbook: invalid master address.");
    };
    let command = eng::Command::CreateSubAccount {
        sub: sub.clone(),
        name,
    };
    match state.rt.execute(master, command).await {
        Ok(eng::CommandOutcome::Error(m)) => err(m),
        Ok(_) => {
            tracing::info!(%master, %sub, "created sub-account");
            Reply::json(&json!({
                "status": "ok",
                "response": {"type": "createSubAccount", "data": sub},
            }))
        }
        Err(e) => err(format!("Shadowbook: {e}")),
    }
}

/// Shadowbook's own sub-account address scheme (Hyperliquid's derivation is not public): the last
/// 20 bytes of `keccak256("shadowbook:subAccount" ‖ master (20 bytes) ‖ index (u64 big-endian))`,
/// `index` counting the master's sub-accounts from 0. Deterministic, so the same master gets the
/// same addresses on every run and replay.
pub fn sub_account_address(master: &str, index: u64) -> Option<String> {
    let master: sb_signing::Address = master.parse().ok()?;
    let mut preimage = b"shadowbook:subAccount".to_vec();
    preimage.extend_from_slice(master.as_bytes());
    preimage.extend_from_slice(&index.to_be_bytes());
    let hash = sb_signing::keccak256(&preimage);
    let mut bytes = [0u8; 20];
    bytes.copy_from_slice(&hash[12..]);
    Some(sb_signing::Address::from_bytes(bytes).to_string())
}

/// USD x 1e6 to USD.
fn micro_usd(usd: u64) -> Decimal {
    Decimal::from(usd) / Decimal::from(1_000_000)
}

/// A checksummed or lowercase address in the engine's lowercase form.
fn lower_address(a: &str) -> String {
    match sb_types::HexAddress::parse(a) {
        Ok(h) => h.as_str().to_string(),
        Err(_) => a.to_ascii_lowercase(),
    }
}

/// `createVault`: derive the vault's address, open it with the leader's `initialUsd`, and
/// answer `{"type":"createVault","data":"0x…"}` (the `nktkas/hyperliquid` SDK's
/// `CreateVaultResponse`).
async fn create_vault(
    state: &AppState,
    leader: &str,
    name: String,
    description: String,
    initial_usd: u64,
    nonce: u64,
) -> Reply {
    let Some(vault) = vault_address(leader, nonce) else {
        return err("Shadowbook: invalid leader address.");
    };
    let command = eng::Command::CreateVault {
        vault: vault.clone(),
        name,
        description,
        initial: micro_usd(initial_usd),
    };
    match state.rt.execute(leader, command).await {
        Ok(eng::CommandOutcome::Error(m)) => err(m),
        Ok(_) => {
            tracing::info!(%leader, %vault, "created vault");
            Reply::json(&json!({
                "status": "ok",
                "response": {"type": "createVault", "data": vault},
            }))
        }
        Err(e) => err(format!("Shadowbook: {e}")),
    }
}

/// Shadowbook's own vault address scheme (Hyperliquid's is not public): the last 20 bytes of
/// `keccak256("shadowbook:vault" ‖ leader (20 bytes) ‖ nonce (u64 big-endian))`, the nonce being
/// the one inside the signed `createVault` action. Deterministic on every run and replay.
pub fn vault_address(leader: &str, nonce: u64) -> Option<String> {
    let leader: sb_signing::Address = leader.parse().ok()?;
    let mut preimage = b"shadowbook:vault".to_vec();
    preimage.extend_from_slice(leader.as_bytes());
    preimage.extend_from_slice(&nonce.to_be_bytes());
    let hash = sb_signing::keccak256(&preimage);
    let mut bytes = [0u8; 20];
    bytes.copy_from_slice(&hash[12..]);
    Some(sb_signing::Address::from_bytes(bytes).to_string())
}

/// `subAccountTransfer` / `subAccountSpotTransfer` from `master`.
async fn sub_account_transfer(
    state: &AppState,
    master: &str,
    sub: &str,
    is_deposit: bool,
    pool: eng::Pool,
    token: eng::TokenRef,
    amount: Decimal,
) -> Reply {
    let sub = match sb_types::HexAddress::parse(sub) {
        Ok(a) => a.as_str().to_string(),
        Err(_) => sub.to_ascii_lowercase(),
    };
    let command = eng::Command::SubAccountTransfer {
        sub,
        is_deposit,
        pool,
        token,
        amount,
    };
    match state.rt.execute(master, command).await {
        Ok(eng::CommandOutcome::Error(m)) => err(m),
        Ok(_) => Reply::json(&ExchangeResponse::default_ok()),
        Err(e) => err(format!("Shadowbook: {e}")),
    }
}

/// `sendAsset` to the signer's own address: a token between spot (`"spot"`) and perp dexes
/// (`""` = the first dex), each perp dex taking only its own collateral token
/// (`meta.collateralToken`; USDC on the first dex, USDH on `flx`). Sending to another address or
/// from a sub-account moves funds that do not exist on paper.
async fn send_asset(state: &AppState, account: &str, a: &sb_types::exchange::SendAsset) -> Reply {
    let to_self = sb_types::HexAddress::parse(&a.destination).is_ok_and(|d| d.as_str() == account);
    if !to_self || !a.from_sub_account.is_empty() {
        return paper_mode("sendAsset to another address or from a sub-account");
    }
    let Some(amount) = parse_amount(&a.amount) else {
        return err(eng::policy::ERR_INVALID_AMOUNT);
    };
    let Some((eng::TokenRef { name, index }, wei_decimals)) = spot_token(state, &a.token).await
    else {
        return err(ERR_TOKEN_NOT_COLLATERAL);
    };
    let pool = |dex: &str| -> Result<eng::Pool, &'static str> {
        if dex == "spot" {
            return Ok(eng::Pool::Spot);
        }
        if !state.market.dex_known(Some(dex)) {
            return Err(ERR_UNKNOWN_DEX);
        }
        if state.market.dex_collateral(dex) != Some(index) {
            return Err(ERR_TOKEN_NOT_COLLATERAL);
        }
        Ok(eng::Pool::Perp(dex.to_string()))
    };
    let (from, to) = match (pool(&a.source_dex), pool(&a.destination_dex)) {
        (Ok(f), Ok(t)) => (f, t),
        (Err(m), _) | (_, Err(m)) => return err(m),
    };
    let decimals = |p: &eng::Pool| match p {
        eng::Pool::Spot => SPOT_MAX_DECIMALS.min(wei_decimals),
        eng::Pool::Perp(_) => PERP_USD_DECIMALS,
    };
    let Some(amount) = fit_precision(amount, decimals(&from).min(decimals(&to))) else {
        return err(eng::policy::ERR_INVALID_AMOUNT);
    };
    transfer(
        state,
        account,
        from,
        to,
        eng::TokenRef { name, index },
        amount,
    )
    .await
}

fn tif(t: Tif) -> eng::Tif {
    match t {
        Tif::Alo => eng::Tif::Alo,
        Tif::Ioc => eng::Tif::Ioc,
        Tif::Gtc => eng::Tif::Gtc,
        // Decision (issue #35): accept `FrontendMarket` and execute it as an IOC. The web UI
        // posts it through `/exchange`, so Hyperliquid's wire type must accept it, and a UI
        // market order is an aggressive limit that cancels its remainder (`trading-rules.md`
        // 2.1-2.2). Not modelled: the order views report `Ioc`/`Limit` instead of
        // `FrontendMarket`/`Market`, the server-side slippage cap, and the inferred
        // `No liquidity available for market order.` on an empty book (an IOC gets the
        // `iocCancelRejected` text instead). The key is hashed as `"FrontendMarket"`.
        Tif::FrontendMarket => eng::Tif::Ioc,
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
        // Only `twapOrder` / `twapCancel` produce it, and they answer through `respond_twap`.
        Ok(eng::CommandOutcome::Twap(r)) => match r {
            Err(m) => ExchangeResponse::error(m),
            Ok(_) => ExchangeResponse::default_ok(),
        },
    };
    Reply::json(&response)
}

/// The response of `twapOrder` / `twapCancel` (exchange-endpoint docs): "ok" with
/// `data.status` holding `{"running":{"twapId":N}}`, `"success"` or `{"error":"..."}`.
fn respond_twap(ty: &str, outcome: Result<eng::CommandOutcome, RuntimeError>) -> Reply {
    let status = match outcome {
        Ok(eng::CommandOutcome::Twap(Ok(Some(id)))) => json!({"running": {"twapId": id}}),
        Ok(eng::CommandOutcome::Twap(Ok(None))) => json!("success"),
        Ok(eng::CommandOutcome::Twap(Err(e))) => json!({"error": e}),
        other => return respond(other),
    };
    Reply::json(&json!({"status": "ok", "response": {"type": ty, "data": {"status": status}}}))
}

/// `retracement` of a `trailingStop`: `{"pct": "1.5%"}` (the `%` sign is required) or
/// `{"px": "250"}`. `None` when it does not parse.
fn trailing_retracement(r: &Retracement) -> Option<eng::Retracement> {
    match r {
        Retracement::Pct(p) => {
            let n: Decimal = p.trim().strip_suffix('%')?.trim().parse().ok()?;
            Some(eng::Retracement::Pct(n / Decimal::from(100)))
        }
        Retracement::Px(px) => Some(eng::Retracement::Px(px.value())),
    }
}

/// The response of `trailingStop`: `{"type":"trailingStop","data":{"oid":N}}` when it rests
/// (exchange-endpoint docs). A rejection, which the docs do not show, is an `err` response
/// with the order's message.
fn respond_trailing(outcome: Result<eng::CommandOutcome, RuntimeError>) -> Reply {
    match outcome {
        Ok(eng::CommandOutcome::Order(v)) => match v.into_iter().next() {
            Some(eng::PlaceStatus::Resting { oid, .. } | eng::PlaceStatus::Filled { oid, .. }) => {
                Reply::json(&serde_json::json!({
                    "status": "ok",
                    "response": {"type": "trailingStop", "data": {"oid": oid}},
                }))
            }
            Some(eng::PlaceStatus::Error { message, .. }) => err(message),
            None => err(eng::policy::ERR_EMPTY_BATCH),
        },
        other => respond(other),
    }
}

/// The coin name of each asset id, `None` for ids the engine has no metadata for.
/// `f: true` on `cancel` / `cancelByCloid` is refused for trigger orders (`exchange.md` 11.2,
/// 11.3), per cancel: `true` marks a cancel naming an open trigger order of the account.
async fn fast_refusals(
    state: &AppState,
    account: &str,
    fast: bool,
    refs: Vec<eng::OrderRef>,
) -> Result<Vec<bool>, String> {
    if !fast {
        return Ok(vec![false; refs.len()]);
    }
    let user = account.to_string();
    state
        .rt
        .view(move |e| {
            refs.iter()
                .map(|r| {
                    e.order_status(&user, r)
                        .is_some_and(|o| o.trigger.is_some() && o.status.is_open())
                })
                .collect()
        })
        .await
        .map_err(|e| format!("Shadowbook: {e}"))
}

/// Submit the cancels not refused for `f: true` and answer one status per cancel, in request
/// order, with the refusal string in the refused slots.
async fn cancel_batch<T: Clone>(
    state: &AppState,
    account: &str,
    cancels: Vec<T>,
    refused: Vec<bool>,
    make: impl FnOnce(Vec<T>) -> eng::Command,
    tx_hash: Option<String>,
    timeout: Duration,
) -> Reply {
    let refusal = || ActionStatus::Error(eng::policy::ERR_FAST_CANCEL_TRIGGER.into());
    let kept: Vec<T> = cancels
        .iter()
        .zip(&refused)
        .filter(|(_, r)| !**r)
        .map(|(c, _)| c.clone())
        .collect();
    if kept.is_empty() && !cancels.is_empty() {
        return Reply::json(&ExchangeResponse::cancel(
            refused.iter().map(|_| refusal()).collect(),
        ));
    }
    match state.rt.submit(account, make(kept), tx_hash, timeout).await {
        Ok(eng::CommandOutcome::Cancel(done)) => {
            let mut done = done.into_iter();
            let st = refused
                .iter()
                .map(|r| {
                    if *r {
                        refusal()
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
                    Grouping::Priority(p) => eng::Grouping::Priority(p),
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
            let refs = cancels.iter().map(|c| eng::OrderRef::Oid(c.1)).collect();
            let refused = match fast_refusals(state, account, a.f, refs).await {
                Ok(v) => v,
                Err(m) => return err(m),
            };
            let make = |cancels| eng::Command::Cancel { cancels };
            cancel_batch(state, account, cancels, refused, make, tx_hash, timeout).await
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
                .collect::<Vec<(String, String)>>();
            let refs = cancels
                .iter()
                .map(|c| eng::OrderRef::Cloid(c.1.clone()))
                .collect();
            let refused = match fast_refusals(state, account, a.f, refs).await {
                Ok(v) => v,
                Err(m) => return err(m),
            };
            let make = |cancels| eng::Command::CancelByCloid { cancels };
            cancel_batch(state, account, cancels, refused, make, tx_hash, timeout).await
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
                return err(eng::policy::err_asset_out_of_range(asset));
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
            let mut reg = state.registry();
            if reg.referrers.contains_key(account) {
                return err(eng::policy::ERR_REFERRER_SET);
            }
            // A code nobody registered on paper is accepted: it may be a mainnet code (ccxt
            // sends `CCXT1` on start-up and ignores the answer).
            if reg
                .referral_codes
                .get(&code)
                .is_some_and(|owner| owner == account)
            {
                return err(eng::policy::ERR_SELF_REFER);
            }
            reg.referrers.insert(account.to_string(), code);
            Reply::json(&ExchangeResponse::default_ok())
        }
        L1Action::UpdateIsolatedMargin { asset, ntli, .. } => {
            let coin = match coins_of(state, vec![asset]).await {
                Ok(mut n) => n.pop().flatten(),
                Err(e) => return err(format!("Shadowbook: {e}")),
            };
            let Some(coin) = coin else {
                return err(eng::policy::err_asset_out_of_range(asset));
            };
            // `ntli` is USD x 1e6 (`exchange.md` 11.8).
            let amount = Decimal::from(ntli) / Decimal::from(1_000_000);
            let command = eng::Command::UpdateIsolatedMargin { coin, amount };
            respond(state.rt.submit(account, command, tx_hash, timeout).await)
        }
        L1Action::TopUpIsolatedOnlyMargin { asset, leverage } => {
            // The value type is unverified (`exchange.md` 11.8): a number or a numeric string.
            let leverage = match &leverage {
                Value::Number(n) => n.to_string().parse::<Decimal>().ok(),
                Value::String(t) => t.parse::<Decimal>().ok(),
                _ => None,
            };
            let Some(leverage) = leverage else {
                return err(eng::policy::ERR_INVALID_LEVERAGE);
            };
            let coin = match coins_of(state, vec![asset]).await {
                Ok(mut n) => n.pop().flatten(),
                Err(e) => return err(format!("Shadowbook: {e}")),
            };
            let Some(coin) = coin else {
                return err(eng::policy::err_asset_out_of_range(asset));
            };
            let command = eng::Command::TopUpIsolatedOnlyMargin { coin, leverage };
            respond(state.rt.submit(account, command, tx_hash, timeout).await)
        }
        L1Action::TwapOrder { twap } => {
            let coin = match coins_of(state, vec![twap.a]).await {
                Ok(n) => n.into_iter().next().flatten(),
                Err(e) => return err(format!("Shadowbook: {e}")),
            };
            let Some(coin) = coin else {
                return err(eng::policy::err_asset_out_of_range(twap.a));
            };
            if let Err(m) = ensure_tradable(state, &BTreeSet::from([coin.clone()])).await {
                return err(m);
            }
            let command = eng::Command::TwapOrder {
                coin,
                side: if twap.b {
                    sb_core::Side::Bid
                } else {
                    sb_core::Side::Ask
                },
                sz: twap.s.value(),
                reduce_only: twap.r,
                minutes: twap.m,
                randomize: twap.t,
            };
            respond_twap(
                "twapOrder",
                state.rt.submit(account, command, tx_hash, timeout).await,
            )
        }
        L1Action::UserOutcome {
            split_outcome,
            merge_outcome,
            negate_outcome,
            merge_question,
        } => {
            let op = match outcome_op(
                state,
                split_outcome,
                merge_outcome,
                negate_outcome,
                merge_question,
            )
            .await
            {
                Ok(op) => op,
                Err(m) => return err(m),
            };
            let command = eng::Command::UserOutcome { op };
            respond(state.rt.submit(account, command, tx_hash, timeout).await)
        }
        L1Action::TwapCancel { a, t } => {
            let coin = match coins_of(state, vec![a]).await {
                Ok(n) => n.into_iter().next().flatten(),
                Err(e) => return err(format!("Shadowbook: {e}")),
            };
            let Some(coin) = coin else {
                return err(eng::policy::err_asset_out_of_range(a));
            };
            let command = eng::Command::TwapCancel { coin, twap_id: t };
            respond_twap(
                "twapCancel",
                state.rt.submit(account, command, tx_hash, timeout).await,
            )
        }
        L1Action::TrailingStop {
            asset,
            is_buy,
            sz,
            reduce_only,
            retracement,
            activation_px,
        } => {
            let coin = match coins_of(state, vec![asset]).await {
                Ok(n) => n.into_iter().next().flatten(),
                Err(e) => return err(format!("Shadowbook: {e}")),
            };
            let Some(coin) = coin else {
                return err(eng::policy::err_asset_out_of_range(asset));
            };
            if let Err(m) = ensure_tradable(state, &BTreeSet::from([coin.clone()])).await {
                return err(m);
            }
            let Some(retracement) = trailing_retracement(&retracement) else {
                return err(eng::policy::ERR_TRAILING_RETRACEMENT);
            };
            let side = if is_buy {
                sb_core::Side::Bid
            } else {
                sb_core::Side::Ask
            };
            let command = eng::Command::TrailingStop {
                order: eng::OrderRequest {
                    coin,
                    side,
                    // The engine sets both prices.
                    limit_px: Decimal::ZERO,
                    sz: sz.value(),
                    reduce_only,
                    kind: eng::OrderKind::Limit { tif: eng::Tif::Gtc },
                    cloid: None,
                },
                retracement,
                activation_px: activation_px.map(|p| p.value()),
            };
            respond_trailing(state.rt.submit(account, command, tx_hash, timeout).await)
        }
        L1Action::ReserveRequestWeight {
            weight,
            destination,
        } => {
            let destination = match destination {
                None | Some(Value::Null) => None,
                Some(Value::String(d)) => match sb_types::HexAddress::parse(&d) {
                    Ok(a) => Some(a.as_str().to_string()),
                    Err(_) => return Reply::e422(),
                },
                Some(_) => return Reply::e422(),
            };
            let command = eng::Command::ReserveRequestWeight {
                weight,
                destination,
            };
            respond(state.rt.submit(account, command, tx_hash, timeout).await)
        }
        L1Action::ClaimRewards => err(eng::policy::ERR_NO_REWARDS),
        L1Action::AgentSetAbstraction { abstraction } => {
            set_abstraction(state, account, &abstraction).await
        }
        L1Action::AgentSendAsset {
            destination,
            source_dex,
            destination_dex,
            token,
            amount,
            from_sub_account,
            nonce,
        } => {
            let a = sb_types::exchange::SendAsset {
                destination,
                source_dex,
                destination_dex,
                token,
                amount,
                from_sub_account: from_sub_account.unwrap_or_default(),
                nonce,
                signature_chain_id: String::new(),
                hyperliquid_chain: String::new(),
            };
            send_asset(state, account, &a).await
        }
        // Shown on `GET /shadowbook/leaderboard`; an empty name clears it.
        L1Action::SetDisplayName { display_name } => {
            if display_name.chars().count() > eng::policy::DISPLAY_NAME_MAX_CHARS {
                return err(eng::policy::ERR_DISPLAY_NAME_LONG);
            }
            let mut reg = state.registry();
            if display_name.is_empty() {
                reg.display_names.remove(account);
            } else {
                reg.display_names.insert(account.to_string(), display_name);
            }
            Reply::json(&ExchangeResponse::default_ok())
        }
        L1Action::RegisterReferrer { code } => register_referrer(state, account, code).await,
        L1Action::EvmUserModify { .. } => unsupported("evmUserModify"),
        L1Action::CreateSubAccount { name } => create_sub_account(state, account, name).await,
        L1Action::SubAccountModify {
            sub_account_user,
            name,
        } => {
            let Ok(sub) = sb_types::HexAddress::parse(&sub_account_user) else {
                return err(eng::policy::err_sub_account_not_registered(
                    &sub_account_user,
                    account,
                ));
            };
            let command = eng::Command::RenameSubAccount {
                sub: sub.as_str().to_string(),
                name,
            };
            respond(state.rt.execute(account, command).await)
        }
        L1Action::SubAccountTransfer {
            sub_account_user,
            is_deposit,
            usd,
        } => {
            // `usd` is USD x 1e6: the Python SDK's example sends 1_000_000 for 1 USD.
            let amount = Decimal::from(usd) / Decimal::from(1_000_000);
            sub_account_transfer(
                state,
                account,
                &sub_account_user,
                is_deposit,
                eng::Pool::Perp(String::new()),
                usdc(),
                amount,
            )
            .await
        }
        L1Action::SubAccountSpotTransfer {
            sub_account_user,
            is_deposit,
            token,
            amount,
        } => {
            let Some(amount) = parse_amount(&amount) else {
                return err(eng::policy::ERR_INVALID_AMOUNT);
            };
            let Some((token, wei_decimals)) = spot_token(state, &token).await else {
                return err(ERR_TOKEN_NOT_COLLATERAL);
            };
            let Some(amount) = fit_precision(amount, SPOT_MAX_DECIMALS.min(wei_decimals)) else {
                return err(eng::policy::ERR_INVALID_AMOUNT);
            };
            sub_account_transfer(
                state,
                account,
                &sub_account_user,
                is_deposit,
                eng::Pool::Spot,
                token,
                amount,
            )
            .await
        }
        L1Action::VaultTransfer {
            vault_address,
            is_deposit,
            usd,
        } => {
            // `usd` is USD x 1e6: the Python SDK's example sends 5_000_000 for 5 USD.
            let command = eng::Command::VaultTransfer {
                vault: lower_address(&vault_address),
                is_deposit,
                amount: micro_usd(usd),
            };
            respond(state.rt.execute(account, command).await)
        }
        L1Action::CreateVault {
            name,
            description,
            initial_usd,
            nonce,
        } => create_vault(state, account, name, description, initial_usd, nonce).await,
        L1Action::VaultModify {
            vault_address,
            allow_deposits,
            always_close_on_withdraw,
        } => {
            let command = eng::Command::VaultModify {
                vault: lower_address(&vault_address),
                allow_deposits,
                always_close_on_withdraw,
            };
            respond(state.rt.execute(account, command).await)
        }
        L1Action::VaultDistribute { vault_address, usd } => {
            let command = eng::Command::VaultDistribute {
                vault: lower_address(&vault_address),
                amount: micro_usd(usd),
            };
            respond(state.rt.execute(account, command).await)
        }
        L1Action::SpotUser { class_transfer: t } => {
            // `usdc` is USD x 1e6 (`exchange.md` 11.9).
            let amount = Decimal::from(t.usdc) / Decimal::from(1_000_000);
            class_transfer(state, account, amount, t.to_perp).await
        }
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
            always_place: m.a,
        })
        .collect())
}

/// A `userOutcome` with none or several of its four fields. Wording is Shadowbook's own.
const ERR_USER_OUTCOME_SHAPE: &str =
    "userOutcome needs exactly one of splitOutcome, mergeOutcome, negateOutcome, mergeQuestion.";
/// Splitting a question's fallback outcome (`chainstacklabs/hyperliquid-hip-4` README).
const ERR_SPLIT_FALLBACK: &str = "Cannot split fallback outcome";
/// A question or leg that `outcomeMeta` does not list. Wording is Shadowbook's own.
const ERR_UNKNOWN_QUESTION: &str = "Unknown question or outcome.";

/// One question of `outcomeMeta`: its fallback and its unsettled named outcomes.
struct Question {
    fallback: u64,
    named: Vec<u64>,
}

impl Question {
    /// Every leg still trading: the unsettled named outcomes and the fallback.
    fn legs(&self) -> Vec<u64> {
        self.named.iter().copied().chain([self.fallback]).collect()
    }
}

/// The questions of mainnet's `outcomeMeta` (cached for a minute).
async fn questions(state: &AppState) -> Result<Vec<(u64, Question)>, String> {
    let request = json!({"type": "outcomeMeta"});
    let up = state
        .market
        .upstream(&request, Duration::from_secs(60))
        .await;
    let v: Value = serde_json::from_slice(&up.body)
        .map_err(|e| format!("Shadowbook: outcomeMeta unavailable: {e}"))?;
    let ids = |x: &Value| -> Vec<u64> {
        x.as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_u64)
            .collect()
    };
    Ok(v["questions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|q| {
            let settled = ids(&q["settledNamedOutcomes"]);
            Some((
                q["question"].as_u64()?,
                Question {
                    fallback: q["fallbackOutcome"].as_u64()?,
                    named: ids(&q["namedOutcomes"])
                        .into_iter()
                        .filter(|o| !settled.contains(o))
                        .collect(),
                },
            ))
        })
        .collect())
}

/// Resolve a `userOutcome` into the engine's conversion, reading questions from `outcomeMeta`.
async fn outcome_op(
    state: &AppState,
    split: Option<sb_types::exchange::SplitOutcomeWire>,
    merge: Option<sb_types::exchange::MergeOutcomeWire>,
    negate: Option<sb_types::exchange::NegateOutcomeWire>,
    merge_question: Option<sb_types::exchange::MergeQuestionWire>,
) -> Result<eng::OutcomeOp, String> {
    let set = [
        split.is_some(),
        merge.is_some(),
        negate.is_some(),
        merge_question.is_some(),
    ];
    if set.iter().filter(|s| **s).count() != 1 {
        return Err(ERR_USER_OUTCOME_SHAPE.into());
    }
    if let Some(s) = split {
        // Only a fallback is refused; without `outcomeMeta` (a replay) the split goes ahead.
        if let Ok(qs) = questions(state).await
            && qs.iter().any(|(_, q)| q.fallback == s.outcome)
        {
            return Err(ERR_SPLIT_FALLBACK.into());
        }
        return Ok(eng::OutcomeOp::Split {
            outcome: s.outcome,
            amount: s.amount.value(),
        });
    }
    if let Some(m) = merge {
        return Ok(eng::OutcomeOp::Merge {
            outcome: m.outcome,
            amount: m.amount.map(|a| a.value()),
        });
    }
    let qs = questions(state).await?;
    let find = |id: u64| {
        qs.iter()
            .find(|(q, _)| *q == id)
            .map(|(_, q)| q)
            .ok_or_else(|| ERR_UNKNOWN_QUESTION.to_string())
    };
    if let Some(n) = negate {
        let q = find(n.question)?;
        if !q.named.contains(&n.outcome) {
            return Err(ERR_UNKNOWN_QUESTION.into());
        }
        return Ok(eng::OutcomeOp::Negate {
            outcome: n.outcome,
            others: q.legs().into_iter().filter(|o| *o != n.outcome).collect(),
            amount: n.amount.value(),
        });
    }
    let m = merge_question.ok_or_else(|| ERR_USER_OUTCOME_SHAPE.to_string())?;
    Ok(eng::OutcomeOp::MergeQuestion {
        legs: find(m.question)?.legs(),
        amount: m.amount.map(|a| a.value()),
    })
}
