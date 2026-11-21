//! The deterministic state machine: `(state, event) -> (state, effects)`.
//!
//! [`Engine`] owns everything: mirrored markets, paper accounts, orders and the queue of commands
//! waiting for their arrival time. It reads no clock and does no I/O; time only moves when a
//! [`MarketEvent`] or a command says so. All collections iterate in key order, so the same inputs
//! in the same order give bit-identical state and effects.

use std::collections::{BTreeMap, BTreeSet};

use rust_decimal::{Decimal, RoundingStrategy};
use rust_decimal_macros::dec;
use sb_core::{Address, AssetMeta, Coin, Level, MarketEvent, Px, Side, Sz, TimeMs, Usd};
use serde::{Deserialize, Serialize};

use crate::market::{Market, better};
use crate::policy::{self, OversizedReduceOnly};
use crate::queue::QueueState;
use crate::rules;
use crate::types::*;

const MS_PER_DAY: u64 = 86_400_000;
const MS_PER_HOUR: u64 = 3_600_000;
/// The cancel error of `exchange.md` 13.1.
const ERR_MISSING_ORDER: &str = "Order was never placed, already canceled, or filled.";

/// Settings of an [`Engine`]. Part of the serialized state.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EngineConfig {
    /// Balance of an account created without an explicit one.
    pub starting_balance: Usd,
    /// Create an account the first time a command names an unknown address. When `false` such a
    /// command gets `Must deposit before performing actions. User: 0x…`.
    pub auto_create_accounts: bool,
    /// Share of unexplained level shrinkage assumed to be ahead of a resting order
    /// (`market-data-measurements.md` 8.3 rule 3). The main accuracy setting.
    pub cancel_share: Decimal,
    /// Perp taker fee rate (base tier).
    pub taker_fee_rate: Decimal,
    /// Perp maker fee rate (base tier).
    pub maker_fee_rate: Decimal,
    /// An order larger than this share of visible depth raises [`Warning::LargeOrder`].
    pub depth_warning_share: Decimal,
    /// Levels per side the feed delivers; a side with fewer levels is fully visible.
    pub visible_levels: usize,
    /// First order id handed out.
    pub first_oid: Oid,
    /// What to do with a reduce-only order larger than the position.
    pub oversized_reduce_only: OversizedReduceOnly,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            starting_balance: dec!(10000),
            auto_create_accounts: true,
            cancel_share: dec!(0.5),
            taker_fee_rate: dec!(0.00045),
            maker_fee_rate: dec!(0.00015),
            depth_warning_share: dec!(0.25),
            visible_levels: 20,
            first_oid: 1,
            oversized_reduce_only: OversizedReduceOnly::Reject,
        }
    }
}

/// Stored state of one coin in one account. Margin figures are never stored (trading-rules 14).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Position {
    /// Signed size; zero when flat.
    pub szi: Sz,
    /// Cost basis, `|szi| × entry price`.
    pub entry_ntl: Usd,
    /// Leverage setting; `None` until `updateLeverage` is used (then the default applies).
    pub leverage: Option<u32>,
    /// Funding paid since the account first held the coin.
    pub funding_all_time: Usd,
    /// Funding paid since the position was opened.
    pub funding_since_open: Usd,
    /// Funding paid since the size last changed.
    pub funding_since_change: Usd,
}

impl Position {
    /// Size-weighted average entry price; zero when flat.
    pub fn entry_px(&self) -> Px {
        if self.szi.is_zero() {
            Decimal::ZERO
        } else {
            self.entry_ntl / self.szi.abs()
        }
    }
}

/// One paper account.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Account {
    /// Net USDC cash in the `totalRawUsd` convention: deposits + realised PnL − fees ± funding −
    /// cost of open positions. Account value is `cash + Σ szi × mark`.
    pub cash: Usd,
    /// Per-coin state, including flat coins whose leverage was set.
    pub positions: BTreeMap<Coin, Position>,
    /// Open order ids.
    pub open_orders: BTreeSet<Oid>,
    /// Latest order for each client order id.
    pub cloids: BTreeMap<Cloid, Oid>,
    /// One snapshot per order status change, oldest first.
    pub history: Vec<Order>,
    /// Fills, oldest first.
    pub fills: Vec<Fill>,
    /// Funding payments, oldest first.
    pub funding: Vec<FundingPayment>,
    /// Cumulative traded notional.
    pub cum_vlm: Usd,
    /// `(taker, maker)` volume per UTC day (days since the epoch).
    pub daily_vlm: BTreeMap<u64, (Usd, Usd)>,
    /// Requests counted for `userRateLimit`.
    pub n_requests: u64,
    /// Pending `scheduleCancel` time.
    pub schedule_cancel: Option<TimeMs>,
    /// UTC day of the last scheduled-cancel trigger and how many fired that day.
    pub schedule_triggers: (u64, u32),
}

/// Account totals recomputed from the latest reference prices.
struct Totals {
    account_value: Usd,
    ntl: Usd,
    margin_used: Usd,
    maintenance: Usd,
    reserved: Usd,
}

/// The paper exchange. See the crate documentation for the shape of the API.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Engine {
    config: EngineConfig,
    now: TimeMs,
    assets: BTreeMap<Coin, AssetMeta>,
    markets: BTreeMap<Coin, Market>,
    accounts: BTreeMap<Address, Account>,
    /// Agent wallet -> master account.
    agents: BTreeMap<Address, Address>,
    /// Every order ever seen, including rejected ones.
    orders: BTreeMap<Oid, Order>,
    /// Open order ids per coin.
    resting: BTreeMap<Coin, BTreeSet<Oid>>,
    /// Commands waiting for their arrival time, sorted by `(apply_at, sequence)`.
    pending: Vec<(u64, Submission)>,
    next_oid: Oid,
    next_tid: u64,
    next_seq: u64,
}

impl Default for Engine {
    fn default() -> Self {
        Self::new(EngineConfig::default())
    }
}

impl Engine {
    /// An empty exchange.
    pub fn new(config: EngineConfig) -> Self {
        Self {
            now: 0,
            assets: BTreeMap::new(),
            markets: BTreeMap::new(),
            accounts: BTreeMap::new(),
            agents: BTreeMap::new(),
            orders: BTreeMap::new(),
            resting: BTreeMap::new(),
            pending: Vec::new(),
            next_oid: config.first_oid,
            next_tid: 1,
            next_seq: 1,
            config,
        }
    }

    // ---------------------------------------------------------------------------------------
    // Inputs
    // ---------------------------------------------------------------------------------------

