//! Signing scheme 2: user-signed actions.
//!
//! These are plain EIP-712 messages built from the action's own fields, so a
//! browser wallet can show them. There is no msgpack and no action hash.

use serde_json::{Map, Value};

use crate::ecdsa::{recover_address, sign_digest};
use crate::primitives::parse_hex_u256;
use crate::{Address, Signature, SigningError, keccak256};

/// Solidity type of one field of a user-signed message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldType {
    /// `string`: hashed exactly as sent, so letter case and formatting matter.
    String,
    /// `address`: 20 bytes; letter case of the hex does not matter.
    Address,
    /// `uint64`: a JSON integer.
    Uint64,
    /// `bool`: a JSON boolean.
    Bool,
}

impl FieldType {
    /// The type name as written in the EIP-712 type string.
    pub const fn solidity_name(self) -> &'static str {
        match self {
            Self::String => "string",
            Self::Address => "address",
            Self::Uint64 => "uint64",
            Self::Bool => "bool",
        }
    }
}

/// The EIP-712 description of one user-signed action type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UserSignedType {
    /// The action's `type` on the wire, e.g. `withdraw3`.
    pub action_type: &'static str,
    /// The EIP-712 primary type, e.g. `HyperliquidTransaction:Withdraw`.
    pub primary_type: &'static str,
    /// Signed fields in EIP-712 order; the first is always `hyperliquidChain`.
    pub fields: &'static [(&'static str, FieldType)],
}

impl UserSignedType {
    /// The EIP-712 type string, e.g.
    /// `HyperliquidTransaction:UsdSend(string hyperliquidChain,…,uint64 time)`.
    pub fn encode_type(&self) -> String {
        let fields: Vec<String> = self
            .fields
            .iter()
            .map(|(name, ty)| format!("{} {name}", ty.solidity_name()))
            .collect();
        format!("{}({})", self.primary_type, fields.join(","))
    }
}

use FieldType::{Address as A, Bool as B, String as S, Uint64 as U};

const CHAIN: (&str, FieldType) = ("hyperliquidChain", S);

/// Every user-signed action type this crate can verify and sign.
pub const USER_SIGNED_TYPES: &[UserSignedType] = &[
    UserSignedType {
        action_type: "approveAgent",
        primary_type: "HyperliquidTransaction:ApproveAgent",
        fields: &[CHAIN, ("agentAddress", A), ("agentName", S), ("nonce", U)],
    },
    UserSignedType {
        action_type: "approveBuilderFee",
        primary_type: "HyperliquidTransaction:ApproveBuilderFee",
        fields: &[CHAIN, ("maxFeeRate", S), ("builder", A), ("nonce", U)],
    },
    UserSignedType {
        action_type: "usdClassTransfer",
        primary_type: "HyperliquidTransaction:UsdClassTransfer",
        fields: &[CHAIN, ("amount", S), ("toPerp", B), ("nonce", U)],
    },
    UserSignedType {
        action_type: "usdSend",
        primary_type: "HyperliquidTransaction:UsdSend",
        fields: &[CHAIN, ("destination", S), ("amount", S), ("time", U)],
    },
    UserSignedType {
        action_type: "spotSend",
        primary_type: "HyperliquidTransaction:SpotSend",
        fields: &[
            CHAIN,
            ("destination", S),
            ("token", S),
            ("amount", S),
            ("time", U),
        ],
    },
    UserSignedType {
        action_type: "withdraw3",
        primary_type: "HyperliquidTransaction:Withdraw",
        fields: &[CHAIN, ("destination", S), ("amount", S), ("time", U)],
    },
    UserSignedType {
        action_type: "sendAsset",
        primary_type: "HyperliquidTransaction:SendAsset",
        fields: &[
            CHAIN,
            ("destination", S),
            ("sourceDex", S),
            ("destinationDex", S),
            ("token", S),
            ("amount", S),
            ("fromSubAccount", S),
            ("nonce", U),
        ],
    },
    UserSignedType {
        action_type: "tokenDelegate",
        primary_type: "HyperliquidTransaction:TokenDelegate",
        fields: &[
            CHAIN,
            ("validator", A),
            ("wei", U),
            ("isUndelegate", B),
            ("nonce", U),
        ],
    },
    UserSignedType {
        action_type: "userDexAbstraction",
        primary_type: "HyperliquidTransaction:UserDexAbstraction",
        fields: &[CHAIN, ("user", A), ("enabled", B), ("nonce", U)],
    },
    UserSignedType {
        action_type: "userSetAbstraction",
        primary_type: "HyperliquidTransaction:UserSetAbstraction",
        fields: &[CHAIN, ("user", A), ("abstraction", S), ("nonce", U)],
    },
    UserSignedType {
        action_type: "convertToMultiSigUser",
        primary_type: "HyperliquidTransaction:ConvertToMultiSigUser",
        fields: &[CHAIN, ("signers", S), ("nonce", U)],
    },
];

/// Looks up the EIP-712 description for an action `type`, or `None` when that
/// type is not user-signed.
pub fn user_signed_type(action_type: &str) -> Option<&'static UserSignedType> {
    USER_SIGNED_TYPES
        .iter()
        .find(|t| t.action_type == action_type)
}

/// Which of the two signing schemes an action uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Scheme {
    /// Phantom-agent signing over the msgpack action hash (orders, cancels,
    /// leverage and every other trading action).
    L1,
    /// EIP-712 over the action's own fields (approvals and transfers).
    UserSigned,
}

/// The scheme used by an action `type`. Types that are not in
/// [`USER_SIGNED_TYPES`], including unknown ones, are L1.
pub fn scheme_for_action_type(action_type: &str) -> Scheme {
    if user_signed_type(action_type).is_some() {
        Scheme::UserSigned
    } else {
        Scheme::L1
    }
}

