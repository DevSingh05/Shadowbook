//! Signing scheme 1: L1 actions, signed through a "phantom agent".
//!
//! The action is msgpack-encoded, hashed together with the nonce, vault marker
//! and optional expiry, and that hash becomes the `connectionId` of a small
//! EIP-712 `Agent` struct whose `source` says mainnet or testnet.

use serde_json::Value;

use crate::ecdsa::{recover_address, sign_digest};
use crate::{Address, Signature, SigningError, Source, keccak256, msgpack_encode};

/// EIP-712 domain separator of `{name: "Exchange", version: "1", chainId: 1337,
/// verifyingContract: 0x0}`, shared by every L1 action on both networks.
pub const L1_DOMAIN_SEPARATOR: [u8; 32] = [
    0xd7, 0x92, 0x97, 0xfc, 0xdf, 0x2f, 0xfc, 0xd4, 0xae, 0x22, 0x3d, 0x01, 0xed, 0xaa, 0x2b, 0xa2,
    0x14, 0xff, 0x8f, 0x40, 0x1d, 0x7c, 0x93, 0x00, 0xd9, 0x95, 0xd1, 0x7c, 0x82, 0xaa, 0x40, 0x40,
];

const AGENT_TYPE: &[u8] = b"Agent(string source,bytes32 connectionId)";

/// The bytes that are hashed to give the L1 action hash:
/// `msgpack(action) ‖ nonce (u64 BE) ‖ vault marker ‖ [0x00 ‖ expiresAfter (u64 BE)]`.
///
/// The vault marker is `0x00` without a vault and `0x01 ‖ 20 address bytes`
/// with one. Nothing at all is appended when `expires_after` is `None`.
/// `action` is encoded exactly as it is, in the key order it holds. To verify
/// a request the way Hyperliquid does, pass the action's canonical typed
/// re-serialisation (defaults filled in, numbers and hex normalised), not the
/// text the client sent: the server hashes what it parsed, so a client that
/// signed non-canonical input recovers to a different address.
pub fn l1_hash_preimage(
    action: &Value,
    nonce: u64,
    vault_address: Option<&Address>,
    expires_after: Option<u64>,
) -> Result<Vec<u8>, SigningError> {
    if !action.is_object() {
        return Err(SigningError::InvalidAction("action is not a JSON object"));
    }
    let mut data = msgpack_encode(action)?;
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
    Ok(data)
}

/// The L1 action hash (`connectionId`): keccak256 of [`l1_hash_preimage`].
/// It is the same for mainnet and testnet.
pub fn l1_action_hash(
    action: &Value,
    nonce: u64,
    vault_address: Option<&Address>,
    expires_after: Option<u64>,
) -> Result<[u8; 32], SigningError> {
    Ok(keccak256(&l1_hash_preimage(
        action,
        nonce,
        vault_address,
        expires_after,
    )?))
}

/// EIP-712 struct hash of the phantom agent `{source, connectionId}`.
pub fn l1_struct_hash(action_hash: &[u8; 32], source: Source) -> [u8; 32] {
    let mut data = [0u8; 96];
    data[..32].copy_from_slice(&keccak256(AGENT_TYPE));
    data[32..64].copy_from_slice(&keccak256(source.as_str().as_bytes()));
    data[64..].copy_from_slice(action_hash);
    keccak256(&data)
}

/// The 32-byte digest a wallet signs for an L1 action with the given hash.
pub fn l1_signing_digest(action_hash: &[u8; 32], source: Source) -> [u8; 32] {
    crate::eip712_digest(&L1_DOMAIN_SEPARATOR, &l1_struct_hash(action_hash, source))
}

/// Signs an L1 action for `source` with a 32-byte private key.
pub fn sign_l1_action(
    private_key: &[u8; 32],
    action: &Value,
    nonce: u64,
    vault_address: Option<&Address>,
    expires_after: Option<u64>,
    source: Source,
) -> Result<Signature, SigningError> {
    let hash = l1_action_hash(action, nonce, vault_address, expires_after)?;
    sign_digest(private_key, &l1_signing_digest(&hash, source))
}

/// Recovers the signer of an L1 action assuming it was signed for `source`.
pub fn recover_l1_signer(
    action: &Value,
    nonce: u64,
    vault_address: Option<&Address>,
    expires_after: Option<u64>,
    signature: &Signature,
    source: Source,
) -> Result<Address, SigningError> {
    let hash = l1_action_hash(action, nonce, vault_address, expires_after)?;
    recover_address(&l1_signing_digest(&hash, source), signature)
}

/// The two addresses an L1 signature can belong to, one per network.
///
/// Exactly one of them is the real signer; the other is noise. The caller
/// picks the one that matches a known account or agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct L1Candidates {
    /// Signer if the client signed with `source = "a"`.
    pub mainnet: Address,
    /// Signer if the client signed with `source = "b"`.
    pub testnet: Address,
    /// The action hash both recoveries were built from.
    pub action_hash: [u8; 32],
}

impl L1Candidates {
    /// The candidate for one network.
    pub const fn get(&self, source: Source) -> Address {
        match source {
            Source::Mainnet => self.mainnet,
            Source::Testnet => self.testnet,
        }
    }

    /// Both candidates with their network, mainnet first.
    pub const fn both(&self) -> [(Source, Address); 2] {
        [
            (Source::Mainnet, self.mainnet),
            (Source::Testnet, self.testnet),
        ]
    }
}

/// Recovers both candidate signers of an L1 action.
///
/// The network is not part of the request, and official SDKs sign as testnet
/// whenever their base URL is not the real mainnet URL, so a server must try
/// both and see which address it knows.
pub fn recover_l1_candidates(
    action: &Value,
    nonce: u64,
    vault_address: Option<&Address>,
    expires_after: Option<u64>,
    signature: &Signature,
) -> Result<L1Candidates, SigningError> {
    let action_hash = l1_action_hash(action, nonce, vault_address, expires_after)?;
    let recover = |source| recover_address(&l1_signing_digest(&action_hash, source), signature);
    Ok(L1Candidates {
        mainnet: recover(Source::Mainnet)?,
        testnet: recover(Source::Testnet)?,
        action_hash,
    })
}