    /// Apply one market event and return everything it caused, including the results of queued
    /// commands that became due.
    ///
    /// A queued command is applied before the first market-data event whose time is later than
    /// its `apply_at`, so it sees the last book state at or before its arrival time. A
    /// [`MarketEvent::Clock`] also releases commands due exactly at its time.
    pub fn apply_event(&mut self, event: &MarketEvent) -> Vec<Effect> {
        let mut fx = Vec::new();
        let t = event.time_ms();
        let inclusive = matches!(event, MarketEvent::Clock { .. });
        while self
            .pending
            .first()
            .is_some_and(|(_, s)| s.apply_at < t || (inclusive && s.apply_at == t))
        {
            let (seq, s) = self.pending.remove(0);
            self.advance(s.apply_at, &mut fx);
            self.run(seq, s, &mut fx);
        }
        self.advance(t, &mut fx);
        match event {
            MarketEvent::Meta { assets, .. } => {
                self.assets = assets.iter().map(|a| (a.coin.clone(), a.clone())).collect();
            }
            MarketEvent::Book {
                coin,
                time_ms,
                bids,
                asks,
            } => {
                self.markets
                    .entry(coin.clone())
                    .or_default()
                    .apply_book(*time_ms, bids, asks);
                self.sample_book(coin);
            }
            MarketEvent::Bbo { coin, bid, ask, .. } => {
                self.markets
                    .entry(coin.clone())
                    .or_default()
                    .apply_bbo(bid.as_ref(), ask.as_ref());
                self.sample_bbo(coin, bid.as_ref(), ask.as_ref());
            }
            MarketEvent::Trade {
                coin,
                time_ms,
                px,
                sz,
                aggressor,
                hash,
                ..
            } => {
                self.on_trade(coin, *time_ms, *px, *sz, *aggressor, hash, &mut fx);
            }
            MarketEvent::AssetCtx {
                coin,
                mark_px,
                oracle_px,
                ..
            } => {
                let m = self.markets.entry(coin.clone()).or_default();
                m.mark_px = Some(*mark_px);
                m.oracle_px = Some(*oracle_px);
            }
            MarketEvent::FundingSettlement {
                coin,
                time_ms,
                rate,
                oracle_px,
            } => {
                let m = self.markets.entry(coin.clone()).or_default();
                m.oracle_px = Some(*oracle_px);
                // Funding settles once per hour (trading-rules 8.2). A settlement delivered again
                // (a feed reconnect, a replayed recording) must not be paid twice.
                let hour = time_ms.saturating_add(MS_PER_HOUR / 2) / MS_PER_HOUR;
                if m.last_funding_hour.is_none_or(|h| hour > h) {
                    m.last_funding_hour = Some(hour);
                    self.settle_funding(coin, *time_ms, *rate, *oracle_px, &mut fx);
                }
            }
            MarketEvent::Gap { coin, reason, .. } => {
                for o in self.orders.values_mut().filter(|o| o.status.is_open()) {
                    if coin.as_ref().is_none_or(|c| *c == o.coin)
                        && let Some(q) = o.queue.as_mut()
                    {
                        q.in_gap = true;
                    }
                }
                fx.push(Effect::Warning {
                    account: None,
                    warning: Warning::FeedGap {
                        coin: coin.clone(),
                        reason: reason.clone(),
                    },
                });
            }
            MarketEvent::Clock { .. } => {}
        }
        fx
    }

    /// Queue a command. It is applied when market time passes `apply_at` (see
    /// [`Engine::apply_event`]) and answered with an [`Effect::CommandResult`] carrying its
    /// `request_id`. Commands with the same `apply_at` are applied in submission order.
    pub fn submit(&mut self, submission: Submission) {
        let seq = self.take_seq();
        let key = (submission.apply_at, seq);
        let at = self
            .pending
            .partition_point(|(s, sub)| (sub.apply_at, *s) < key);
        self.pending.insert(at, (seq, submission));
    }

    /// Apply a command immediately against the current book, at `max(now, apply_at)`. Meant for
    /// tests and for callers that model no latency.
    pub fn execute(&mut self, submission: Submission) -> Vec<Effect> {
        let mut fx = Vec::new();
        let seq = self.take_seq();
        self.advance(submission.apply_at, &mut fx);
        self.run(seq, submission, &mut fx);
        fx
    }

    /// Number of commands still waiting for their arrival time.
    pub fn pending_commands(&self) -> usize {
        self.pending.len()
    }

    // ---------------------------------------------------------------------------------------
    // Time
    // ---------------------------------------------------------------------------------------

    fn take_seq(&mut self) -> u64 {
        let s = self.next_seq;
        self.next_seq += 1;
        s
    }

    /// Move the clock forward (never back) and fire scheduled cancels that became due.
    fn advance(&mut self, t: TimeMs, fx: &mut Vec<Effect>) {
        self.now = self.now.max(t);
        let now = self.now;
        let due: Vec<(TimeMs, Address)> = self
            .accounts
            .iter()
            .filter_map(|(a, acct)| {
                acct.schedule_cancel
                    .filter(|s| *s <= now)
                    .map(|s| (s, a.clone()))
            })
            .collect();
        for (when, addr) in due {
            let Some(acct) = self.accounts.get_mut(&addr) else {
                continue;
            };
            acct.schedule_cancel = None;
            let day = when / MS_PER_DAY;
            if acct.schedule_triggers.0 != day {
                acct.schedule_triggers = (day, 0);
            }
            if acct.schedule_triggers.1 >= policy::SCHEDULE_CANCEL_MAX_PER_DAY {
                continue;
            }
            acct.schedule_triggers.1 += 1;
            let oids: Vec<Oid> = acct.open_orders.iter().copied().collect();
            for oid in oids {
                self.finish(oid, OrderStatus::ScheduledCancel, fx);
            }
        }
    }

    // ---------------------------------------------------------------------------------------
    // Commands
    // ---------------------------------------------------------------------------------------

    fn run(&mut self, seq: u64, s: Submission, fx: &mut Vec<Effect>) {
        let hash = s.tx_hash.clone().unwrap_or_else(|| format!("0x{seq:064x}"));
        let outcome = self.dispatch(&s.account, s.command, &hash, fx);
        fx.push(Effect::CommandResult {
            request_id: s.request_id,
            account: s.account,
            time_ms: self.now,
            outcome,
        });
    }

