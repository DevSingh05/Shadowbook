//! Multi-sig signing (`multiSig` actions), as the Python SDK's `signing.py` builds it.
//!
//! - Each authorized user signs the inner action. An L1 inner action is signed as an L1 action
//!   whose "action" is the array `[multiSigUser, outerSigner, action]` (addresses lower case).
//!   A user-signed inner action is signed with its own EIP-712 type, with `payloadMultiSigUser`
//!   and `outerSigner` (both `address`) inserted right after `hyperliquidChain`.
//! - The outer signer signs `HyperliquidTransaction:SendMultiSig(string hyperliquidChain,
//!   bytes32 multiSigActionHash,uint64 nonce)`, where `multiSigActionHash` is the L1 action hash
//!   of the `multiSig` action without its `type` key.

use serde_json::{Value, json};

use crate::primitives::parse_hex_u256;
use crate::user_signed::{FieldType, encode_field, user_signed_domain_separator, user_signed_type};
use crate::{Address, SigningError, keccak256, msgpack_encode};

/// The L1 action hash an authorized user signs for an L1 inner action.
pub fn multi_sig_inner_l1_hash(
    multi_sig_user: &str,
    outer_signer: &str,
    action: &Value,
    nonce: u64,
    vault_address: Option<&Address>,
    expires_after: Option<u64>,
) -> Result<[u8; 32], SigningError> {
    let envelope = json!([
        multi_sig_user.to_ascii_lowercase(),
        outer_signer.to_ascii_lowercase(),
        action
    ]);
    let mut data = msgpack_encode(&envelope)?;
    data.extend_from_slice(&nonce.to_be_bytes());
    match vault_address {
        None => data.push(0x00),
        Some(vault) => {
            data.push(0x01);
            data.extend_from_slice(vault.as_bytes());
        }
    }
    if let Some(expires) = expires_after {
        data.push(0x00);
        data.extend_from_slice(&expires.to_be_bytes());
    }
    Ok(keccak256(&data))
}

/// The EIP-712 digest an authorized user signs for a user-signed inner action (which carries
/// its own `signatureChainId` and `hyperliquidChain`).
pub fn multi_sig_user_signed_digest(
    action: &Value,
    multi_sig_user: &str,
    outer_signer: &str,
) -> Result<[u8; 32], SigningError> {
    let type_name = action
        .get("type")
        .and_then(Value::as_str)
        .ok_or(SigningError::InvalidAction("action has no string `type`"))?;
    let ty = user_signed_type(type_name)
        .ok_or_else(|| SigningError::NotUserSigned(type_name.to_owned()))?;
    let mut obj = action
        .as_object()
        .ok_or(SigningError::InvalidAction("action is not a JSON object"))?
        .clone();
    obj.insert(
        "payloadMultiSigUser".into(),
        Value::String(multi_sig_user.to_ascii_lowercase()),
    );
    obj.insert(
        "outerSigner".into(),
        Value::String(outer_signer.to_ascii_lowercase()),
    );
    let mut fields: Vec<(&str, FieldType)> = Vec::with_capacity(ty.fields.len() + 2);
    for f in ty.fields {
        fields.push(*f);
        if f.0 == "hyperliquidChain" {
            fields.push(("payloadMultiSigUser", FieldType::Address));
            fields.push(("outerSigner", FieldType::Address));
        }
    }
    let encode_type = format!(
        "{}({})",
        ty.primary_type,
        fields
            .iter()
            .map(|(n, t)| format!("{} {n}", t.solidity_name()))
            .collect::<Vec<_>>()
            .join(",")
    );
    let mut data = Vec::with_capacity(32 * (1 + fields.len()));
    data.extend_from_slice(&keccak256(encode_type.as_bytes()));
    for (name, t) in &fields {
        data.extend_from_slice(&encode_field(&obj, type_name, name, *t)?);
    }
    let chain_id = obj
        .get("signatureChainId")
        .and_then(Value::as_str)
        .ok_or_else(|| SigningError::MissingField("signatureChainId".to_owned()))?;
    let domain = user_signed_domain_separator(&parse_hex_u256(chain_id, "signatureChainId")?);
    Ok(crate::eip712_digest(&domain, &keccak256(&data)))
}

/// The EIP-712 digest the outer signer signs (`HyperliquidTransaction:SendMultiSig`).
pub fn send_multi_sig_digest(
    signature_chain_id: &str,
    hyperliquid_chain: &str,
    multi_sig_action_hash: &[u8; 32],
    nonce: u64,
) -> Result<[u8; 32], SigningError> {
    let ty = "HyperliquidTransaction:SendMultiSig(string hyperliquidChain,bytes32 multiSigActionHash,uint64 nonce)";
    let mut data = Vec::with_capacity(128);
    data.extend_from_slice(&keccak256(ty.as_bytes()));
    data.extend_from_slice(&keccak256(hyperliquid_chain.as_bytes()));
    data.extend_from_slice(multi_sig_action_hash);
    let mut n = [0u8; 32];
    n[24..].copy_from_slice(&nonce.to_be_bytes());
    data.extend_from_slice(&n);
    let domain =
        user_signed_domain_separator(&parse_hex_u256(signature_chain_id, "signatureChainId")?);
    Ok(crate::eip712_digest(&domain, &keccak256(&data)))
}
