//! `POST /exchange`: the signed request envelope, every action, and the response shapes.
//!
//! Actions come in two families that are signed differently, so they are separate enums:
//! [`L1Action`] (msgpack-hashed; struct field order here is the canonical hash order, and optional
//! keys are omitted when unused) and [`UserSignedAction`] (EIP-712 typed data). Strings that the
//! signature covers (prices, sizes, cloids, builder addresses) are kept exactly as received.

use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use serde_json::Value;

use crate::common::{Unverified, is_false};
use crate::num::{ActionNum, Num};

/// The `{r, s, v}` signature object.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Signature {
    /// `0x` hex; may be shorter than 64 digits (leading zeros dropped by some clients).
    pub r: String,
    /// `0x` hex; may be shorter than 64 digits.
    pub s: String,
    /// Recovery id, 27 or 28.
    pub v: u64,
}

/// The body of `POST /exchange`.
///
/// Keys are parsed in any order. `vaultAddress` and `expiresAfter` may be absent or `null`; both
/// are written as `null` when unset, as the Python SDK does.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExchangeRequest {
    /// The action to execute.
    pub action: Action,
    /// Client nonce, normally the current time in ms.
    pub nonce: u64,
    /// Signature over the action.
    pub signature: Signature,
    /// Vault or sub-account being traded for.
    #[serde(default)]
    pub vault_address: Option<String>,
    /// Time in ms after which the action must be rejected.
    #[serde(default)]
    pub expires_after: Option<u64>,
}

/// Any action, tagged by `action.type`. An unknown `type` fails to deserialize.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum Action {
    /// Signed with the msgpack "phantom agent" scheme.
    L1(L1Action),
    /// Signed as human-readable EIP-712 typed data.
    UserSigned(UserSignedAction),
}

impl Action {
    /// The `type` string of the action.
    pub fn type_name(&self) -> &'static str {
        match self {
            Action::L1(a) => a.type_name(),
            Action::UserSigned(a) => a.type_name(),
        }
    }
}

impl<'de> Deserialize<'de> for Action {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let v = Value::deserialize(d)?;
        let user_signed =
            UserSignedAction::TYPES.contains(&action_type(&v).map_err(de::Error::custom)?);
        if user_signed {
            UserSignedAction::from_value(v)
                .map(Action::UserSigned)
                .map_err(de::Error::custom)
        } else {
            L1Action::deserialize(v)
                .map(Action::L1)
                .map_err(de::Error::custom)
        }
    }
}

fn action_type(v: &Value) -> Result<&str, &'static str> {
    v.get("type")
        .and_then(Value::as_str)
        .ok_or("action has no string `type`")
}

// ---------------------------------------------------------------------------------------------
// L1 actions
// ---------------------------------------------------------------------------------------------

/// Time in force of a limit order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Tif {
    /// Add liquidity only (post-only).
    Alo,
    /// Immediate or cancel.
    Ioc,
    /// Good till cancelled.
    Gtc,
    /// What Hyperliquid's own web UI sends for a market order. It reaches the server through the
    /// same `/exchange` endpoint as every other client, so the wire type must accept it (an
    /// unknown tif such as `"Foo"` is a 422, testnet capture 07). Responses then show
    /// `orderType: "Market"` (`trading-rules.md` 2.1). Neither official SDK sends it.
    FrontendMarket,
}

/// Which side of a bracket a trigger order is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Tpsl {
    /// Take profit.
    Tp,
    /// Stop loss.
    Sl,
}

/// The `t` object of an order: exactly one of `limit` or `trigger`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum OrderTypeWire {
    /// A limit order.
    Limit {
        /// Time in force.
        tif: Tif,
    },
    /// A trigger (TP/SL) order. Key order `isMarket, triggerPx, tpsl`.
    Trigger {
        /// Execute as a market order once triggered.
        is_market: bool,
        /// Trigger price.
        #[serde(deserialize_with = "non_negative")]
        trigger_px: ActionNum,
        /// Take profit or stop loss.
        tpsl: Tpsl,
    },
}

/// One order as signed. Key order `a, b, p, s, r, t, c`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrderWire {
    /// Asset id.
    pub a: u32,
    /// `true` to buy.
    pub b: bool,
    /// Limit price. A negative value fails to deserialize (testnet: 422).
    #[serde(deserialize_with = "non_negative")]
    pub p: ActionNum,
    /// Size in base units; `"0"` on a position TP/SL. A negative value fails to deserialize
    /// (testnet capture 32: 422).
    #[serde(deserialize_with = "non_negative")]
    pub s: ActionNum,
    /// Reduce-only.
    pub r: bool,
    /// Order type.
    pub t: OrderTypeWire,
    /// Client order id, `0x` + 32 hex; omitted when unset. Anything else fails to deserialize
    /// (testnet capture 33: 422). Kept verbatim; [`L1Action::canonical`] lowercases it.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "optional_cloid"
    )]
    pub c: Option<String>,
}

/// How the orders of one action relate to each other.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Grouping {
    /// Independent orders.
    #[default]
    Na,
    /// A parent order followed by its TP/SL children.
    NormalTpsl,
    /// TP/SL orders attached to the whole position.
    PositionTpsl,
    /// Independent orders paying a priority fee, `{"p": N}` on the wire with rate `N / 1e8`
    /// (Hyperliquid docs, "Priority fees"). Allowed when every order is IOC or every order is a
    /// non-reduce-only ALO.
    Priority(u64),
}

