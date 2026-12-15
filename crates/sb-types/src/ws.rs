//! Websocket messages: what clients send, the subscription forms, and every server frame.

use std::collections::BTreeMap;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::common::{
    BasicOrder, Candle, CandleInterval, ClearinghouseState, Fill, FrontendOrder, HexAddress,
    L2Book, Level, Leverage, OrderWithStatus, PerpAssetCtx, Side, SpotAssetCtx,
    SpotClearinghouseState, Unverified, is_false,
};
use crate::exchange::{ExchangeRequest, ExchangeResponse};
use crate::info::InfoRequest;
use crate::num::Num;

// ---------------------------------------------------------------------------------------------
// Client -> server
// ---------------------------------------------------------------------------------------------

/// A subscription, as a client names it and as the server echoes it.
///
/// Deserializing accepts what clients send: optional keys may be missing, unknown keys are
/// dropped, addresses may be in any case, and `type:"user"` is an alias of `userEvents`.
/// Serializing produces the server's **normalised** form (defaults filled in, fixed key order),
/// which is what appears in `subscriptionResponse` acks and inside `Already subscribed: …`
/// errors. Two subscriptions are the same subscription exactly when their values are equal.
///
/// `webData2` is deliberately missing: mainnet rejects it with a parse error.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum Subscription {
    /// All mids; the `dex` key is echoed only when the client sent one.
    AllMids {
        /// Builder dex name.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dex: Option<String>,
    },
    /// Full book snapshots.
    L2Book {
        /// Coin string.
        coin: String,
        /// Aggregation, 2-5; echoed as `null` when unset.
        #[serde(default)]
        n_sig_figs: Option<u8>,
        /// 2 or 5 with `nSigFigs: 5`; echoed as `null` when unset.
        #[serde(default)]
        mantissa: Option<u8>,
        /// 5 levels every ~0.5 s instead of 20 levels every ~12 s. A separate subscription.
        #[serde(default)]
        fast: bool,
    },
    /// Book snapshot followed by diffs. Short key names.
    L2 {
        /// Coin string.
        c: String,
        /// Aggregation (`nSigFigs`); echoed as `null` when unset.
        #[serde(default)]
        s: Option<u8>,
        /// Mantissa; echoed as `null` when unset.
        #[serde(default)]
        m: Option<u8>,
    },
    /// Trades of a coin.
    Trades {
        /// Coin string.
        coin: String,
    },
    /// Best bid and offer of a coin.
    Bbo {
        /// Coin string.
        coin: String,
    },
    /// The in-progress candle. Echoed with `interval` before `coin`.
    Candle {
        /// Bucket width.
        interval: CandleInterval,
        /// Coin string.
        coin: String,
    },
    /// Asset context; answered on `activeAssetCtx` (perp) or `activeSpotAssetCtx` (spot).
    ActiveAssetCtx {
        /// Coin string.
        coin: String,
    },
    /// A user's leverage and tradable size for one perp.
    ActiveAssetData {
        /// Account address.
        user: HexAddress,
        /// Perp coin string.
        coin: String,
    },
    /// Free-text notifications.
    Notification {
        /// Account address.
        user: HexAddress,
    },
    /// Frontend aggregate state.
    WebData3 {
        /// Account address.
        user: HexAddress,
    },
    /// Perp account state. Echoed as `dex, user`.
    ClearinghouseState {
        /// Builder dex name; `""` for the first dex.
        #[serde(default)]
        dex: String,
        /// Account address.
        user: HexAddress,
    },
    /// Open orders. Echoed as `dex, user`; `dex` may be `ALL_DEXS`.
    OpenOrders {
        /// Builder dex name; `""` for the first dex.
        #[serde(default)]
        dex: String,
        /// Account address.
        user: HexAddress,
    },
    /// Order status changes.
    OrderUpdates {
        /// Account address.
        user: HexAddress,
    },
    /// Fills, funding, liquidations and non-user cancels; data arrives on channel `user`.
    #[serde(alias = "user")]
    UserEvents {
        /// Account address.
        user: HexAddress,
    },
    /// Fills.
    UserFills {
        /// Account address.
        user: HexAddress,
        /// Merge partial fills; echoed as `false` when unset.
        #[serde(default)]
        aggregate_by_time: bool,
    },
    /// Funding payments.
    UserFundings {
        /// Account address.
        user: HexAddress,
    },
    /// Deposits, withdrawals, transfers and other ledger rows.
    UserNonFundingLedgerUpdates {
        /// Account address.
        user: HexAddress,
    },
    /// Fills of TWAP slices.
    UserTwapSliceFills {
        /// Account address.
        user: HexAddress,
    },
    /// TWAP order history.
    UserTwapHistory {
        /// Account address.
        user: HexAddress,
    },
    /// Running TWAP orders. Echoed as `dex, user`.
    TwapStates {
        /// Builder dex name; `""` for the first dex.
        #[serde(default)]
        dex: String,
        /// Account address.
        user: HexAddress,
    },
    /// Spot balances.
    SpotState {
        /// Account address.
        user: HexAddress,
        /// Echoed as `ignorePortfolioMargin`; the docs call the client's key
        /// `isPortfolioMargin`, which is accepted as an alias.
        #[serde(default, alias = "isPortfolioMargin")]
        ignore_portfolio_margin: bool,
    },
    /// Perp account state on every dex.
    AllDexsClearinghouseState {
        /// Account address.
        user: HexAddress,
    },
    /// Compressed mark and mid prices of every asset.
    FastAssetCtxs,
    /// Contexts of every perp on one dex. Echoed with `dex`.
    AssetCtxs {
        /// Builder dex name; `""` for the first dex.
        #[serde(default)]
        dex: String,
    },
    /// Contexts of every spot pair.
    SpotAssetCtxs,
    /// Perp contexts of every dex at once.
    AllDexsAssetCtxs,
    /// Outcome market metadata changes.
    OutcomeMetaUpdates,
    /// Order history: a snapshot, then each order whose status changes.
    UserHistoricalOrders {
        /// Account address.
        user: HexAddress,
    },
}

