//! Multi-sig users (`convertToMultiSigUser`, `multiSig`), as Hyperliquid's multi-sig page and the
//! Python SDK describe them:
//!
//! - `convertToMultiSigUser` (user-signed) sets an account's authorized users (at most 10, each
//!   an existing account) and threshold. `signers: "null"`, or an empty list, sent through
//!   `multiSig`, makes it a normal user again; sent through `multiSig` with a new list, it
//!   changes the set.
//! - Once converted, every action of the account must come through `multiSig`.
//! - `multiSig` carries the inner action and the authorized users' signatures of it; the outer
//!   signer (an authorized user or one of its agents) signs the whole. Only the outer signer's
//!   nonce is checked and used.
//!
//! Error wording is Shadowbook's own: mainnet's is undocumented.

use std::collections::BTreeSet;

use sb_signing::{
    Address, Signature, Source, l1_action_hash, l1_signing_digest, multi_sig_inner_l1_hash,
    multi_sig_user_signed_digest, recover_address, recover_user_signed_signer,
    send_multi_sig_digest,
};
use sb_types::Action;
use serde_json::{Value, json};

use super::{ERR_UNRECOVERABLE, Offset, err, l1_action, user_signed};
use crate::info::Reply;
use crate::state::{AppState, MultiSigConfig};
use sb_types::exchange::ExchangeResponse;

/// Hyperliquid's cap on authorized users (multi-sig page).
const MAX_AUTHORIZED_USERS: usize = 10;

/// Wall-clock time for nonces, as the main handler reads it.
async fn wall(state: &AppState) -> Result<u64, Reply> {
    if state.cfg.strategy_clock() {
        state
            .rt
            .view(sb_engine::Engine::now)
            .await
            .map_err(|e| err(format!("Shadowbook: {e}")))
    } else {
        Ok(state.wall_ms())
    }
}

fn chain_name(source: Source) -> &'static str {
    match source {
        Source::Mainnet => "Mainnet",
        Source::Testnet => "Testnet",
    }
}

/// The multi-sig configuration of `user`, if any (`userToMultiSigSigners`).
pub(crate) fn signers_json(state: &AppState, user: &str) -> Value {
    state.registry().multi_sig.get(user).map_or(
        Value::Null,
        |c| json!({"authorizedUsers": c.authorized_users, "threshold": c.threshold}),
    )
}

/// True when `account` is a multi-sig user: its own actions are refused.
pub(crate) fn is_multi_sig(state: &AppState, account: &str) -> bool {
    state.registry().multi_sig.contains_key(account)
}

/// Apply a `convertToMultiSigUser` `signers` string to `user`.
async fn apply_signers(state: &AppState, user: &str, signers: &str) -> Reply {
    let config = if signers == "null" {
        None
    } else {
        let Ok(v) = serde_json::from_str::<Value>(signers) else {
            return err(
                "Shadowbook: signers must be JSON {authorizedUsers, threshold} or \"null\".",
            );
        };
        let users: Option<Vec<String>> = v["authorizedUsers"].as_array().map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .filter_map(|s| Address::parse_named(s, "authorizedUsers").ok())
                .map(|a| a.to_string())
                .collect()
        });
        let (Some(mut users), Some(threshold)) = (users, v["threshold"].as_u64()) else {
            return err(
                "Shadowbook: signers must be JSON {authorizedUsers, threshold} or \"null\".",
            );
        };
        let listed = v["authorizedUsers"].as_array().map_or(0, Vec::len);
        users.sort();
        users.dedup();
        if users.len() != listed {
            return err("Shadowbook: authorizedUsers must be distinct addresses.");
        }
        if users.is_empty() {
            None
        } else {
            if users.len() > MAX_AUTHORIZED_USERS {
                return err(format!(
                    "Shadowbook: at most {MAX_AUTHORIZED_USERS} authorized users."
                ));
            }
            let Ok(threshold) = u32::try_from(threshold) else {
                return err("Shadowbook: invalid threshold.");
            };
            if threshold == 0 || threshold as usize > users.len() {
                return err(format!(
                    "Shadowbook: threshold must be between 1 and {}.",
                    users.len()
                ));
            }
            let lookup = users.clone();
            let exists = state
                .rt
                .view(move |e| lookup.iter().map(|u| e.has_account(u)).collect::<Vec<_>>())
                .await
                .unwrap_or_default();
            if let Some((u, _)) = users.iter().zip(&exists).find(|(_, has)| !**has) {
                return err(format!("Shadowbook: authorized user {u} does not exist."));
            }
            Some(MultiSigConfig {
                authorized_users: users,
                threshold,
            })
        }
    };
    let mut reg = state.registry();
    match config {
        Some(c) => {
            reg.multi_sig.insert(user.to_string(), c);
        }
        None => {
            reg.multi_sig.remove(user);
        }
    }
    Reply::json(&ExchangeResponse::default_ok())
}

/// A direct `convertToMultiSigUser`, signed by the account itself.
pub(super) async fn convert(
    state: &AppState,
    action: &Value,
    signature: Option<Signature>,
    nonce: u64,
    expected_chain: &str,
) -> Reply {
    let Some(signature) = signature else {
        return err(ERR_UNRECOVERABLE);
    };
    if action["hyperliquidChain"].as_str() != Some(expected_chain) {
        return err(super::ERR_WRONG_CHAIN);
    }
    let Ok(signer) = recover_user_signed_signer(action, &signature) else {
        return err(ERR_UNRECOVERABLE);
    };
    let signer = signer.to_string();
    let lookup = signer.clone();
    let exists = state
        .rt
        .view(move |e| e.has_account(&lookup))
        .await
        .unwrap_or(false);
    if !exists {
        return err(format!(
            "Must deposit before performing actions. User: {signer}"
        ));
    }
    if is_multi_sig(state, &signer) {
        return err(format!(
            "Shadowbook: {signer} is a multi-sig user; its actions must be sent with multiSig."
        ));
    }
    let wall = match wall(state).await {
        Ok(w) => w,
        Err(r) => return r,
    };
    if let Err(m) = state.registry().use_nonce(&signer, nonce, wall) {
        return err(m);
    }
    let Some(signers) = action["signers"].as_str() else {
        return Reply::e422();
    };
    apply_signers(state, &signer, signers).await
}