    fn dispatch(
        &mut self,
        account: &Address,
        command: Command,
        hash: &str,
        fx: &mut Vec<Effect>,
    ) -> CommandOutcome {
        let valid_amount =
            |a: Usd| a >= Decimal::ZERO && a <= policy::MAX_MAGNITUDE * policy::MAX_MAGNITUDE;
        match command {
            Command::CreateAccount { balance } => {
                let balance = balance.unwrap_or(self.config.starting_balance);
                if !valid_amount(balance) {
                    return CommandOutcome::Error(policy::ERR_INVALID_AMOUNT.into());
                }
                self.accounts
                    .entry(account.clone())
                    .or_insert_with(|| Account {
                        cash: balance,
                        ..Account::default()
                    });
                return CommandOutcome::Default;
            }
            Command::Fund { amount } => {
                if !valid_amount(amount) {
                    return CommandOutcome::Error(policy::ERR_INVALID_AMOUNT.into());
                }
                let acct = self.accounts.entry(account.clone()).or_default();
                if !valid_amount(acct.cash.abs() + amount) {
                    return CommandOutcome::Error(policy::ERR_INVALID_AMOUNT.into());
                }
                acct.cash += amount;
                return CommandOutcome::Default;
            }
            _ => {}
        }
        if !self.accounts.contains_key(account) {
            if !self.config.auto_create_accounts {
                return CommandOutcome::Error(policy::err_must_deposit(account));
            }
            let cash = self.config.starting_balance;
            self.accounts.insert(
                account.clone(),
                Account {
                    cash,
                    ..Account::default()
                },
            );
        }
        let weight = match &command {
            Command::Order { orders, .. } => orders.len(),
            Command::Cancel { cancels } => cancels.len(),
            Command::CancelByCloid { cancels } => cancels.len(),
            Command::BatchModify { modifies } => modifies.len(),
            _ => 1,
        };
        if let Some(a) = self.accounts.get_mut(account) {
            a.n_requests += weight.max(1) as u64;
        }
        match command {
            Command::Order {
                orders,
                grouping,
                builder,
            } => {
                if orders.is_empty() {
                    return CommandOutcome::Error(policy::ERR_EMPTY_BATCH.into());
                }
                if grouping != Grouping::Na {
                    return CommandOutcome::Error(policy::ERR_GROUPING_UNSUPPORTED.into());
                }
                CommandOutcome::Order(
                    orders
                        .into_iter()
                        .map(|o| self.place(account, o, builder.clone(), hash, fx))
                        .collect(),
                )
            }
            Command::Cancel { cancels } => {
                if cancels.is_empty() {
                    return CommandOutcome::Error(policy::ERR_EMPTY_BATCH.into());
                }
                CommandOutcome::Cancel(
                    cancels
                        .into_iter()
                        .map(|(coin, oid)| self.cancel(account, &coin, Some(oid), fx))
                        .collect(),
                )
            }
            Command::CancelByCloid { cancels } => {
                if cancels.is_empty() {
                    return CommandOutcome::Error(policy::ERR_EMPTY_BATCH.into());
                }
                let out = cancels
                    .into_iter()
                    .map(|(coin, cloid)| {
                        let oid = self
                            .accounts
                            .get(account)
                            .and_then(|a| a.cloids.get(&cloid).copied());
                        self.cancel(account, &coin, oid, fx)
                    })
                    .collect();
                CommandOutcome::Cancel(out)
            }
            Command::Modify(m) => CommandOutcome::Modify(vec![self.modify(account, m, hash, fx)]),
            Command::BatchModify { modifies } => {
                if modifies.is_empty() {
                    return CommandOutcome::Error(policy::ERR_EMPTY_BATCH.into());
                }
                CommandOutcome::Modify(
                    modifies
                        .into_iter()
                        .map(|m| self.modify(account, m, hash, fx))
                        .collect(),
                )
            }
            Command::UpdateLeverage {
                coin,
                is_cross,
                leverage,
            } => match self.update_leverage(account, &coin, is_cross, leverage) {
                Ok(()) => CommandOutcome::Default,
                Err(e) => CommandOutcome::Error(e.into()),
            },
            Command::ScheduleCancel { time } => {
                if time.is_some_and(|t| {
                    t < self
                        .now
                        .saturating_add(policy::SCHEDULE_CANCEL_MIN_DELAY_MS)
                }) {
                    return CommandOutcome::Error(policy::ERR_SCHEDULE_TOO_SOON.into());
                }
                if let Some(a) = self.accounts.get_mut(account) {
                    a.schedule_cancel = time;
                }
                CommandOutcome::Default
            }
            Command::RegisterAgent { agent } => {
                self.agents.insert(agent, account.clone());
                CommandOutcome::Default
            }
            Command::CreateAccount { .. } | Command::Fund { .. } => CommandOutcome::Default,
        }
    }

    /// Checks that depend only on the order and the asset (trading-rules section 3).
    fn check_static(
        &self,
        req: &OrderRequest,
        builder: Option<&BuilderFee>,
    ) -> Result<(), RejectReason> {
        let zero = Decimal::ZERO;
        let meta = self
            .assets
            .get(&req.coin)
            .filter(|m| !m.is_delisted)
            .ok_or(RejectReason::UnknownAsset)?;
        if matches!(req.kind, OrderKind::Trigger { .. }) {
            return Err(RejectReason::TriggerUnsupported);
        }
        if req.sz.is_zero() {
            return Err(RejectReason::ZeroSize);
        }
        if req.sz < zero
            || req.sz > policy::MAX_MAGNITUDE
            || !rules::is_valid_size(req.sz, meta.sz_decimals)
        {
            return Err(RejectReason::InvalidSize);
        }
        if req.limit_px <= zero || req.limit_px > policy::MAX_MAGNITUDE {
            return Err(RejectReason::InvalidPrice);
        }
        if !rules::is_valid_price(req.limit_px, meta.sz_decimals) {
            return Err(RejectReason::Tick);
        }
        let mark = self.reference_px(&req.coin);
        if !policy::min_notional_exempt(req.reduce_only)
            && req.sz * policy::min_notional_px(req.limit_px, mark) < policy::MIN_ORDER_NTL
        {
            return Err(RejectReason::MinTradeNtl);
        }
        if builder.is_some_and(|b| b.fee > policy::MAX_BUILDER_FEE_PERP) {
            return Err(RejectReason::BuilderFee);
        }
        Ok(())
    }