impl Serialize for Grouping {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Na => s.serialize_str("na"),
            Self::NormalTpsl => s.serialize_str("normalTpsl"),
            Self::PositionTpsl => s.serialize_str("positionTpsl"),
            Self::Priority(p) => {
                let mut m = s.serialize_map(Some(1))?;
                m.serialize_entry("p", p)?;
                m.end()
            }
        }
    }
}

impl<'de> Deserialize<'de> for Grouping {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Wire {
            Name(String),
            Priority { p: u64 },
        }
        match Wire::deserialize(d)? {
            Wire::Name(n) => match n.as_str() {
                "na" => Ok(Self::Na),
                "normalTpsl" => Ok(Self::NormalTpsl),
                "positionTpsl" => Ok(Self::PositionTpsl),
                other => Err(de::Error::unknown_variant(
                    other,
                    &["na", "normalTpsl", "positionTpsl", "{\"p\": N}"],
                )),
            },
            Wire::Priority { p } => Ok(Self::Priority(p)),
        }
    }
}

/// A sub-builder share inside [`BuilderWire`] (docs only).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubBuilderWire {
    /// Sub-builder address.
    pub b: String,
    /// Share in units of 0.001%.
    pub s: u64,
}

/// The optional `builder` object of an order action.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuilderWire {
    /// Builder address: `0x` + 40 hex, anything else fails to deserialize. Kept verbatim;
    /// [`L1Action::canonical`] lowercases it (the Python SDK lowercases it before signing).
    #[serde(deserialize_with = "address")]
    pub b: String,
    /// Fee in tenths of a basis point.
    pub f: u64,
    /// Up to 5 sub-builders; omitted when unused. Position in the hash order is unverified.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub s: Option<Vec<SubBuilderWire>>,
}

/// `order`: place one or more orders.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrderAction {
    /// The orders, in request order.
    pub orders: Vec<OrderWire>,
    /// Grouping of the batch. Defaults to `na` when absent, as Hyperliquid does (testnet capture
    /// 34: no 422, and the defaulted key is part of the hashed action).
    #[serde(default)]
    pub grouping: Grouping,
    /// Builder fee; omitted when unused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub builder: Option<BuilderWire>,
}

/// One cancel by order id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CancelWire {
    /// Asset id.
    pub a: u32,
    /// Order id.
    pub o: u64,
}

/// `cancel`: cancel orders by order id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CancelAction {
    /// The cancels, in request order.
    pub cancels: Vec<CancelWire>,
    /// "Fast" flag; omitted when false.
    #[serde(default, skip_serializing_if = "is_false")]
    pub f: bool,
}

/// One cancel by client order id. Note the long key names, unlike [`CancelWire`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CancelByCloidWire {
    /// Asset id.
    pub asset: u32,
    /// Client order id, `0x` + 32 hex; kept verbatim.
    #[serde(deserialize_with = "cloid")]
    pub cloid: String,
}

/// `cancelByCloid`: cancel orders by client order id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CancelByCloidAction {
    /// The cancels, in request order.
    pub cancels: Vec<CancelByCloidWire>,
    /// "Fast" flag; omitted when false.
    #[serde(default, skip_serializing_if = "is_false")]
    pub f: bool,
}

/// The order a modify targets: an order id (number) or a client order id (string, verbatim).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
#[serde(untagged)]
pub enum ModifyOid {
    /// Exchange order id.
    Oid(u64),
    /// Client order id, `0x` + 32 hex.
    Cloid(String),
}

impl<'de> Deserialize<'de> for ModifyOid {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        match Value::deserialize(d)? {
            Value::Number(n) => n
                .as_u64()
                .map(ModifyOid::Oid)
                .ok_or_else(|| de::Error::custom("oid is not a u64")),
            Value::String(s) if is_cloid(&s) => Ok(ModifyOid::Cloid(s)),
            _ => Err(de::Error::custom("oid is neither an order id nor a cloid")),
        }
    }
}

/// `0x` followed by exactly `digits` hex digits (either case).
fn is_hex_of(s: &str, digits: usize) -> bool {
    s.strip_prefix("0x")
        .is_some_and(|h| h.len() == digits && h.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// Whether `s` is a client order id: `0x` + 32 hex digits.
pub fn is_cloid(s: &str) -> bool {
    is_hex_of(s, 32)
}

fn cloid<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    let s = String::deserialize(d)?;
    if is_cloid(&s) {
        Ok(s)
    } else {
        Err(de::Error::custom(
            "cloid must be 0x followed by 32 hex digits",
        ))
    }
}

fn optional_cloid<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    match Option::<String>::deserialize(d)? {
        Some(s) if !is_cloid(&s) => Err(de::Error::custom(
            "cloid must be 0x followed by 32 hex digits",
        )),
        other => Ok(other),
    }
}

fn address<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    let s = String::deserialize(d)?;
    if is_hex_of(&s, 40) {
        Ok(s)
    } else {
        Err(de::Error::custom(
            "address must be 0x followed by 40 hex digits",
        ))
    }
}

/// A price or size that may not be negative. `"-0"` is zero and passes (`float_to_wire(-0.0)`
/// in the Python SDK prints it, `exchange.md` 10).
fn non_negative<'de, D: Deserializer<'de>>(d: D) -> Result<ActionNum, D::Error> {
    let n = ActionNum::deserialize(d)?;
    if n.value().is_sign_negative() && !n.value().is_zero() {
        return Err(de::Error::custom("negative number"));
    }
    Ok(n)
}