impl Subscription {
    /// The normalised JSON text, as used in acks and in `Already subscribed: …` errors.
    pub fn normalized_json(&self) -> String {
        // A plain enum of strings, numbers and bools cannot fail to serialize.
        serde_json::to_string(self).unwrap_or_default()
    }
}

/// The body of a websocket `post` request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "payload", rename_all = "camelCase")]
pub enum PostRequest {
    /// An `/info` request body.
    Info(InfoRequest),
    /// An `/exchange` request body.
    Action(Box<ExchangeRequest>),
}

/// A frame sent by the client, tagged by `method`. Extra keys are ignored; anything that does
/// not parse gets the server's `Error parsing JSON into valid websocket request: …` frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "method", rename_all = "camelCase")]
pub enum ClientMessage {
    /// Start a subscription.
    Subscribe {
        /// What to subscribe to.
        subscription: Subscription,
    },
    /// Stop a subscription; matched on the normalised form.
    Unsubscribe {
        /// What to unsubscribe from.
        subscription: Subscription,
    },
    /// Heartbeat; answered with [`ServerMessage::Pong`].
    Ping,
    /// A request/response call over the socket.
    Post {
        /// Client-chosen id, echoed in the response. Full `u64` range.
        id: u64,
        /// The request.
        request: PostRequest,
    },
}

// ---------------------------------------------------------------------------------------------
// Server -> client
// ---------------------------------------------------------------------------------------------

/// Which request a `subscriptionResponse` acknowledges.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SubscriptionMethod {
    /// Ack of a subscribe.
    Subscribe,
    /// Ack of an unsubscribe.
    Unsubscribe,
}

/// Payload of a `subscriptionResponse` frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubscriptionAck {
    /// Subscribe or unsubscribe.
    pub method: SubscriptionMethod,
    /// The subscription in normalised form.
    pub subscription: Subscription,
}

/// Payload of an `allMids` frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WsAllMids {
    /// Present, and first, only for a subscription made with `dex`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dex: Option<String>,
    /// Coin to mid, keys in byte-wise order.
    pub mids: BTreeMap<String, Num>,
}

/// One level of an `l2` diff. Diffs carry no order count.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct L2DiffLevel {
    /// Price.
    pub p: Num,
    /// New total size at the price.
    pub s: Num,
}