/// The `type` string of an action object.
pub fn action_type(action: &Value) -> Result<&str, SigningError> {
    action
        .as_object()
        .ok_or(SigningError::InvalidAction("action is not a JSON object"))?
        .get("type")
        .and_then(Value::as_str)
        .ok_or(SigningError::InvalidAction("action has no string `type`"))
}

/// The scheme used by an action object, read from its `type`.
pub fn action_scheme(action: &Value) -> Result<Scheme, SigningError> {
    action_type(action).map(scheme_for_action_type)
}

const DOMAIN_TYPE: &[u8] =
    b"EIP712Domain(string name,string version,uint256 chainId,address verifyingContract)";

/// Domain separator of `{name: "HyperliquidSignTransaction", version: "1",
/// chainId, verifyingContract: 0x0}` for a chain id given as a 32-byte
/// big-endian integer.
pub fn user_signed_domain_separator(chain_id: &[u8; 32]) -> [u8; 32] {
    let mut data = [0u8; 160];
    data[..32].copy_from_slice(&keccak256(DOMAIN_TYPE));
    data[32..64].copy_from_slice(&keccak256(b"HyperliquidSignTransaction"));
    data[64..96].copy_from_slice(&keccak256(b"1"));
    data[96..128].copy_from_slice(chain_id);
    // Last word stays zero: the verifying contract is the zero address.
    keccak256(&data)
}

pub(crate) fn encode_field(
    obj: &Map<String, Value>,
    action_type: &str,
    name: &str,
    ty: FieldType,
) -> Result<[u8; 32], SigningError> {
    let invalid = |expected| SigningError::InvalidField {
        field: name.to_owned(),
        expected,
    };
    let value = match obj.get(name) {
        Some(value) if !value.is_null() => value,
        // The Python SDK signs approveAgent with agentName "" and then removes
        // the key from the posted action when the agent has no name.
        _ if action_type == "approveAgent" && name == "agentName" => return Ok(keccak256(b"")),
        _ => return Err(SigningError::MissingField(name.to_owned())),
    };
    let mut word = [0u8; 32];
    match ty {
        FieldType::String => {
            word = keccak256(value.as_str().ok_or_else(|| invalid("string"))?.as_bytes());
        }
        FieldType::Address => {
            let text = value.as_str().ok_or_else(|| invalid("address"))?;
            let address = Address::parse_named(text, name).map_err(|_| invalid("address"))?;
            word[12..].copy_from_slice(address.as_bytes());
        }
        FieldType::Uint64 => {
            let n = value.as_u64().ok_or_else(|| invalid("uint64"))?;
            word[24..].copy_from_slice(&n.to_be_bytes());
        }
        FieldType::Bool => {
            word[31] = u8::from(value.as_bool().ok_or_else(|| invalid("bool"))?);
        }
    }
    Ok(word)
}

/// The pieces of the EIP-712 hash of a user-signed action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UserSignedDigest {
    /// The type description that was applied.
    pub ty: &'static UserSignedType,
    /// Domain separator, built from the action's `signatureChainId`.
    pub domain_separator: [u8; 32],
    /// Struct hash of the message fields.
    pub struct_hash: [u8; 32],
    /// The digest that is signed: `keccak256(0x19 0x01 ‖ domain ‖ struct)`.
    pub digest: [u8; 32],
}

/// Builds the EIP-712 hashes for a user-signed action from the action itself.
///
/// The domain chain id is read from `signatureChainId` (a hex string; any
/// chain is accepted) and `hyperliquidChain` is hashed exactly as sent, so
/// both mainnet- and testnet-signed actions verify. Keys that are not part of
/// the type (`type`, `signatureChainId`, extras) are ignored, and key order
/// does not matter.
pub fn user_signed_digest(action: &Value) -> Result<UserSignedDigest, SigningError> {
    let type_name = action_type(action)?;
    let ty = user_signed_type(type_name)
        .ok_or_else(|| SigningError::NotUserSigned(type_name.to_owned()))?;
    let obj = action
        .as_object()
        .ok_or(SigningError::InvalidAction("action is not a JSON object"))?;

    let chain_id = obj
        .get("signatureChainId")
        .ok_or_else(|| SigningError::MissingField("signatureChainId".to_owned()))?
        .as_str()
        .ok_or_else(|| SigningError::InvalidField {
            field: "signatureChainId".to_owned(),
            expected: "hex string",
        })?;
    let chain_id = parse_hex_u256(chain_id, "signatureChainId")?;
    let domain_separator = user_signed_domain_separator(&chain_id);

    let mut data = Vec::with_capacity(32 * (1 + ty.fields.len()));
    data.extend_from_slice(&keccak256(ty.encode_type().as_bytes()));
    for (name, field_type) in ty.fields {
        data.extend_from_slice(&encode_field(obj, type_name, name, *field_type)?);
    }
    let struct_hash = keccak256(&data);

    Ok(UserSignedDigest {
        ty,
        domain_separator,
        struct_hash,
        digest: crate::eip712_digest(&domain_separator, &struct_hash),
    })
}

/// Recovers the signer of a user-signed action.
pub fn recover_user_signed_signer(
    action: &Value,
    signature: &Signature,
) -> Result<Address, SigningError> {
    recover_address(&user_signed_digest(action)?.digest, signature)
}

/// Signs a user-signed action with a 32-byte private key.
///
/// The action must already contain `signatureChainId` and `hyperliquidChain`;
/// nothing is added or defaulted.
pub fn sign_user_signed_action(
    private_key: &[u8; 32],
    action: &Value,
) -> Result<Signature, SigningError> {
    sign_digest(private_key, &user_signed_digest(action)?.digest)
}