/// `modify`, and one element of `batchModify.modifies`. Key order `oid, order`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModifyWire {
    /// Order to replace.
    pub oid: ModifyOid,
    /// The replacement order.
    pub order: OrderWire,
    /// `always_place`; omitted when false.
    #[serde(default, skip_serializing_if = "is_false")]
    pub a: bool,
}

/// `batchModify`: replace several orders.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchModifyAction {
    /// The modifies, in request order.
    pub modifies: Vec<ModifyWire>,
}

/// The `twap` object of a `twapOrder` action.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TwapWire {
    /// Asset id.
    pub a: u32,
    /// `true` to buy.
    pub b: bool,
    /// Total size.
    pub s: ActionNum,
    /// Reduce-only.
    pub r: bool,
    /// Duration in minutes.
    pub m: u64,
    /// Randomize slice timing.
    pub t: bool,
}

/// How far a trailing stop trails: a percent string such as `"1.234%"`, or a price distance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Retracement {
    /// Percent string with a `%` sign.
    Pct(String),
    /// Absolute price distance.
    Px(ActionNum),
}

/// The legacy class transfer body sent by the Rust SDK inside `spotUser`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClassTransferWire {
    /// USD x 1e6.
    pub usdc: u64,
    /// `true` = spot to perp.
    pub to_perp: bool,
}

/// `userOutcome.splitOutcome`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SplitOutcomeWire {
    /// Outcome id.
    pub outcome: u64,
    /// Shares of each side.
    pub amount: ActionNum,
}

/// `userOutcome.mergeOutcome`; `amount: null` merges every pair held.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeOutcomeWire {
    /// Outcome id.
    pub outcome: u64,
    /// Pairs to merge.
    #[serde(default)]
    pub amount: Option<ActionNum>,
}

/// `userOutcome.negateOutcome`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NegateOutcomeWire {
    /// Question id.
    pub question: u64,
    /// The named outcome whose No shares are burnt.
    pub outcome: u64,
    /// Shares.
    pub amount: ActionNum,
}

/// `userOutcome.mergeQuestion`; `amount: null` merges every complete set held.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeQuestionWire {
    /// Question id.
    pub question: u64,
    /// Sets to merge.
    #[serde(default)]
    pub amount: Option<ActionNum>,
}