/// One `l2` diff, whether it arrived plain (`u`) or compressed (`c`).
///
/// Apply per side: delete the levels at indexes `r[side]` of the previous book (0 = best), then
/// insert or overwrite each `l[side]` entry by price, then re-sort.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct L2Diff {
    /// Coin.
    pub c: String,
    /// Block time, ms.
    pub t: u64,
    /// `[bids, asks]` levels to insert or overwrite.
    pub l: [Vec<L2DiffLevel>; 2],
    /// `[bids, asks]` indexes into the previous book to remove.
    pub r: [Vec<u32>; 2],
}

/// Payload of an `l2` frame: exactly one of three single-key objects.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum L2Data {
    /// `{"s": book}`: the snapshot, first frame only.
    #[serde(rename = "s")]
    Snapshot(L2Book),
    /// `{"u": diff}`: an uncompressed diff.
    #[serde(rename = "u")]
    Update(L2Diff),
    /// `{"c": "<base64>"}`: a diff as raw DEFLATE then base64. Decode with [`L2Data::diff`] or
    /// [`crate::compress::decode`].
    #[serde(rename = "c")]
    Compressed(String),
}

impl L2Data {
    /// The diff carried by this frame, decompressing if needed. `None` for the snapshot.
    pub fn diff(&self) -> Result<Option<L2Diff>, crate::compress::CompressError> {
        match self {
            L2Data::Snapshot(_) => Ok(None),
            L2Data::Update(d) => Ok(Some(d.clone())),
            L2Data::Compressed(c) => crate::compress::decode(c).map(Some),
        }
    }
}

/// One public trade.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WsTrade {
    /// Coin.
    pub coin: String,
    /// Taker side: `B` = taker bought.
    pub side: Side,
    /// Price.
    pub px: Num,
    /// Size.
    pub sz: Num,
    /// Block time, ms.
    pub time: u64,
    /// Taker's transaction hash; 64 zeros for TWAP slices.
    pub hash: String,
    /// Trade id.
    pub tid: u64,
    /// `[buyer, seller]`.
    pub users: [String; 2],
}

/// Payload of a `bbo` frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WsBbo {
    /// Coin.
    pub coin: String,
    /// Block time, ms.
    pub time: u64,
    /// `[bid, ask]`; a side is `null` when empty.
    pub bbo: [Option<Level>; 2],
}

/// Payload of an `activeAssetCtx` frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WsActiveAssetCtx {
    /// Coin, echoing the subscription.
    pub coin: String,
    /// Same fields as the matching `metaAndAssetCtxs` element.
    pub ctx: PerpAssetCtx,
}

/// Payload of an `activeSpotAssetCtx` frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WsActiveSpotAssetCtx {
    /// Coin, echoing the subscription.
    pub coin: String,
    /// Same fields as the matching `spotMetaAndAssetCtxs` element.
    pub ctx: SpotAssetCtx,
}

/// Payload of an `activeAssetData` frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WsActiveAssetData {
    /// Account address.
    pub user: String,
    /// Coin.
    pub coin: String,
    /// Leverage setting for the coin.
    pub leverage: Leverage,
    /// `[buy, sell]` maximum order sizes.
    pub max_trade_szs: [Num; 2],
    /// `[buy, sell]` margin available.
    pub available_to_trade: [Num; 2],
    /// Mark price.
    pub mark_px: Num,
}

/// Payload of a `notification` frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WsNotification {
    /// Free text for the UI.
    pub notification: String,
}

/// `userState` of a `webData3` frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WebData3UserState {
    /// Agent address, or `null`.
    pub agent_address: Option<String>,
    /// Agent expiry in ms, or `null`.
    pub agent_valid_until: Option<u64>,
    /// Cumulative ledger total.
    pub cum_ledger: Num,
    /// Server time, ms.
    pub server_time: u64,
    /// Whether the address is a vault.
    pub is_vault: bool,
    /// Account address.
    pub user: String,
}

/// One entry of `webData3.perpDexStates`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WebData3DexState {
    /// The user's equity in vaults.
    pub total_vault_equity: Num,
    /// Coins at their open-interest cap; omitted when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub perps_at_open_interest_cap: Vec<String>,
    /// Omitted when empty; element shape unverified.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub leading_vaults: Vec<Unverified>,
}

/// Payload of a `webData3` frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WebData3 {
    /// Account-level fields.
    pub user_state: WebData3UserState,
    /// One entry per perp dex, in `perpDexs` order.
    pub perp_dex_states: Vec<WebData3DexState>,
}

