//! Signature handling for Shadowbook's `/exchange` endpoint.
//!
//! Hyperliquid clients sign requests in one of two ways, and this crate
//! implements both directions (verify and sign) for each:
//!
//! * **L1 actions** (orders, cancels, leverage…): the action is msgpack-encoded
//!   in the key order of the `Value` given, hashed with the nonce, vault marker and
//!   optional expiry, and the hash is signed inside a "phantom agent" EIP-712
//!   struct. See [`l1_action_hash`], [`recover_l1_candidates`], [`sign_l1_action`].
//! * **User-signed actions** (approvals, transfers): an EIP-712 message built
//!   from the action's own fields. See [`user_signed_digest`],
//!   [`recover_user_signed_signer`], [`sign_user_signed_action`].
//!
//! [`action_scheme`] tells which one an action uses. Actions are taken as
//! [`serde_json::Value`] with `preserve_order` enabled, never as typed structs,
//! so this crate hashes exactly the bytes it is given. Hyperliquid hashes its
//! own typed re-serialisation of an L1 action rather than the received text;
//! `sb-server` reproduces that by passing `sb_types::L1Action::canonical`
//! serialised to a `Value` (testnet captures 21 and 34).
//!
//! Nothing here touches the network, the clock or randomness.

mod ecdsa;
mod error;
mod l1;
mod msgpack;
mod multisig;
mod primitives;
mod user_signed;

pub use ecdsa::{address_from_private_key, recover_address, sign_digest};
pub use error::SigningError;
pub use l1::{
    L1_DOMAIN_SEPARATOR, L1Candidates, l1_action_hash, l1_hash_preimage, l1_signing_digest,
    l1_struct_hash, recover_l1_candidates, recover_l1_signer, sign_l1_action,
};
pub use msgpack::msgpack_encode;
pub use multisig::{multi_sig_inner_l1_hash, multi_sig_user_signed_digest, send_multi_sig_digest};
pub use primitives::{Address, Signature, Source, keccak256};
pub use user_signed::{
    FieldType, Scheme, USER_SIGNED_TYPES, UserSignedDigest, UserSignedType, action_scheme,
    action_type, recover_user_signed_signer, scheme_for_action_type, sign_user_signed_action,
    user_signed_digest, user_signed_domain_separator, user_signed_type,
};

/// Final EIP-712 digest: `keccak256(0x19 0x01 ‖ domainSeparator ‖ structHash)`.
pub fn eip712_digest(domain_separator: &[u8; 32], struct_hash: &[u8; 32]) -> [u8; 32] {
    let mut data = [0u8; 66];
    data[0] = 0x19;
    data[1] = 0x01;
    data[2..34].copy_from_slice(domain_separator);
    data[34..].copy_from_slice(struct_hash);
    keccak256(&data)
}

/// Parses an optional address field of the request envelope, such as
/// `vaultAddress`: JSON `null` or an absent key (`None`) both mean "no address".
pub fn parse_optional_address(
    value: Option<&serde_json::Value>,
    what: &str,
) -> Result<Option<Address>, SigningError> {
    match value {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::String(text)) => Address::parse_named(text, what).map(Some),
        Some(_) => Err(SigningError::InvalidAddress {
            what: what.to_owned(),
        }),
    }
}