/// Actions signed with the msgpack "phantom agent" scheme. Serializes with `type` first, then
/// the fields in canonical hash order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum L1Action {
    /// Place orders.
    Order(OrderAction),
    /// Cancel by order id.
    Cancel(CancelAction),
    /// Cancel by client order id.
    CancelByCloid(CancelByCloidAction),
    /// Replace one order.
    Modify(ModifyWire),
    /// Replace several orders.
    BatchModify(BatchModifyAction),
    /// Schedule (or, with no time, unschedule) a cancel of all open orders.
    ScheduleCancel {
        /// When to cancel, ms; omitted to remove the schedule.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        time: Option<u64>,
    },
    /// Set leverage and margin mode for an asset.
    UpdateLeverage {
        /// Asset id.
        asset: u32,
        /// `true` for cross margin.
        is_cross: bool,
        /// Leverage multiple.
        leverage: u32,
    },
    /// Add or remove isolated margin.
    UpdateIsolatedMargin {
        /// Asset id.
        asset: u32,
        /// Ignored until hedge mode exists; SDKs send `true`.
        is_buy: bool,
        /// Signed USD x 1e6; negative removes margin.
        ntli: i64,
    },
    /// Top up isolated margin to reach a target leverage (docs only).
    TopUpIsolatedOnlyMargin {
        /// Asset id.
        asset: u32,
        /// Target leverage; JSON type unverified, so kept opaque.
        leverage: Unverified,
    },
    /// Does nothing except consume the nonce.
    Noop,
    /// Start a TWAP order.
    TwapOrder {
        /// The TWAP parameters.
        twap: TwapWire,
    },
    /// Cancel a TWAP order.
    TwapCancel {
        /// Asset id.
        a: u32,
        /// TWAP id.
        t: u64,
    },
    /// Place a trailing stop.
    TrailingStop {
        /// Asset id.
        asset: u32,
        /// `true` to buy.
        is_buy: bool,
        /// Size.
        sz: ActionNum,
        /// Reduce-only.
        reduce_only: bool,
        /// Trailing distance.
        retracement: Retracement,
        /// Price at which trailing starts; `null` to start immediately.
        activation_px: Option<ActionNum>,
    },
    /// HIP-4 share conversion: exactly one of the four fields is set. Field names and order
    /// follow `chainstacklabs/hyperliquid-hip-4` (`hl4/outcome_actions.py`), which signs them as
    /// L1 actions.
    UserOutcome {
        /// Lock USDC, mint a Yes and a No share.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        split_outcome: Option<SplitOutcomeWire>,
        /// Burn Yes and No pairs into USDC.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        merge_outcome: Option<MergeOutcomeWire>,
        /// Burn No of one named leg, mint Yes of every other leg.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        negate_outcome: Option<NegateOutcomeWire>,
        /// Burn a complete Yes set of a question into USDC.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        merge_question: Option<MergeQuestionWire>,
    },
    /// Buy extra request weight.
    ReserveRequestWeight {
        /// Weight to reserve.
        weight: u64,
        /// Omitted (and skipped in hashing) when unset; value type unverified.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        destination: Option<Unverified>,
    },
    /// Set the referral code used by the account.
    SetReferrer {
        /// Referral code.
        code: String,
    },
    /// `userSetAbstraction` signed by an agent: `"i"` disabled, `"u"` unified account, `"p"`
    /// portfolio margin (TypeScript SDK `agentSetAbstraction`).
    AgentSetAbstraction {
        /// `"i"`, `"u"` or `"p"`.
        abstraction: String,
    },
    /// `sendAsset` signed by an agent (TypeScript SDK `agentSendAsset`), fields in its order.
    AgentSendAsset {
        /// Destination address, verbatim.
        destination: String,
        /// Source dex name (`""` = first perp dex, `"spot"` = spot).
        source_dex: String,
        /// Destination dex name.
        destination_dex: String,
        /// Token, `NAME:0x…`.
        token: String,
        /// Amount as the client printed it.
        amount: String,
        /// Sub-account to send from; omitted (and skipped in hashing) when unset.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from_sub_account: Option<String>,
        /// The envelope nonce, repeated.
        nonce: u64,
    },
    /// Public display name, at most 20 characters.
    SetDisplayName {
        /// The name.
        display_name: String,
    },
    /// Create a referral code for others to use.
    RegisterReferrer {
        /// The code, 1 to 20 characters.
        code: String,
    },
    /// Create a sub-account.
    CreateSubAccount {
        /// Sub-account name.
        name: String,
    },
    /// Move USDC to or from a sub-account.
    SubAccountTransfer {
        /// Sub-account address.
        sub_account_user: String,
        /// `true` = master to sub-account.
        is_deposit: bool,
        /// USD x 1e6.
        usd: u64,
    },
    /// Move a spot token to or from a sub-account.
    SubAccountSpotTransfer {
        /// Sub-account address.
        sub_account_user: String,
        /// `true` = master to sub-account.
        is_deposit: bool,
        /// Token, `NAME:0x…`.
        token: String,
        /// Amount as the client printed it.
        amount: String,
    },
    /// Rename a sub-account. Not in the official docs or the Python SDK; shape from the
    /// `nktkas/hyperliquid` TypeScript SDK (`subAccountModify.ts`), which tests it on testnet.
    SubAccountModify {
        /// Sub-account address.
        sub_account_user: String,
        /// New name.
        name: String,
    },
    /// Deposit to or withdraw from a vault.
    VaultTransfer {
        /// Vault address.
        vault_address: String,
        /// `true` to deposit.
        is_deposit: bool,
        /// USD x 1e6.
        usd: u64,
    },
    /// Create a vault. Field order of the `nktkas/hyperliquid` SDK's schema, which signs it as
    /// an L1 action.
    CreateVault {
        /// 3 to 50 characters.
        name: String,
        /// 10 to 250 characters.
        description: String,
        /// The leader's first deposit, USD x 1e6 (at least 100 USD).
        initial_usd: u64,
        /// The client's nonce, repeated inside the action.
        nonce: u64,
    },
    /// Change a vault's settings (leader only). The SDK sends `null` for a setting kept.
    VaultModify {
        /// Vault address.
        vault_address: String,
        /// Whether others may deposit.
        #[serde(default)]
        allow_deposits: Option<bool>,
        /// Close positions proportionally on withdrawals.
        #[serde(default)]
        always_close_on_withdraw: Option<bool>,
    },
    /// Pay USD out of a vault to its holders (leader only).
    VaultDistribute {
        /// Vault address.
        vault_address: String,
        /// USD x 1e6.
        usd: u64,
    },
    /// Claim referral rewards.
    ClaimRewards,
    /// Switch the account's EVM block size.
    EvmUserModify {
        /// Use big blocks.
        using_big_blocks: bool,
    },
    /// Legacy spot/perp class transfer still sent by the Rust SDK.
    SpotUser {
        /// The transfer.
        class_transfer: ClassTransferWire,
    },
}

impl OrderWire {
    fn canonicalize(&mut self) {
        self.p = self.p.canonical();
        self.s = self.s.canonical();
        if let OrderTypeWire::Trigger { trigger_px, .. } = &mut self.t {
            *trigger_px = trigger_px.canonical();
        }
        if let Some(c) = &mut self.c {
            c.make_ascii_lowercase();
        }
    }
}

impl ModifyWire {
    fn canonicalize(&mut self) {
        if let ModifyOid::Cloid(c) = &mut self.oid {
            c.make_ascii_lowercase();
        }
        self.order.canonicalize();
    }
}