/// Payload of a `clearinghouseState` frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WsClearinghouseState {
    /// Dex name, `""` for the first dex.
    pub dex: String,
    /// Account address.
    pub user: String,
    /// The `/info` `clearinghouseState` body.
    pub clearinghouse_state: ClearinghouseState,
}

/// Payload of an `allDexsClearinghouseState` frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WsAllDexsClearinghouseState {
    /// Account address.
    pub user: String,
    /// One `[dexName, state]` pair per dex.
    pub clearinghouse_states: Vec<(String, ClearinghouseState)>,
}

/// Payload of an `openOrders` frame: always the full current list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WsOpenOrders {
    /// Dex name, `""` for the first dex, or `ALL_DEXS`.
    pub dex: String,
    /// Account address.
    pub user: String,
    /// Rows in the long `frontendOpenOrders` shape.
    pub orders: Vec<FrontendOrder>,
}

/// One element of an `orderUpdates` frame: the short order row plus its status.
pub type WsOrderUpdate = OrderWithStatus<BasicOrder>;

/// One funding payment as sent on `userFundings` and in a `user` `funding` event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WsUserFunding {
    /// Settlement time, ms.
    pub time: u64,
    /// Coin.
    pub coin: String,
    /// Signed USDC from the user's side.
    pub usdc: Num,
    /// Signed position size.
    pub szi: Num,
    /// Rate applied.
    pub funding_rate: Num,
    /// Always present; `null` on current rows.
    pub n_samples: Option<u64>,
}

/// An order cancelled by the system rather than the user.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NonUserCancel {
    /// Coin.
    pub coin: String,
    /// Order id.
    pub oid: u64,
}

/// A liquidation event (docs-only shape; snake-case keys).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WsLiquidation {
    /// Liquidation id.
    pub lid: u64,
    /// Liquidator address.
    pub liquidator: String,
    /// Liquidated address.
    pub liquidated_user: String,
    /// Notional position liquidated.
    pub liquidated_ntl_pos: Num,
    /// Account value at liquidation.
    pub liquidated_account_value: Num,
}

/// Payload of a `user` frame (the `userEvents` subscription): an object with exactly one key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum UserEvent {
    /// New fills.
    Fills(Vec<Fill>),
    /// One funding payment.
    Funding(WsUserFunding),
    /// A liquidation.
    Liquidation(WsLiquidation),
    /// Orders cancelled by the system.
    NonUserCancel(Vec<NonUserCancel>),
}

/// Payload of a `userFills` frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WsUserFills {
    /// `true` (and first) on the on-subscribe snapshot; the key is omitted on streamed frames.
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_snapshot: bool,
    /// Account address.
    pub user: String,
    /// Fills, oldest first.
    pub fills: Vec<Fill>,
}

/// Payload of a `userFundings` frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WsUserFundings {
    /// `true` on the snapshot; omitted on streamed frames.
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_snapshot: bool,
    /// Account address.
    pub user: String,
    /// Funding payments.
    pub fundings: Vec<WsUserFunding>,
}

/// One non-funding ledger row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LedgerUpdate {
    /// Time, ms.
    pub time: u64,
    /// Transaction hash.
    pub hash: String,
    /// A `type`-tagged body (`vaultDeposit`, `send`, `spotTransfer`, …). Kept as JSON because
    /// the set of types is open and most bodies were not captured.
    pub delta: Value,
}

/// Payload of a `userNonFundingLedgerUpdates` frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WsUserNonFundingLedgerUpdates {
    /// `true` on the snapshot; omitted on streamed frames.
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_snapshot: bool,
    /// Account address.
    pub user: String,
    /// Ledger rows; may be empty on a streamed frame.
    pub non_funding_ledger_updates: Vec<LedgerUpdate>,
}

/// One TWAP slice fill.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TwapSliceFill {
    /// The fill.
    pub fill: Fill,
    /// TWAP id.
    pub twap_id: u64,
}

/// Payload of a `userTwapSliceFills` frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WsUserTwapSliceFills {
    /// `true` on the snapshot; omitted on streamed frames.
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_snapshot: bool,
    /// Account address.
    pub user: String,
    /// Slice fills.
    pub twap_slice_fills: Vec<TwapSliceFill>,
}