    /// Checks that depend on the account and the book. May shrink `req.sz` (reduce-only clip).
    fn check_dynamic(
        &self,
        account: &Address,
        req: &mut OrderRequest,
        tif: Tif,
    ) -> Result<(), RejectReason> {
        let zero = Decimal::ZERO;
        let Some(acct) = self.accounts.get(account) else {
            return Err(RejectReason::PerpMargin);
        };
        if let Some(c) = &req.cloid
            && acct
                .cloids
                .get(c)
                .and_then(|o| self.orders.get(o))
                .is_some_and(|o| o.status.is_open())
        {
            return Err(RejectReason::DuplicateCloid);
        }
        if tif != Tif::Ioc {
            let open = acct.open_orders.len() as u64;
            let credit = (acct.cum_vlm / policy::OPEN_ORDER_VLM_PER_SLOT).floor();
            let extra = u64::try_from(credit).unwrap_or(policy::OPEN_ORDER_HARD_CAP);
            let cap = policy::OPEN_ORDER_BASE_CAP
                .saturating_add(extra)
                .min(policy::OPEN_ORDER_HARD_CAP);
            if open >= cap || (open >= policy::OPEN_ORDER_BASE_CAP && req.reduce_only) {
                return Err(RejectReason::TooManyOpenOrders);
            }
        }
        let szi = acct.positions.get(&req.coin).map_or(zero, |p| p.szi);
        if req.reduce_only {
            if szi.is_zero() || (szi > zero) == req.side.is_buy() {
                return Err(RejectReason::ReduceOnly);
            }
            if req.sz > szi.abs() {
                match self.config.oversized_reduce_only {
                    OversizedReduceOnly::Reject => return Err(RejectReason::ReduceOnly),
                    OversizedReduceOnly::Clip => req.sz = szi.abs(),
                }
            }
        }
        let market = self.markets.get(&req.coin);
        if tif == Tif::Alo {
            let bid = market.and_then(|m| m.best(Side::Bid));
            let ask = market.and_then(|m| m.best(Side::Ask));
            let crosses = match req.side {
                Side::Bid => ask.is_some_and(|a| req.limit_px >= a),
                Side::Ask => bid.is_some_and(|b| req.limit_px <= b),
            };
            if crosses {
                return Err(RejectReason::BadAloPx { bid, ask });
            }
        }
        let delta = req.side.sign() * req.sz;
        let increase = rules::position_increase(szi, delta);
        if increase > zero {
            let Some(meta) = self.assets.get(&req.coin) else {
                return Err(RejectReason::UnknownAsset);
            };
            let px =
                policy::placement_margin_px(req.side, req.limit_px, self.reference_px(&req.coin));
            let leverage = self.leverage_of(account, &req.coin);
            if rules::tier_for(meta, (szi + delta).abs() * px).max_leverage < leverage {
                return Err(RejectReason::PerpMaxPosition);
            }
            let t = self.totals(acct);
            let free = t.account_value - t.margin_used - t.reserved;
            if increase * px / Decimal::from(leverage) > free {
                return Err(RejectReason::PerpMargin);
            }
        }
        Ok(())
    }

    /// Record a rejected order (it gets an oid and a row in historical orders) and build the
    /// per-order error.
    fn reject(
        &mut self,
        mut order: Order,
        reason: RejectReason,
        fx: &mut Vec<Effect>,
    ) -> PlaceStatus {
        order.status = reason.status();
        let oid = order.oid;
        if let Some(acct) = self.accounts.get_mut(&order.account) {
            // A cloid keeps naming its live order: a rejected reuse must not take it over.
            if let Some(c) = &order.cloid
                && !acct
                    .cloids
                    .get(c)
                    .and_then(|o| self.orders.get(o))
                    .is_some_and(|o| o.status.is_open())
            {
                acct.cloids.insert(c.clone(), oid);
            }
            acct.history.push(order.clone());
        }
        self.orders.insert(oid, order.clone());
        fx.push(Effect::OrderUpdate { order });
        PlaceStatus::Error {
            message: reason.message(),
            oid: Some(oid),
        }
    }

    fn place(
        &mut self,
        account: &Address,
        mut req: OrderRequest,
        builder: Option<BuilderFee>,
        hash: &str,
        fx: &mut Vec<Effect>,
    ) -> PlaceStatus {
        let zero = Decimal::ZERO;
        let now = self.now;
        let oid = self.next_oid;
        self.next_oid += 1;
        let tif = match req.kind {
            OrderKind::Limit { tif } => tif,
            OrderKind::Trigger { .. } => Tif::Gtc,
        };
        let checked = self
            .check_static(&req, builder.as_ref())
            .and_then(|()| self.check_dynamic(account, &mut req, tif));
        let mut order = Order {
            oid,
            account: account.clone(),
            coin: req.coin.clone(),
            side: req.side,
            limit_px: req.limit_px,
            sz: req.sz,
            orig_sz: req.sz,
            reduce_only: req.reduce_only,
            tif,
            cloid: req.cloid.clone(),
            builder,
            timestamp: now,
            status: OrderStatus::Open,
            status_timestamp: now,
            queue: None,
        };
        if let Err(reason) = checked {
            return self.reject(order, reason, fx);
        }

        // Plan the walk through the mirrored book: level by level, capped by the limit price.
        let side = req.side;
        let opp = side.opposite();
        let mut plan: Vec<(Px, Sz)> = Vec::new();
        let mut left = req.sz;
        if tif != Tif::Alo
            && let Some(m) = self.markets.get(&req.coin)
        {
            for level in m.side(opp) {
                if left.is_zero() || better(opp, req.limit_px, level.px) {
                    break;
                }
                let take = m.available(opp, level).min(left);
                if take > zero {
                    plan.push((level.px, take));
                    left -= take;
                }
            }
        }

        // Self-trade prevention (trading-rules 6): the account's own resting orders that the
        // aggressor reaches are canceled, and the aggressor carries on against the book.
        if tif != Tif::Alo {
            let reach = match plan.last() {
                Some((px, _)) if left.is_zero() => *px,
                _ => req.limit_px,
            };
            let own: Vec<Oid> = self
                .resting
                .get(&req.coin)
                .into_iter()
                .flatten()
                .filter(|o| {
                    self.orders.get(o).is_some_and(|r| {
                        r.account == *account && r.side == opp && !better(opp, reach, r.limit_px)
                    })
                })
                .copied()
                .collect();
            for o in own {
                self.finish(o, OrderStatus::SelfTradeCanceled, fx);
            }
        }
        if tif == Tif::Ioc && plan.is_empty() {
            return self.reject(order, RejectReason::IocCancel, fx);
        }

        // Accepted: the order exists and is open before anything fills.
        let market = self.markets.entry(req.coin.clone()).or_default();
        let visible = market.visible_sz(if plan.is_empty() { side } else { opp });
        if plan.is_empty() || !left.is_zero() {
            order.queue = Some(QueueState::at_placement(market.displayed(
                side,
                req.limit_px,
                self.config.visible_levels,
            )));
        }
        self.orders.insert(oid, order.clone());
        self.resting
            .entry(req.coin.clone())
            .or_default()
            .insert(oid);
        if let Some(acct) = self.accounts.get_mut(account) {
            acct.open_orders.insert(oid);
            if let Some(c) = &req.cloid {
                acct.cloids.insert(c.clone(), oid);
            }
            acct.history.push(order.clone());
        }
        fx.push(Effect::OrderUpdate { order });
        if visible > zero && req.sz > visible * self.config.depth_warning_share {
            fx.push(Effect::Warning {
                account: Some(account.clone()),
                warning: Warning::LargeOrder {
                    oid,
                    coin: req.coin.clone(),
                    sz: req.sz,
                    visible_sz: visible,
                },
            });
        }

        let (mut total, mut ntl) = (zero, zero);
        for (px, take) in plan {
            if let Some(m) = self.markets.get_mut(&req.coin) {
                m.consume(opp, px, take);
            }
            self.fill(oid, px, take, true, now, hash, None, fx);
            total += take;
            ntl += px * take;
        }
        if tif == Tif::Ioc && !left.is_zero() {
            self.finish(oid, policy::PARTIAL_IOC_STATUS, fx);
        }
        self.sweep_reduce_only(account, &req.coin, fx);
        if total > zero {
            PlaceStatus::Filled {
                oid,
                total_sz: total,
                avg_px: ntl / total,
                cloid: req.cloid,
            }
        } else {
            PlaceStatus::Resting {
                oid,
                cloid: req.cloid,
            }
        }
    }