impl L1Action {
    /// The action as Hyperliquid re-serializes it before hashing.
    ///
    /// The server does not hash the bytes it received: it parses the action into typed structs
    /// and hashes their serialization (`exchange.md` 4.2, confirmed by testnet captures 21 and
    /// 34). So defaults are filled in (`grouping: "na"` when absent), keys come out in the
    /// canonical order of the struct declarations, optional keys that are unset or false are
    /// dropped (`c`, `builder`, cancel `f`, modify `a`), and parsed values are printed back in
    /// their canonical form:
    ///
    /// - prices and sizes without trailing zeros, trailing point or exponent (`"50000.0"` ->
    ///   `"50000"`, `"1e-05"` -> `"0.00001"`, `"-0"` -> `"0"`), see [`ActionNum::canonical`];
    /// - hex values (cloids, the builder address) in lower case, as a parsed byte string prints.
    ///
    /// A client that signed non-canonical text therefore recovers to a different address, as on
    /// Hyperliquid. Every official SDK already signs this form, so their signatures still match.
    pub fn canonical(&self) -> L1Action {
        let mut a = self.clone();
        match &mut a {
            L1Action::Order(o) => {
                o.orders.iter_mut().for_each(OrderWire::canonicalize);
                if let Some(b) = &mut o.builder {
                    b.b.make_ascii_lowercase();
                    for sub in b.s.iter_mut().flatten() {
                        sub.b.make_ascii_lowercase();
                    }
                }
            }
            L1Action::CancelByCloid(c) => {
                for c in &mut c.cancels {
                    c.cloid.make_ascii_lowercase();
                }
            }
            L1Action::Modify(m) => m.canonicalize(),
            L1Action::BatchModify(b) => b.modifies.iter_mut().for_each(ModifyWire::canonicalize),
            L1Action::TwapOrder { twap } => twap.s = twap.s.canonical(),
            L1Action::TrailingStop {
                sz,
                retracement,
                activation_px,
                ..
            } => {
                *sz = sz.canonical();
                if let Retracement::Px(px) = retracement {
                    *px = px.canonical();
                }
                if let Some(px) = activation_px {
                    *px = px.canonical();
                }
            }
            // The node lowercases embedded addresses before hashing: on testnet a
            // `vaultTransfer` or `subAccountTransfer` signed over a checksummed address recovers
            // to an unrelated signer (hyperliquid-python-sdk issue 339). Hashing the lowercase
            // form here makes such a request fail on paper as it does live.
            L1Action::VaultTransfer { vault_address, .. }
            | L1Action::VaultModify { vault_address, .. }
            | L1Action::VaultDistribute { vault_address, .. } => {
                vault_address.make_ascii_lowercase();
            }
            L1Action::SubAccountTransfer {
                sub_account_user, ..
            }
            | L1Action::SubAccountSpotTransfer {
                sub_account_user, ..
            }
            | L1Action::SubAccountModify {
                sub_account_user, ..
            } => sub_account_user.make_ascii_lowercase(),
            _ => {}
        }
        a
    }

    /// The `type` string of the action.
    pub fn type_name(&self) -> &'static str {
        match self {
            L1Action::Order(_) => "order",
            L1Action::Cancel(_) => "cancel",
            L1Action::CancelByCloid(_) => "cancelByCloid",
            L1Action::Modify(_) => "modify",
            L1Action::BatchModify(_) => "batchModify",
            L1Action::ScheduleCancel { .. } => "scheduleCancel",
            L1Action::UpdateLeverage { .. } => "updateLeverage",
            L1Action::UpdateIsolatedMargin { .. } => "updateIsolatedMargin",
            L1Action::TopUpIsolatedOnlyMargin { .. } => "topUpIsolatedOnlyMargin",
            L1Action::Noop => "noop",
            L1Action::TwapOrder { .. } => "twapOrder",
            L1Action::TwapCancel { .. } => "twapCancel",
            L1Action::TrailingStop { .. } => "trailingStop",
            L1Action::UserOutcome { .. } => "userOutcome",
            L1Action::ReserveRequestWeight { .. } => "reserveRequestWeight",
            L1Action::SetReferrer { .. } => "setReferrer",
            L1Action::AgentSetAbstraction { .. } => "agentSetAbstraction",
            L1Action::AgentSendAsset { .. } => "agentSendAsset",
            L1Action::SetDisplayName { .. } => "setDisplayName",
            L1Action::RegisterReferrer { .. } => "registerReferrer",
            L1Action::CreateSubAccount { .. } => "createSubAccount",
            L1Action::SubAccountTransfer { .. } => "subAccountTransfer",
            L1Action::SubAccountSpotTransfer { .. } => "subAccountSpotTransfer",
            L1Action::SubAccountModify { .. } => "subAccountModify",
            L1Action::VaultTransfer { .. } => "vaultTransfer",
            L1Action::CreateVault { .. } => "createVault",
            L1Action::VaultModify { .. } => "vaultModify",
            L1Action::VaultDistribute { .. } => "vaultDistribute",
            L1Action::ClaimRewards => "claimRewards",
            L1Action::EvmUserModify { .. } => "evmUserModify",
            L1Action::SpotUser { .. } => "spotUser",
        }
    }
}

// ---------------------------------------------------------------------------------------------
// User-signed actions
// ---------------------------------------------------------------------------------------------

/// `usdClassTransfer`: move USDC between spot and perp balances.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsdClassTransfer {
    /// Amount as the client printed it (`"100.0"`), optionally followed by
    /// `" subaccount:0x…"`. The whole string is signed, so it is kept verbatim.
    pub amount: String,
    /// `true` = spot to perp.
    pub to_perp: bool,
    /// Must equal the envelope nonce.
    pub nonce: u64,
    /// EIP-712 domain chain id as hex, e.g. `"0x66eee"`.
    pub signature_chain_id: String,
    /// `"Mainnet"` or `"Testnet"`.
    pub hyperliquid_chain: String,
}

/// `userSetAbstraction`: switch the account between standard (`"disabled"`), unified
/// (`"unifiedAccount"`) and portfolio margin (`"portfolioMargin"`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserSetAbstraction {
    /// The account being switched; must be the signer.
    pub user: String,
    /// `"disabled"`, `"unifiedAccount"` or `"portfolioMargin"`.
    pub abstraction: String,
    /// Must equal the envelope nonce.
    pub nonce: u64,
    /// EIP-712 domain chain id as hex.
    pub signature_chain_id: String,
    /// `"Mainnet"` or `"Testnet"`.
    pub hyperliquid_chain: String,
}