/// Payload of a `userTwapHistory` frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WsUserTwapHistory {
    /// `true` on the snapshot; omitted on streamed frames.
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_snapshot: bool,
    /// Account address.
    pub user: String,
    /// `{state, status, time}` rows; only the empty list was seen live.
    pub history: Vec<Unverified>,
}

/// Payload of a `twapStates` frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WsTwapStates {
    /// Dex name, `""` for the first dex.
    pub dex: String,
    /// Account address.
    pub user: String,
    /// `[twapId, state]` pairs; only the empty list was seen live.
    pub states: Vec<(u64, Unverified)>,
}

/// Payload of a `spotState` frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WsSpotState {
    /// Account address.
    pub user: String,
    /// The `/info` `spotClearinghouseState` body.
    pub spot_state: SpotClearinghouseState,
}

/// The `payload` of a successful `post` info response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PostInfoPayload {
    /// The request's `type` string.
    #[serde(rename = "type")]
    pub kind: String,
    /// Exactly the HTTP `/info` body.
    pub data: Value,
}

impl PostInfoPayload {
    /// Wraps a typed `/info` body for the request type it answers.
    pub fn new<T: Serialize>(kind: &str, body: &T) -> Result<Self, serde_json::Error> {
        Ok(PostInfoPayload {
            kind: kind.to_owned(),
            data: serde_json::to_value(body)?,
        })
    }

    /// Reads `data` as a typed `/info` body.
    pub fn parse<T: DeserializeOwned>(&self) -> Result<T, serde_json::Error> {
        T::deserialize(&self.data)
    }
}

/// The `response` of a `post` frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "payload", rename_all = "camelCase")]
pub enum PostResponse {
    /// An info result.
    Info(PostInfoPayload),
    /// The HTTP `/exchange` body.
    Action(ExchangeResponse),
    /// A failure HTTP would report with a non-200 status, e.g. `"500 Internal Server Error"`.
    Error(String),
}

/// Payload of a `post` frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WsPostResponse {
    /// The id the client sent.
    pub id: u64,
    /// The result.
    pub response: PostResponse,
}

/// One order of an `l4Book` snapshot (`hyperliquid-dex/order_book_server`, a node's order-level
/// book). Fields the feed does not use (trigger, TP/SL, tif, cloid) are accepted and ignored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct L4Order {
    /// Owner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    /// Coin.
    pub coin: String,
    /// `B` or `A`.
    pub side: Side,
    /// Limit price.
    pub limit_px: Num,
    /// Remaining size.
    pub sz: Num,
    /// Order id.
    pub oid: u64,
    /// Placement time, ms.
    #[serde(default)]
    pub timestamp: u64,
}

/// The first `l4Book` frame: every resting order, `[bids, asks]`, each in priority order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct L4Snapshot {
    /// Coin.
    pub coin: String,
    /// Block time, ms.
    pub time: u64,
    /// Block height.
    pub height: u64,
    /// `[bids, asks]`.
    pub levels: [Vec<L4Order>; 2],
}

/// What a book diff did to one order (the node's `raw_book_diff`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum RawBookDiff {
    /// A new resting order; `insert_before` names the order it was placed in front of
    /// (priority ALO), otherwise it joins the back of its price.
    New {
        /// Size.
        sz: Num,
        /// Anchor order id.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        insert_before: Option<u64>,
    },
    /// The order's size changed (a partial fill).
    Update {
        /// Size before.
        orig_sz: Num,
        /// Size after.
        new_sz: Num,
    },
    /// The order left the book (filled or cancelled).
    Remove,
}

/// One order-level book change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct L4BookDiff {
    /// Owner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    /// Order id.
    pub oid: u64,
    /// Price.
    pub px: Num,
    /// Coin.
    pub coin: String,
    /// `B` or `A`. The node's diffs omit it (the order status carries it); captures made from
    /// the public "An Open Book" dataset include it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub side: Option<Side>,
    /// The change.
    pub raw_book_diff: RawBookDiff,
}

/// The order an `l4Book` order status is about; only what the feed uses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct L4StatusOrder {
    /// Order id.
    pub oid: u64,
    /// `B` or `A`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub side: Option<Side>,
}

/// One order status of an `l4Book` update: `open`, `filled`, `canceled`, ….
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct L4OrderStatus {
    /// The status.
    pub status: String,
    /// The order.
    pub order: L4StatusOrder,
}

