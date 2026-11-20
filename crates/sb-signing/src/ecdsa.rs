//! secp256k1 signing and public-key recovery over a 32-byte digest.

use k256::ecdsa::{RecoveryId, Signature as K256Signature, SigningKey, VerifyingKey};

use crate::{Address, Signature, SigningError, keccak256};

fn address_of(key: &VerifyingKey) -> Address {
    let point = key.to_sec1_point(false);
    // Uncompressed SEC1 is 0x04 ‖ X ‖ Y; the address is the last 20 bytes of
    // keccak256(X ‖ Y).
    let hash = keccak256(&point.as_bytes()[1..]);
    let mut out = [0u8; 20];
    out.copy_from_slice(&hash[12..]);
    Address::from_bytes(out)
}

fn signing_key(private_key: &[u8; 32]) -> Result<SigningKey, SigningError> {
    SigningKey::from_slice(private_key).map_err(|_| SigningError::InvalidPrivateKey)
}

/// The address controlled by a 32-byte private key.
pub fn address_from_private_key(private_key: &[u8; 32]) -> Result<Address, SigningError> {
    Ok(address_of(signing_key(private_key)?.verifying_key()))
}

/// Signs a 32-byte digest with deterministic (RFC 6979) ECDSA, low-`s`,
/// `v = 27 + recovery id` — the same output as `eth_account`.
pub fn sign_digest(private_key: &[u8; 32], digest: &[u8; 32]) -> Result<Signature, SigningError> {
    let (sig, recovery_id) = signing_key(private_key)?.sign_prehash_recoverable(digest);
    let (r, s) = sig.split_bytes();
    Signature::new(r.into(), s.into(), 27 + u8::from(recovery_id.is_y_odd()))
}

/// Recovers the address whose key produced `signature` over `digest`
/// (Ethereum `ecrecover`).
///
/// A signature made over a different digest still recovers, to an unrelated
/// address; only a signature that is not valid curve data is an error.
pub fn recover_address(digest: &[u8; 32], signature: &Signature) -> Result<Address, SigningError> {
    let sig = K256Signature::from_scalars(signature.r, signature.s)
        .map_err(|_| SigningError::RecoveryFailed)?;
    let recovery_id = RecoveryId::new(signature.v == 28, false);
    let key = VerifyingKey::recover_from_prehash(digest, &sig, recovery_id)
        .map_err(|_| SigningError::RecoveryFailed)?;
    Ok(address_of(&key))
}