/// `approveAgent`: authorise an API wallet.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApproveAgent {
    /// Agent address, in whatever case the client sent (the Python SDK sends it checksummed).
    pub agent_address: String,
    /// Agent name; the key is omitted for an unnamed agent.
    #[serde(default)]
    pub agent_name: Option<String>,
    /// Must equal the envelope nonce.
    pub nonce: u64,
    /// EIP-712 domain chain id as hex.
    pub signature_chain_id: String,
    /// `"Mainnet"` or `"Testnet"`.
    pub hyperliquid_chain: String,
}

/// `approveBuilderFee`: cap the fee a builder may charge.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApproveBuilderFee {
    /// Percent string with a `%` sign, e.g. `"0.001%"`.
    pub max_fee_rate: String,
    /// Builder address.
    pub builder: String,
    /// Must equal the envelope nonce.
    pub nonce: u64,
    /// EIP-712 domain chain id as hex.
    pub signature_chain_id: String,
    /// `"Mainnet"` or `"Testnet"`.
    pub hyperliquid_chain: String,
}

/// `usdSend` and `withdraw3`: send or withdraw USDC.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsdTransfer {
    /// Destination address; signed as text, so kept verbatim.
    pub destination: String,
    /// Amount as the client printed it.
    pub amount: String,
    /// Must equal the envelope nonce.
    pub time: u64,
    /// EIP-712 domain chain id as hex.
    pub signature_chain_id: String,
    /// `"Mainnet"` or `"Testnet"`.
    pub hyperliquid_chain: String,
}

/// `spotSend`: send a spot token.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpotSend {
    /// Destination address, verbatim.
    pub destination: String,
    /// Amount as the client printed it.
    pub amount: String,
    /// Token, `NAME:0x…`.
    pub token: String,
    /// Must equal the envelope nonce.
    pub time: u64,
    /// EIP-712 domain chain id as hex.
    pub signature_chain_id: String,
    /// `"Mainnet"` or `"Testnet"`.
    pub hyperliquid_chain: String,
}

/// `sendAsset`: move a token between dexes, sub-accounts or users.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SendAsset {
    /// Destination address, verbatim.
    pub destination: String,
    /// Source dex name (`""` = first perp dex, `"spot"` = spot).
    pub source_dex: String,
    /// Destination dex name.
    pub destination_dex: String,
    /// Token, `NAME:0x…`.
    pub token: String,
    /// Amount as the client printed it.
    pub amount: String,
    /// Sub-account to send from, or `""`.
    pub from_sub_account: String,
    /// Must equal the envelope nonce.
    pub nonce: u64,
    /// EIP-712 domain chain id as hex.
    pub signature_chain_id: String,
    /// `"Mainnet"` or `"Testnet"`.
    pub hyperliquid_chain: String,
}

/// Actions signed as EIP-712 typed data by the master key.
///
/// Serializes in the Python SDK's key order, which for some actions puts `type` in the middle.
/// Key order does not affect these signatures.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UserSignedAction {
    /// Move USDC between spot and perp.
    UsdClassTransfer(UsdClassTransfer),
    /// Authorise an API wallet.
    ApproveAgent(ApproveAgent),
    /// Cap a builder's fee.
    ApproveBuilderFee(ApproveBuilderFee),
    /// Send USDC to another user.
    UsdSend(UsdTransfer),
    /// Withdraw USDC to the bridge.
    Withdraw3(UsdTransfer),
    /// Send a spot token.
    SpotSend(SpotSend),
    /// Move a token between dexes, sub-accounts or users.
    SendAsset(SendAsset),
    /// Switch account mode.
    UserSetAbstraction(UserSetAbstraction),
}

impl UserSignedAction {
    /// The `type` strings this enum covers.
    pub const TYPES: [&'static str; 8] = [
        "usdClassTransfer",
        "approveAgent",
        "approveBuilderFee",
        "usdSend",
        "withdraw3",
        "spotSend",
        "sendAsset",
        "userSetAbstraction",
    ];