/// One block of an `l4Book` subscription.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct L4Updates {
    /// Block time, ms.
    pub time: u64,
    /// Block height.
    pub height: u64,
    /// Status changes of the block, which say whether a removal was a fill.
    #[serde(default)]
    pub order_statuses: Vec<L4OrderStatus>,
    /// Book changes of the block, in order.
    #[serde(default)]
    pub book_diffs: Vec<L4BookDiff>,
}

/// Payload of an `l4Book` frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum L4Data {
    /// The whole book, once per subscription.
    Snapshot(L4Snapshot),
    /// One block of changes.
    Updates(L4Updates),
}

/// A frame sent by the server: `{"channel": …, "data": …}`. `pong` has no `data` key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "channel", content = "data", rename_all = "camelCase")]
pub enum ServerMessage {
    /// Ack of a subscribe or unsubscribe.
    SubscriptionResponse(SubscriptionAck),
    /// Mid prices.
    AllMids(WsAllMids),
    /// Full book snapshot (`fast` set on frames of a `fast:true` subscription).
    L2Book(L2Book),
    /// Book snapshot or diff.
    L2(L2Data),
    /// Trades; the first frame holds the 30 most recent.
    Trades(Vec<WsTrade>),
    /// Best bid and offer.
    Bbo(WsBbo),
    /// The in-progress candle (a single object, not an array).
    Candle(Candle),
    /// Perp asset context.
    ActiveAssetCtx(WsActiveAssetCtx),
    /// Spot asset context, sent for an `activeAssetCtx` subscription on a spot coin.
    ActiveSpotAssetCtx(WsActiveSpotAssetCtx),
    /// Leverage and tradable size.
    ActiveAssetData(WsActiveAssetData),
    /// Free-text notification.
    Notification(WsNotification),
    /// Frontend aggregate state.
    WebData3(WebData3),
    /// Perp account state.
    ClearinghouseState(Box<WsClearinghouseState>),
    /// Perp account state on every dex.
    AllDexsClearinghouseState(WsAllDexsClearinghouseState),
    /// Full open order list.
    OpenOrders(WsOpenOrders),
    /// Order status changes.
    OrderUpdates(Vec<WsOrderUpdate>),
    /// User events (`userEvents` subscription).
    User(UserEvent),
    /// Fills.
    UserFills(WsUserFills),
    /// Funding payments.
    UserFundings(WsUserFundings),
    /// Ledger rows.
    UserNonFundingLedgerUpdates(WsUserNonFundingLedgerUpdates),
    /// TWAP slice fills.
    UserTwapSliceFills(WsUserTwapSliceFills),
    /// TWAP history.
    UserTwapHistory(WsUserTwapHistory),
    /// Running TWAPs.
    TwapStates(WsTwapStates),
    /// Spot balances.
    SpotState(WsSpotState),
    /// Order-level book of a node's `order_book_server` (not a Hyperliquid API channel).
    L4Book(L4Data),
    /// Base64 of a raw-DEFLATE JSON map of `coin -> {markPx, midPx}`; the first frame is the
    /// full map, later ones only what changed. Decode with [`crate::compress::decode`].
    FastAssetCtxs(String),
    /// Response to a `post` request.
    Post(WsPostResponse),
    /// An error string; the connection stays open.
    Error(String),
    /// Reply to a ping.
    Pong,
}

impl ServerMessage {
    /// `Error parsing JSON into valid websocket request: ` + the client's frame text verbatim.
    pub fn parse_error(client_frame: &str) -> Self {
        ServerMessage::Error(format!(
            "Error parsing JSON into valid websocket request: {client_frame}"
        ))
    }

    /// `Already subscribed: ` + the normalised subscription.
    pub fn already_subscribed(sub: &Subscription) -> Self {
        ServerMessage::Error(format!("Already subscribed: {}", sub.normalized_json()))
    }

    /// `Already unsubscribed: ` + the normalised subscription.
    pub fn already_unsubscribed(sub: &Subscription) -> Self {
        ServerMessage::Error(format!("Already unsubscribed: {}", sub.normalized_json()))
    }

    /// `Invalid subscription ` + the normalised subscription (no colon).
    pub fn invalid_subscription(sub: &Subscription) -> Self {
        ServerMessage::Error(format!("Invalid subscription {}", sub.normalized_json()))
    }
}