    fn cancel(
        &mut self,
        account: &Address,
        coin: &str,
        oid: Option<Oid>,
        fx: &mut Vec<Effect>,
    ) -> CancelStatus {
        let open = oid
            .and_then(|o| self.orders.get(&o))
            .is_some_and(|o| o.account == *account && o.coin == coin && o.status.is_open());
        match oid {
            Some(o) if open => {
                self.finish(o, OrderStatus::Canceled, fx);
                CancelStatus::Success
            }
            _ => CancelStatus::Error(ERR_MISSING_ORDER.into()),
        }
    }

    /// Cancel-and-replace. The replacement gets a new oid and joins the back of the queue. If the
    /// replacement fails the payload checks the original is left alone.
    fn modify(
        &mut self,
        account: &Address,
        m: ModifyRequest,
        hash: &str,
        fx: &mut Vec<Effect>,
    ) -> PlaceStatus {
        let oid = match &m.target {
            OrderRef::Oid(o) => Some(*o),
            OrderRef::Cloid(c) => self
                .accounts
                .get(account)
                .and_then(|a| a.cloids.get(c).copied()),
        };
        let old = oid
            .and_then(|o| self.orders.get(&o))
            .filter(|o| o.account == *account && o.status.is_open())
            .map(|o| (o.oid, o.builder.clone()));
        let Some((oid, builder)) = old else {
            return PlaceStatus::Error {
                message: policy::ERR_MODIFY_MISSING.into(),
                oid: None,
            };
        };
        if let Err(reason) = self.check_static(&m.order, builder.as_ref()) {
            return PlaceStatus::Error {
                message: reason.message(),
                oid: None,
            };
        }
        self.finish(oid, OrderStatus::Canceled, fx);
        self.place(account, m.order, builder, hash, fx)
    }