    /// The `type` string of the action.
    pub fn type_name(&self) -> &'static str {
        match self {
            UserSignedAction::UsdClassTransfer(_) => "usdClassTransfer",
            UserSignedAction::ApproveAgent(_) => "approveAgent",
            UserSignedAction::ApproveBuilderFee(_) => "approveBuilderFee",
            UserSignedAction::UsdSend(_) => "usdSend",
            UserSignedAction::Withdraw3(_) => "withdraw3",
            UserSignedAction::SpotSend(_) => "spotSend",
            UserSignedAction::SendAsset(_) => "sendAsset",
            UserSignedAction::UserSetAbstraction(_) => "userSetAbstraction",
        }
    }

    /// The `signatureChainId` hex string (the EIP-712 domain chain id).
    pub fn signature_chain_id(&self) -> &str {
        match self {
            UserSignedAction::UsdClassTransfer(a) => &a.signature_chain_id,
            UserSignedAction::ApproveAgent(a) => &a.signature_chain_id,
            UserSignedAction::ApproveBuilderFee(a) => &a.signature_chain_id,
            UserSignedAction::UsdSend(a) | UserSignedAction::Withdraw3(a) => &a.signature_chain_id,
            UserSignedAction::SpotSend(a) => &a.signature_chain_id,
            UserSignedAction::SendAsset(a) => &a.signature_chain_id,
            UserSignedAction::UserSetAbstraction(a) => &a.signature_chain_id,
        }
    }

    /// The `hyperliquidChain` string, `"Mainnet"` or `"Testnet"`.
    pub fn hyperliquid_chain(&self) -> &str {
        match self {
            UserSignedAction::UsdClassTransfer(a) => &a.hyperliquid_chain,
            UserSignedAction::ApproveAgent(a) => &a.hyperliquid_chain,
            UserSignedAction::ApproveBuilderFee(a) => &a.hyperliquid_chain,
            UserSignedAction::UsdSend(a) | UserSignedAction::Withdraw3(a) => &a.hyperliquid_chain,
            UserSignedAction::SpotSend(a) => &a.hyperliquid_chain,
            UserSignedAction::SendAsset(a) => &a.hyperliquid_chain,
            UserSignedAction::UserSetAbstraction(a) => &a.hyperliquid_chain,
        }
    }

    fn from_value(v: Value) -> Result<Self, String> {
        use serde_json::from_value as fv;
        let ty = action_type(&v)?.to_owned();
        match ty.as_str() {
            "usdClassTransfer" => fv(v).map(Self::UsdClassTransfer),
            "approveAgent" => fv(v).map(Self::ApproveAgent),
            "approveBuilderFee" => fv(v).map(Self::ApproveBuilderFee),
            "usdSend" => fv(v).map(Self::UsdSend),
            "withdraw3" => fv(v).map(Self::Withdraw3),
            "spotSend" => fv(v).map(Self::SpotSend),
            "sendAsset" => fv(v).map(Self::SendAsset),
            "userSetAbstraction" => fv(v).map(Self::UserSetAbstraction),
            other => return Err(format!("not a user-signed action type: {other:?}")),
        }
        .map_err(|e| format!("{ty}: {e}"))
    }
}

impl<'de> Deserialize<'de> for UserSignedAction {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Self::from_value(Value::deserialize(d)?).map_err(de::Error::custom)
    }
}

impl Serialize for UserSignedAction {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let ty = self.type_name();
        let mut m = s.serialize_map(None)?;
        match self {
            UserSignedAction::UsdClassTransfer(a) => {
                m.serialize_entry("type", ty)?;
                m.serialize_entry("amount", &a.amount)?;
                m.serialize_entry("toPerp", &a.to_perp)?;
                m.serialize_entry("nonce", &a.nonce)?;
            }
            UserSignedAction::ApproveAgent(a) => {
                m.serialize_entry("type", ty)?;
                m.serialize_entry("agentAddress", &a.agent_address)?;
                if let Some(name) = &a.agent_name {
                    m.serialize_entry("agentName", name)?;
                }
                m.serialize_entry("nonce", &a.nonce)?;
            }
            UserSignedAction::ApproveBuilderFee(a) => {
                m.serialize_entry("maxFeeRate", &a.max_fee_rate)?;
                m.serialize_entry("builder", &a.builder)?;
                m.serialize_entry("nonce", &a.nonce)?;
                m.serialize_entry("type", ty)?;
            }
            UserSignedAction::UsdSend(a) | UserSignedAction::Withdraw3(a) => {
                m.serialize_entry("destination", &a.destination)?;
                m.serialize_entry("amount", &a.amount)?;
                m.serialize_entry("time", &a.time)?;
                m.serialize_entry("type", ty)?;
            }
            UserSignedAction::SpotSend(a) => {
                m.serialize_entry("destination", &a.destination)?;
                m.serialize_entry("amount", &a.amount)?;
                m.serialize_entry("token", &a.token)?;
                m.serialize_entry("time", &a.time)?;
                m.serialize_entry("type", ty)?;
            }
            UserSignedAction::SendAsset(a) => {
                m.serialize_entry("type", ty)?;
                m.serialize_entry("destination", &a.destination)?;
                m.serialize_entry("sourceDex", &a.source_dex)?;
                m.serialize_entry("destinationDex", &a.destination_dex)?;
                m.serialize_entry("token", &a.token)?;
                m.serialize_entry("amount", &a.amount)?;
                m.serialize_entry("fromSubAccount", &a.from_sub_account)?;
                m.serialize_entry("nonce", &a.nonce)?;
            }
            UserSignedAction::UserSetAbstraction(a) => {
                m.serialize_entry("type", ty)?;
                m.serialize_entry("user", &a.user)?;
                m.serialize_entry("abstraction", &a.abstraction)?;
                m.serialize_entry("nonce", &a.nonce)?;
            }
        }
        m.serialize_entry("signatureChainId", self.signature_chain_id())?;
        m.serialize_entry("hyperliquidChain", self.hyperliquid_chain())?;
        m.end()
    }
}

// ---------------------------------------------------------------------------------------------
// Responses
// ---------------------------------------------------------------------------------------------