/// A `multiSig` action.
pub(super) async fn handle(
    state: &AppState,
    action: &Value,
    signature: Option<Signature>,
    nonce: u64,
    vault: Option<Address>,
    expires_after: Option<u64>,
) -> Reply {
    let Some(signature) = signature else {
        return err(ERR_UNRECOVERABLE);
    };
    if vault.is_some() {
        return err("Shadowbook: vaultAddress is not supported with multiSig.");
    }
    let payload = &action["payload"];
    let (Some(chain_id), Some(sigs), Some(user), Some(outer), Some(inner)) = (
        action["signatureChainId"].as_str(),
        action["signatures"].as_array(),
        payload["multiSigUser"]
            .as_str()
            .and_then(|s| Address::parse_named(s, "multiSigUser").ok()),
        payload["outerSigner"]
            .as_str()
            .and_then(|s| Address::parse_named(s, "outerSigner").ok()),
        payload.get("action").filter(|a| a.is_object()),
    ) else {
        return Reply::e422();
    };
    let Ok(sigs) = sigs
        .iter()
        .map(Signature::from_value)
        .collect::<Result<Vec<_>, _>>()
    else {
        return Reply::e422();
    };
    let (user, outer) = (user.to_string(), outer.to_string());
    let inner_type = inner["type"].as_str().unwrap_or_default();
    let convert = inner_type == "convertToMultiSigUser";
    // The inner action as the server parsed it (L1 actions are hashed in canonical form).
    let typed = if convert {
        None
    } else {
        match serde_json::from_value::<Action>(inner.clone()) {
            Ok(a) => Some(a),
            Err(_) => return Reply::e422(),
        }
    };
    let inner_value = match &typed {
        Some(Action::L1(l1)) => match serde_json::to_value(l1.canonical()) {
            Ok(v) => v,
            Err(_) => return Reply::e422(),
        },
        _ => inner.clone(),
    };
    let mut hashed = action.clone();
    if let Some(o) = hashed.as_object_mut() {
        o.shift_remove("type");
        if let Some(p) = o.get_mut("payload").and_then(Value::as_object_mut) {
            p.insert("action".into(), inner_value.clone());
        }
    }
    let Ok(action_hash) = l1_action_hash(&hashed, nonce, None, expires_after) else {
        return Reply::e422();
    };
    // The outer signature names its network; the one that recovers to outerSigner is it.
    let source = [Source::Mainnet, Source::Testnet].into_iter().find(|s| {
        send_multi_sig_digest(chain_id, chain_name(*s), &action_hash, nonce)
            .ok()
            .and_then(|d| recover_address(&d, &signature).ok())
            .is_some_and(|a| a.to_string() == outer)
    });
    let Some(source) = source else {
        return err("Shadowbook: the multiSig signature does not recover to outerSigner.");
    };
    let wall = match wall(state).await {
        Ok(w) => w,
        Err(r) => return r,
    };
    let Some(config) = state.registry().multi_sig.get(&user).cloned() else {
        return err(format!("Shadowbook: {user} is not a multi-sig user."));
    };
    let outer_user = match state.registry().agent_master(&outer, wall) {
        Ok(Some(master)) => master.to_string(),
        _ => outer.clone(),
    };
    if !config.authorized_users.contains(&outer_user) {
        return err(format!(
            "Shadowbook: outer signer {outer} is not an authorized user of {user} or its agent."
        ));
    }
    let digest = |sig: &Signature| -> Option<String> {
        let d = if typed.as_ref().is_some_and(|a| matches!(a, Action::L1(_))) {
            let h =
                multi_sig_inner_l1_hash(&user, &outer, &inner_value, nonce, None, expires_after)
                    .ok()?;
            l1_signing_digest(&h, source)
        } else {
            multi_sig_user_signed_digest(&inner_value, &user, &outer).ok()?
        };
        recover_address(&d, sig).ok().map(|a| a.to_string())
    };
    let signed: BTreeSet<String> = sigs
        .iter()
        .filter_map(digest)
        .filter(|a| config.authorized_users.contains(a))
        .collect();
    if (signed.len() as u64) < u64::from(config.threshold) {
        return err(format!(
            "Shadowbook: {} valid signatures from authorized users of {user}; {} needed.",
            signed.len(),
            config.threshold
        ));
    }
    if let Err(m) = state.registry().use_nonce(&outer, nonce, wall) {
        return err(m);
    }
    if let Some(t) = expires_after
        && t < wall
    {
        return err(format!(
            "Action expired: expiresAfter {t} is before the current time {wall}."
        ));
    }
    let tx_hash = format!(
        "0x{}",
        action_hash
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    );
    match typed {
        None => {
            let Some(signers) = inner["signers"].as_str() else {
                return Reply::e422();
            };
            apply_signers(state, &user, signers).await
        }
        Some(Action::L1(l1)) => {
            let offset = Offset {
                replay: state.market.is_replay(),
                wall,
            };
            l1_action(state, &user, l1, Some(tx_hash), offset).await
        }
        Some(Action::UserSigned(a)) => user_signed(state, &user, &user, a).await,
    }
}