    fn update_leverage(
        &mut self,
        account: &Address,
        coin: &str,
        is_cross: bool,
        leverage: u32,
    ) -> Result<(), &'static str> {
        let max = self
            .assets
            .get(coin)
            .ok_or(policy::ERR_UNKNOWN_ASSET)?
            .max_leverage;
        if !is_cross {
            return Err(policy::ERR_ISOLATED_UNSUPPORTED);
        }
        if leverage == 0 || leverage > max {
            return Err(policy::ERR_INVALID_LEVERAGE);
        }
        let old = self.leverage_of(account, coin);
        let set = |e: &mut Self, l: u32| {
            if let Some(a) = e.accounts.get_mut(account) {
                a.positions.entry(coin.to_string()).or_default().leverage = Some(l);
            }
        };
        set(self, leverage);
        // Lowering leverage raises the margin the position and its orders lock (section 9.2).
        if leverage < old
            && let Some(acct) = self.accounts.get(account)
        {
            let t = self.totals(acct);
            if (t.margin_used > Decimal::ZERO || t.reserved > Decimal::ZERO)
                && t.account_value < t.margin_used + t.reserved
            {
                set(self, old);
                return Err(policy::ERR_LEVERAGE_MARGIN);
            }
        }
        Ok(())
    }

    // ---------------------------------------------------------------------------------------
    // Orders and fills
    // ---------------------------------------------------------------------------------------

    /// Move an open order to a terminal status.
    fn finish(&mut self, oid: Oid, status: OrderStatus, fx: &mut Vec<Effect>) {
        let now = self.now;
        let Some(order) = self.orders.get_mut(&oid).filter(|o| o.status.is_open()) else {
            return;
        };
        order.status = status;
        order.status_timestamp = now;
        let order = order.clone();
        if let Some(set) = self.resting.get_mut(&order.coin) {
            set.remove(&oid);
        }
        if let Some(acct) = self.accounts.get_mut(&order.account) {
            acct.open_orders.remove(&oid);
            acct.history.push(order.clone());
        }
        fx.push(Effect::OrderUpdate { order });
    }

    /// Execute `sz` of an order at `px`: position, cash, fees, volume, the fill row, and the
    /// `filled` status when nothing remains.
    #[allow(clippy::too_many_arguments)]
    fn fill(
        &mut self,
        oid: Oid,
        px: Px,
        sz: Sz,
        crossed: bool,
        time: TimeMs,
        hash: &str,
        queue: Option<QueueFillInfo>,
        fx: &mut Vec<Effect>,
    ) {
        let Some(order) = self.orders.get_mut(&oid) else {
            return;
        };
        order.sz = (order.sz - sz).max(Decimal::ZERO);
        let done = order.sz.is_zero();
        let (account, coin, side) = (order.account.clone(), order.coin.clone(), order.side);
        let (cloid, builder) = (order.cloid.clone(), order.builder.clone());
        let Some(acct) = self.accounts.get_mut(&account) else {
            return;
        };
        let ntl = px * sz;
        let rate = if crossed {
            self.config.taker_fee_rate
        } else {
            self.config.maker_fee_rate
        };
        let fee = rules::fee(ntl, rate);
        let builder_fee = builder
            .map(|b| rules::builder_fee(ntl, b.fee))
            .filter(|f| !f.is_zero());
        let pos = acct.positions.entry(coin.clone()).or_default();
        let start_position = pos.szi;
        let change = rules::apply_fill(pos.szi, pos.entry_ntl, side, px, sz);
        pos.szi = change.szi;
        pos.entry_ntl = change.entry_ntl;
        pos.funding_since_change = Decimal::ZERO;
        if change.reopened || change.szi.is_zero() {
            pos.funding_since_open = Decimal::ZERO;
        }
        acct.cash -= side.sign() * ntl + fee + builder_fee.unwrap_or_default();
        acct.cum_vlm += ntl;
        let day = acct.daily_vlm.entry(time / MS_PER_DAY).or_default();
        if crossed {
            day.0 += ntl;
        } else {
            day.1 += ntl;
        }
        let tid = self.next_tid;
        self.next_tid += 1;
        let fill = Fill {
            coin,
            px,
            sz,
            side,
            time,
            start_position,
            dir: change.dir,
            closed_pnl: change.closed_pnl,
            hash: hash.to_string(),
            oid,
            crossed,
            fee,
            tid,
            cloid,
            builder_fee,
            fee_token: "USDC".into(),
            queue,
        };
        acct.fills.push(fill.clone());
        fx.push(Effect::Fill { account, fill });
        if done {
            self.finish(oid, OrderStatus::Filled, fx);
        }
    }

    /// Cancel resting reduce-only orders that no longer reduce the position (trading-rules 2.4).
    fn sweep_reduce_only(&mut self, account: &Address, coin: &str, fx: &mut Vec<Effect>) {
        let Some(acct) = self.accounts.get(account) else {
            return;
        };
        let szi = acct.positions.get(coin).map_or(Decimal::ZERO, |p| p.szi);
        let stale: Vec<Oid> = acct
            .open_orders
            .iter()
            .filter(|o| {
                self.orders.get(o).is_some_and(|r| {
                    r.reduce_only
                        && r.coin == coin
                        && (szi.is_zero() || (szi > Decimal::ZERO) == r.side.is_buy())
                })
            })
            .copied()
            .collect();
        for oid in stale {
            self.finish(oid, OrderStatus::ReduceOnlyCanceled, fx);
        }
    }

    /// Rule 2 of the estimator for one real trade row, for every resting paper order it reaches.
    #[allow(clippy::too_many_arguments)]
    fn on_trade(
        &mut self,
        coin: &str,
        time: TimeMs,
        px: Px,
        sz: Sz,
        aggressor: Side,
        hash: &str,
        fx: &mut Vec<Effect>,
    ) {
        self.markets
            .entry(coin.to_string())
            .or_default()
            .apply_trade(time, px, sz, aggressor);
        let side = aggressor.opposite();
        // Orders at or through the trade price, in price-time priority.
        let mut reached: Vec<(Px, Oid)> = self
            .resting
            .get(coin)
            .into_iter()
            .flatten()
            .filter_map(|o| self.orders.get(o))
            .filter(|o| o.side == side && !better(side, px, o.limit_px))
            .map(|o| (o.limit_px, o.oid))
            .collect();
        reached.sort_by(|a, b| match side {
            Side::Bid => b.0.cmp(&a.0).then(a.1.cmp(&b.1)),
            Side::Ask => a.0.cmp(&b.0).then(a.1.cmp(&b.1)),
        });
        let mut paper_used = Decimal::ZERO;
        for (limit_px, oid) in reached {
            let Some(order) = self.orders.get_mut(&oid).filter(|o| o.status.is_open()) else {
                continue;
            };
            let remaining = order.sz;
            let Some(q) = order.queue.as_mut() else {
                continue;
            };
            let Some((mut fill_sz, info)) =
                q.on_trade(time, sz, limit_px != px, remaining, paper_used)
            else {
                continue;
            };
            // The estimate is a real number but an execution is a whole number of lots: round the
            // overflow down, so no fill or position ever has a size the lot rule forbids.
            if let Some(meta) = self.assets.get(coin) {
                fill_sz =
                    fill_sz.round_dp_with_strategy(meta.sz_decimals, RoundingStrategy::ToZero);
                if fill_sz.is_zero() {
                    continue;
                }
            }
            let (account, reduce_only) = (order.account.clone(), order.reduce_only);
            let szi = self
                .accounts
                .get(&account)
                .and_then(|a| a.positions.get(coin))
                .map_or(Decimal::ZERO, |p| p.szi);
            if reduce_only {
                fill_sz = fill_sz.min(szi.abs());
                if fill_sz.is_zero() {
                    self.sweep_reduce_only(&account, coin, fx);
                    continue;
                }
            }
            // Margin is checked again for the resting side when it matches (section 10.1).
            let increase = rules::position_increase(szi, side.sign() * fill_sz);
            if increase > Decimal::ZERO
                && let Some(acct) = self.accounts.get(&account)
            {
                let t = self.totals(acct);
                let need = increase * limit_px / Decimal::from(self.leverage_of(&account, coin));
                if need > t.account_value - t.margin_used {
                    self.finish(oid, OrderStatus::MarginCanceled, fx);
                    continue;
                }
            }
            self.fill(oid, limit_px, fill_sz, false, time, hash, Some(info), fx);
            paper_used += fill_sz;
            self.sweep_reduce_only(&account, coin, fx);
        }
    }

    /// Rules 3-6 for every resting order of `coin` from a full book snapshot.
    fn sample_book(&mut self, coin: &str) {
        let (Some(market), Some(oids)) = (self.markets.get(coin), self.resting.get(coin)) else {
            return;
        };
        for oid in oids {
            if let Some(o) = self.orders.get_mut(oid)
                && let Some(q) = o.queue.as_mut()
            {
                q.on_sample(
                    market.displayed(o.side, o.limit_px, self.config.visible_levels),
                    self.config.cancel_share,
                );
            }
        }
    }

    /// Rules 3-5 from a top-of-book update: it samples the touch and proves that every better
    /// price is empty. It says nothing about deeper levels.
    fn sample_bbo(&mut self, coin: &str, bid: Option<&Level>, ask: Option<&Level>) {
        let Some(oids) = self.resting.get(coin) else {
            return;
        };
        for oid in oids {
            let Some(o) = self.orders.get_mut(oid) else {
                continue;
            };
            let top = if o.side == Side::Bid { bid } else { ask };
            let displayed = match top {
                None => Some(Decimal::ZERO),
                Some(t) if t.px == o.limit_px => Some(t.sz),
                Some(t) if better(o.side, o.limit_px, t.px) => Some(Decimal::ZERO),
                Some(_) => continue,
            };
            if let Some(q) = o.queue.as_mut() {
                q.on_sample(displayed, self.config.cancel_share);
            }
        }
    }

    /// Apply one mainnet funding settlement to every open position in `coin` (trading-rules 8):
    /// `usdc = −szi × oracle × rate`, positive = received.
    fn settle_funding(
        &mut self,
        coin: &str,
        time: TimeMs,
        rate: Decimal,
        oracle_px: Px,
        fx: &mut Vec<Effect>,
    ) {
        for (addr, acct) in self.accounts.iter_mut() {
            let Some(pos) = acct.positions.get_mut(coin).filter(|p| !p.szi.is_zero()) else {
                continue;
            };
            let usdc = policy::round_funding(-pos.szi * oracle_px * rate);
            pos.funding_all_time -= usdc;
            pos.funding_since_open -= usdc;
            pos.funding_since_change -= usdc;
            let payment = FundingPayment {
                time,
                coin: coin.to_string(),
                usdc,
                szi: pos.szi,
                funding_rate: rate,
            };
            acct.cash += usdc;
            acct.funding.push(payment.clone());
            fx.push(Effect::Funding {
                account: addr.clone(),
                payment,
            });
        }
    }

    // ---------------------------------------------------------------------------------------
    // Derived numbers
    // ---------------------------------------------------------------------------------------

    /// The price used for margin and PnL in `coin` (mirrored mark, with fallbacks).
    pub fn reference_px(&self, coin: &str) -> Option<Px> {
        self.markets.get(coin).and_then(Market::reference_px)
    }

    /// The account's leverage setting for `coin`: what `updateLeverage` set, else
    /// `min(20, maxLeverage)`.
    pub fn leverage_of(&self, account: &str, coin: &str) -> u32 {
        self.accounts
            .get(account)
            .and_then(|a| a.positions.get(coin))
            .and_then(|p| p.leverage)
            .unwrap_or_else(|| {
                policy::default_leverage(self.assets.get(coin).map_or(1, |m| m.max_leverage))
            })
            .max(1)
    }

    fn leverage_in(&self, acct: &Account, coin: &str) -> u32 {
        acct.positions
            .get(coin)
            .and_then(|p| p.leverage)
            .unwrap_or_else(|| {
                policy::default_leverage(self.assets.get(coin).map_or(1, |m| m.max_leverage))
            })
            .max(1)
    }

    fn totals(&self, acct: &Account) -> Totals {
        let zero = Decimal::ZERO;
        let mut t = Totals {
            account_value: acct.cash,
            ntl: zero,
            margin_used: zero,
            maintenance: zero,
            reserved: zero,
        };
        for (coin, pos) in acct.positions.iter().filter(|(_, p)| !p.szi.is_zero()) {
            let mark = self.reference_px(coin).unwrap_or_else(|| pos.entry_px());
            let value = pos.szi.abs() * mark;
            t.account_value += pos.szi * mark;
            t.ntl += value;
            t.margin_used += value / Decimal::from(self.leverage_in(acct, coin));
            t.maintenance += match self.assets.get(coin) {
                Some(meta) => rules::maintenance_margin(meta, value),
                None => value / Decimal::TWO,
            };
        }
        for o in acct
            .open_orders
            .iter()
            .filter_map(|o| self.orders.get(o))
            .filter(|o| !o.reduce_only)
        {
            let szi = acct.positions.get(&o.coin).map_or(zero, |p| p.szi);
            let increase = rules::position_increase(szi, o.side.sign() * o.sz);
            t.reserved += policy::resting_order_reserve(
                increase,
                o.limit_px,
                self.leverage_in(acct, &o.coin),
            );
        }
        t
    }

    // ---------------------------------------------------------------------------------------
    // Views
    // ---------------------------------------------------------------------------------------

    /// Current exchange time: the latest time any event or command carried.
    pub fn now(&self) -> TimeMs {
        self.now
    }

    /// The configuration.
    pub fn config(&self) -> &EngineConfig {
        &self.config
    }

    /// Metadata of `coin`, if mirrored.
    pub fn asset(&self, coin: &str) -> Option<&AssetMeta> {
        self.assets.get(coin)
    }

    /// Metadata of the asset with wire id `asset_id` (the `a` of an order action).
    pub fn asset_by_id(&self, asset_id: u32) -> Option<&AssetMeta> {
        self.assets.values().find(|a| a.asset_id == asset_id)
    }

    /// The mirrored market of `coin`.
    pub fn market(&self, coin: &str) -> Option<&Market> {
        self.markets.get(coin)
    }

    /// Replace the configuration, keeping all state. Used by the server after loading a snapshot
    /// so that the operator's current settings win over the ones stored with the state. The
    /// order-id counter is not touched.
    pub fn set_config(&mut self, config: EngineConfig) {
        self.config = config;
    }

    /// Addresses of every paper account, in address order.
    pub fn account_addresses(&self) -> Vec<&str> {
        self.accounts.keys().map(String::as_str).collect()
    }

    /// Admin: put an account back to a fresh state with `balance` (or the configured starting
    /// balance). Its open orders are canceled first (one [`Effect::OrderUpdate`] each), then
    /// positions, fills, funding, order history and counters are dropped. Registered agents are
    /// kept. Creates the account when it does not exist.
    pub fn reset_account(&mut self, address: &str, balance: Option<Usd>) -> Vec<Effect> {
        let mut fx = Vec::new();
        let open: Vec<Oid> = self
            .accounts
            .get(address)
            .map(|a| a.open_orders.iter().copied().collect())
            .unwrap_or_default();
        for oid in open {
            self.finish(oid, OrderStatus::Canceled, &mut fx);
        }
        self.orders.retain(|_, o| o.account != address);
        self.pending.retain(|(_, s)| s.account != address);
        self.accounts.insert(
            address.to_string(),
            Account {
                cash: balance.unwrap_or(self.config.starting_balance),
                ..Account::default()
            },
        );
        fx
    }

    /// True when `address` has a paper account.
    pub fn has_account(&self, address: &str) -> bool {
        self.accounts.contains_key(address)
    }

    /// Raw stored state of an account.
    pub fn account(&self, address: &str) -> Option<&Account> {
        self.accounts.get(address)
    }

    /// The account a signer acts for: itself when it is an account, else its master when it is a
    /// registered agent.
    pub fn resolve_signer(&self, signer: &str) -> Option<&str> {
        match self.accounts.get_key_value(signer) {
            Some((k, _)) => Some(k.as_str()),
            None => self.agents.get(signer).map(String::as_str),
        }
    }

    /// Agent wallets registered for `master`.
    pub fn agents_of(&self, master: &str) -> Vec<&str> {
        self.agents
            .iter()
            .filter(|(_, m)| m.as_str() == master)
            .map(|(a, _)| a.as_str())
            .collect()
    }

    /// `clearinghouseState` with every identity of trading-rules section 12 recomputed from the
    /// latest mark prices. An unknown address gets the all-zero state.
    pub fn clearinghouse_state(&self, address: &str) -> ClearinghouseState {
        let zero = Decimal::ZERO;
        let empty = Account::default();
        let acct = self.accounts.get(address).unwrap_or(&empty);
        let t = self.totals(acct);
        let mut asset_positions = Vec::new();
        for (coin, pos) in acct.positions.iter().filter(|(_, p)| !p.szi.is_zero()) {
            let mark = self.reference_px(coin).unwrap_or_else(|| pos.entry_px());
            let leverage = self.leverage_in(acct, coin);
            let entry_px = pos.entry_px();
            let position_value = pos.szi.abs() * mark;
            let unrealized_pnl = pos.szi * (mark - entry_px);
            let equity_at_entry = pos.entry_ntl / Decimal::from(leverage);
            let meta = self.assets.get(coin);
            asset_positions.push(PositionView {
                coin: coin.clone(),
                szi: pos.szi,
                leverage,
                entry_px,
                position_value,
                unrealized_pnl,
                return_on_equity: if equity_at_entry.is_zero() {
                    zero
                } else {
                    unrealized_pnl / equity_at_entry
                },
                liquidation_px: meta.and_then(|m| {
                    rules::liquidation_px(m, pos.szi, mark, t.account_value - t.maintenance)
                }),
                margin_used: position_value / Decimal::from(leverage),
                max_leverage: meta.map_or(leverage, |m| m.max_leverage),
                cum_funding: CumFunding {
                    all_time: pos.funding_all_time,
                    since_open: pos.funding_since_open,
                    since_change: pos.funding_since_change,
                },
            });
        }
        let summary = MarginSummary {
            account_value: t.account_value,
            total_ntl_pos: t.ntl,
            total_raw_usd: acct.cash,
            total_margin_used: t.margin_used,
        };
        let locked = t.margin_used.max(t.ntl / Decimal::TEN) + t.reserved;
        ClearinghouseState {
            cross_margin_summary: summary.clone(),
            margin_summary: summary,
            cross_maintenance_margin_used: t.maintenance,
            withdrawable: (t.account_value - locked).max(zero),
            asset_positions,
            time: self.now,
        }
    }

    /// Open orders, newest first (`openOrders` / `frontendOpenOrders`).
    pub fn open_orders(&self, address: &str) -> Vec<Order> {
        let Some(acct) = self.accounts.get(address) else {
            return Vec::new();
        };
        acct.open_orders
            .iter()
            .rev()
            .filter_map(|o| self.orders.get(o))
            .cloned()
            .collect()
    }

    /// One order with its status (`orderStatus`). Scoped to `address`: another account's order is
    /// unknown. A cloid resolves to the latest order that used it.
    pub fn order_status(&self, address: &str, order: &OrderRef) -> Option<Order> {
        let acct = self.accounts.get(address)?;
        let oid = match order {
            OrderRef::Oid(o) => *o,
            OrderRef::Cloid(c) => *acct.cloids.get(c)?,
        };
        self.orders
            .get(&oid)
            .filter(|o| o.account == address)
            .cloned()
    }

    /// Fills, newest first, at most `limit` (`userFills`).
    pub fn fills(&self, address: &str, limit: usize) -> Vec<Fill> {
        let Some(acct) = self.accounts.get(address) else {
            return Vec::new();
        };
        acct.fills.iter().rev().take(limit).cloned().collect()
    }

    /// Fills with `start <= time <= end`, oldest first, at most `limit` (`userFillsByTime`).
    pub fn fills_by_time(
        &self,
        address: &str,
        start: TimeMs,
        end: Option<TimeMs>,
        limit: usize,
    ) -> Vec<Fill> {
        let Some(acct) = self.accounts.get(address) else {
            return Vec::new();
        };
        let end = end.unwrap_or(TimeMs::MAX);
        acct.fills
            .iter()
            .filter(|f| f.time >= start && f.time <= end)
            .take(limit)
            .cloned()
            .collect()
    }

    /// One row per order status change, newest first, at most `limit` (`historicalOrders`). Each
    /// row is the order as it was at that change, with `status` and `status_timestamp`.
    pub fn historical_orders(&self, address: &str, limit: usize) -> Vec<Order> {
        let Some(acct) = self.accounts.get(address) else {
            return Vec::new();
        };
        acct.history.iter().rev().take(limit).cloned().collect()
    }

    /// Funding payments with `start <= time <= end`, oldest first, at most `limit` (`userFunding`).
    pub fn funding_history(
        &self,
        address: &str,
        start: TimeMs,
        end: Option<TimeMs>,
        limit: usize,
    ) -> Vec<FundingPayment> {
        let Some(acct) = self.accounts.get(address) else {
            return Vec::new();
        };
        let end = end.unwrap_or(TimeMs::MAX);
        acct.funding
            .iter()
            .filter(|f| f.time >= start && f.time <= end)
            .take(limit)
            .cloned()
            .collect()
    }

    /// Fee schedule and the account's daily paper volume (`userFees`).
    pub fn fees(&self, address: &str) -> FeeView {
        let daily_user_vlm = self
            .accounts
            .get(address)
            .map(|a| {
                a.daily_vlm
                    .iter()
                    .map(|(day, (cross, add))| DailyVolume {
                        day: *day,
                        user_cross: *cross,
                        user_add: *add,
                    })
                    .collect()
            })
            .unwrap_or_default();
        FeeView {
            cross: self.config.taker_fee_rate,
            add: self.config.maker_fee_rate,
            user_cross_rate: self.config.taker_fee_rate,
            user_add_rate: self.config.maker_fee_rate,
            daily_user_vlm,
        }
    }

    /// Request counters (`userRateLimit`): `nRequestsCap = 10000 + floor(cumVlm)`.
    pub fn rate_limit(&self, address: &str) -> RateLimitView {
        let (cum_vlm, used) = self
            .accounts
            .get(address)
            .map_or((Decimal::ZERO, 0), |a| (a.cum_vlm, a.n_requests));
        let earned = u64::try_from(cum_vlm.floor()).unwrap_or(u64::MAX);
        RateLimitView {
            cum_vlm,
            n_requests_used: used,
            n_requests_cap: policy::RATE_LIMIT_BASE_CAP.saturating_add(earned),
            n_requests_surplus: 0,
        }
    }
}