/// One entry of `data.statuses`: a bare string or a single-key object. This is exactly the set
/// the Rust SDK can parse; an entry outside it breaks that client.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum ActionStatus {
    /// `"success"`: a cancel went through.
    Success,
    /// `"waitingForFill"`: a bracket child whose parent has not filled.
    WaitingForFill,
    /// `"waitingForTrigger"`: an accepted trigger order not on the book.
    WaitingForTrigger,
    /// `{"error": "..."}`: this order or cancel was rejected.
    Error(String),
    /// `{"resting": {"oid": …}}`: the order is on the book.
    Resting {
        /// Order id.
        oid: u64,
        /// Client order id, when the order had one (unverified; omitted when unset).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cloid: Option<String>,
    },
    /// `{"filled": {"totalSz", "avgPx", "oid"}}`: filled immediately, fully or partly.
    Filled {
        /// Size filled.
        total_sz: Num,
        /// Average fill price.
        avg_px: Num,
        /// Order id.
        oid: u64,
        /// Client order id, when the order had one (unverified; omitted when unset).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cloid: Option<String>,
    },
}

/// The `data` of an order, modify or cancel response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Statuses {
    /// One entry per order or cancel, in request order.
    pub statuses: Vec<ActionStatus>,
}

/// `data.status` of a `twapOrder` response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum TwapOrderStatus {
    /// The TWAP started.
    Running {
        /// TWAP id.
        twap_id: u64,
    },
    /// The TWAP was rejected.
    Error(String),
}

/// `data.status` of a `twapCancel` response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TwapCancelStatus {
    /// Cancelled.
    Success,
    /// Not cancelled.
    Error(String),
}

/// The `response` object of a successful request, tagged by `type`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "camelCase")]
pub enum ExchangeOk {
    /// `{"type":"default"}`, no `data`: leverage, margin, transfers, approvals, noop, …
    Default,
    /// Per-order statuses (`order`, `batchModify`).
    Order(Statuses),
    /// Per-cancel statuses (`cancel`, `cancelByCloid`).
    Cancel(Statuses),
    /// Result of `twapOrder`.
    TwapOrder {
        /// Running or error.
        status: TwapOrderStatus,
    },
    /// Result of `twapCancel`.
    TwapCancel {
        /// Success or error.
        status: TwapCancelStatus,
    },
    /// Result of `trailingStop`.
    TrailingStop {
        /// Order id of the stop.
        oid: u64,
    },
}

/// The body of an `/exchange` response (HTTP 200 in both cases).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", content = "response", rename_all = "lowercase")]
pub enum ExchangeResponse {
    /// `{"status":"ok","response":{…}}`: the action executed (individual orders may still have
    /// been rejected, see [`ActionStatus::Error`]).
    Ok(ExchangeOk),
    /// `{"status":"err","response":"<text>"}`: the whole request was refused.
    Err(String),
}

impl ExchangeResponse {
    /// The whole-request error form.
    pub fn error(message: impl Into<String>) -> Self {
        ExchangeResponse::Err(message.into())
    }

    /// `{"status":"ok","response":{"type":"default"}}`.
    pub fn default_ok() -> Self {
        ExchangeResponse::Ok(ExchangeOk::Default)
    }

    /// An `order` response with the given per-order statuses.
    pub fn order(statuses: Vec<ActionStatus>) -> Self {
        ExchangeResponse::Ok(ExchangeOk::Order(Statuses { statuses }))
    }

    /// A `cancel` response with the given per-cancel statuses.
    pub fn cancel(statuses: Vec<ActionStatus>) -> Self {
        ExchangeResponse::Ok(ExchangeOk::Cancel(Statuses { statuses }))
    }
}

#[cfg(test)]
mod grouping_tests {
    use super::Grouping;

    #[test]
    fn grouping_reads_and_writes_every_wire_form() {
        for (json, g) in [
            (r#""na""#, Grouping::Na),
            (r#""normalTpsl""#, Grouping::NormalTpsl),
            (r#""positionTpsl""#, Grouping::PositionTpsl),
            (r#"{"p":12345}"#, Grouping::Priority(12345)),
        ] {
            let parsed: Grouping = serde_json::from_str(json).unwrap();
            assert_eq!(parsed, g);
            assert_eq!(serde_json::to_string(&g).unwrap(), json);
        }
        assert!(serde_json::from_str::<Grouping>(r#""bogus""#).is_err());
    }

    #[test]
    fn priority_grouping_hashes_as_a_one_key_map() {
        // The action hash re-serialises with msgpack: fixmap(1) "p" uint16 12345.
        let bytes = rmp_serde::to_vec_named(&Grouping::Priority(12345)).unwrap();
        assert_eq!(bytes, [0x81, 0xa1, b'p', 0xcd, 0x30, 0x39]);
    }
}

#[cfg(test)]
mod canonical_address_tests {
    use super::*;

    #[test]
    fn embedded_addresses_are_hashed_lowercase() {
        let a: L1Action = serde_json::from_value(serde_json::json!({
            "type": "vaultTransfer",
            "vaultAddress": "0xdFc24B077bc1425A03F8D9810F644F1CBFDfD5e5",
            "isDeposit": true,
            "usd": 5_000_000u64
        }))
        .unwrap();
        let c = serde_json::to_value(a.canonical()).unwrap();
        assert_eq!(
            c["vaultAddress"],
            "0xdfc24b077bc1425a03f8d9810f644f1cbfdfd5e5"
        );
        let s: L1Action = serde_json::from_value(serde_json::json!({
            "type": "subAccountTransfer",
            "subAccountUser": "0xABCDEFabcdef0000000000000000000000000001",
            "isDeposit": true,
            "usd": 1u64
        }))
        .unwrap();
        let c = serde_json::to_value(s.canonical()).unwrap();
        assert_eq!(
            c["subAccountUser"],
            "0xabcdefabcdef0000000000000000000000000001"
        );
    }
}
