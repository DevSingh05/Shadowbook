//! Shared helpers for the engine's integration tests.
#![allow(dead_code)]

use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use sb_core::{AssetMeta, Level, MarginTier, MarketEvent, Side};
use sb_engine::*;

pub const BTC: &str = "BTC";
pub const ETH: &str = "ETH";
pub const A: &str = "0x00000000000000000000000000000000000000aa";
pub const B: &str = "0x00000000000000000000000000000000000000bb";

pub fn asset(
    coin: &str,
    id: u32,
    sz_decimals: u32,
    max: u32,
    tiers: &[(Decimal, u32)],
) -> AssetMeta {
    AssetMeta {
        coin: coin.into(),
        asset_id: id,
        sz_decimals,
        max_leverage: max,
        margin_tiers: tiers
            .iter()
            .map(|(lb, l)| MarginTier {
                lower_bound: *lb,
                max_leverage: *l,
            })
            .collect(),
        only_isolated: false,
        no_cross: false,
        is_delisted: false,
        spot: None,
        deployer_fee_scale: None,
        growth_mode: false,
        collateral_token: 0,
    }
}

/// The four recorded markets with their live `meta` values (trading-rules 9.3, 10.2).
pub fn metas() -> Vec<AssetMeta> {
    vec![
        asset(BTC, 0, 5, 40, &[(dec!(0), 40), (dec!(150000000), 20)]),
        asset(ETH, 1, 4, 25, &[(dec!(0), 25), (dec!(100000000), 15)]),
        asset("ENA", 2, 0, 10, &[(dec!(0), 10), (dec!(20000000), 5)]),
        asset("xyz:XYZ100", 110000, 4, 30, &[]),
    ]
}

pub fn lv(px: Decimal, sz: Decimal) -> Level {
    Level { px, sz, n: 1 }
}

pub fn levels(side: &[(Decimal, Decimal)]) -> Vec<Level> {
    side.iter().map(|(p, s)| lv(*p, *s)).collect()
}

pub fn book(
    coin: &str,
    t: u64,
    bids: &[(Decimal, Decimal)],
    asks: &[(Decimal, Decimal)],
) -> MarketEvent {
    MarketEvent::Book {
        coin: coin.into(),
        time_ms: t,
        bids: levels(bids),
        asks: levels(asks),
    }
}

pub fn bbo(coin: &str, t: u64, bid: (Decimal, Decimal), ask: (Decimal, Decimal)) -> MarketEvent {
    MarketEvent::Bbo {
        coin: coin.into(),
        time_ms: t,
        bid: Some(lv(bid.0, bid.1)),
        ask: Some(lv(ask.0, ask.1)),
    }
}

pub fn trade(coin: &str, t: u64, px: Decimal, sz: Decimal, aggressor: Side) -> MarketEvent {
    MarketEvent::Trade {
        coin: coin.into(),
        time_ms: t,
        px,
        sz,
        aggressor,
        tid: t,
        hash: format!("0xfeed{t:060x}"),
    }
}

pub fn ctx(coin: &str, t: u64, mark: Decimal, oracle: Decimal) -> MarketEvent {
    MarketEvent::AssetCtx {
        coin: coin.into(),
        time_ms: t,
        mark_px: mark,
        oracle_px: oracle,
        mid_px: None,
        funding: dec!(0.0000125),
        open_interest: dec!(0),
    }
}

pub fn limit(coin: &str, side: Side, px: Decimal, sz: Decimal, tif: Tif) -> OrderRequest {
    OrderRequest {
        coin: coin.into(),
        side,
        limit_px: px,
        sz,
        reduce_only: false,
        kind: OrderKind::Limit { tif },
        cloid: None,
    }
}

pub fn fills_of(fx: &[Effect]) -> Vec<Fill> {
    fx.iter()
        .filter_map(|e| match e {
            Effect::Fill { fill, .. } => Some(fill.clone()),
            _ => None,
        })
        .collect()
}

pub fn updates_of(fx: &[Effect]) -> Vec<Order> {
    fx.iter()
        .filter_map(|e| match e {
            Effect::OrderUpdate { order } => Some(order.clone()),
            _ => None,
        })
        .collect()
}

pub fn outcome_of(fx: &[Effect]) -> CommandOutcome {
    fx.iter()
        .rev()
        .find_map(|e| match e {
            Effect::CommandResult { outcome, .. } => Some(outcome.clone()),
            _ => None,
        })
        .expect("command result")
}

/// An engine with the BTC book of trading-rules 7.5 / 11.4 (best ask 59119.0, mark 59119.0).
pub struct H {
    pub e: Engine,
    pub req: u64,
    pub fx: Vec<Effect>,
}

impl H {
    pub fn new() -> Self {
        Self::with(EngineConfig::default())
    }

    pub fn with(config: EngineConfig) -> Self {
        let mut h = H {
            e: Engine::new(config),
            req: 0,
            fx: Vec::new(),
        };
        h.ev(MarketEvent::Meta {
            time_ms: 1,
            assets: metas(),
        });
        h.ev(book(
            BTC,
            1000,
            &[(dec!(59118), dec!(1.0)), (dec!(59117), dec!(2.0))],
            &[
                (dec!(59119), dec!(0.5)),
                (dec!(59120), dec!(1.0)),
                (dec!(59121), dec!(2.0)),
            ],
        ));
        h.ev(ctx(BTC, 1000, dec!(59119), dec!(59149.6)));
        h
    }

    /// Apply an event; effects are returned and also appended to `self.fx`.
    pub fn ev(&mut self, ev: MarketEvent) -> Vec<Effect> {
        let fx = self.e.apply_event(&ev);
        self.fx.extend(fx.clone());
        fx
    }

    pub fn sub(&mut self, account: &str, at: u64, command: Command) -> Submission {
        self.req += 1;
        Submission {
            request_id: self.req,
            account: account.into(),
            apply_at: at,
            command,
            tx_hash: None,
        }
    }

    /// Apply a command immediately.
    pub fn cmd(&mut self, account: &str, command: Command) -> (CommandOutcome, Vec<Effect>) {
        let s = self.sub(account, 0, command);
        let fx = self.e.execute(s);
        self.fx.extend(fx.clone());
        (outcome_of(&fx), fx)
    }

    pub fn open(&mut self, account: &str, balance: Decimal) {
        let (o, _) = self.cmd(
            account,
            Command::CreateAccount {
                balance: Some(balance),
            },
        );
        assert_eq!(o, CommandOutcome::Default);
    }

    /// Place one order and return its status and the effects.
    pub fn place(&mut self, account: &str, order: OrderRequest) -> (PlaceStatus, Vec<Effect>) {
        let (o, fx) = self.cmd(
            account,
            Command::Order {
                orders: vec![order],
                grouping: Grouping::Na,
                builder: None,
            },
        );
        match o {
            CommandOutcome::Order(mut s) if s.len() == 1 => (s.remove(0), fx),
            other => panic!("unexpected outcome {other:?}"),
        }
    }

    pub fn err(&mut self, account: &str, order: OrderRequest) -> String {
        match self.place(account, order).0 {
            PlaceStatus::Error { message, oid } => {
                assert!(oid.is_some(), "rejected orders get an oid");
                message
            }
            other => panic!("expected an error, got {other:?}"),
        }
    }

    pub fn resting(&mut self, account: &str, order: OrderRequest) -> Oid {
        match self.place(account, order).0 {
            PlaceStatus::Resting { oid, .. } => oid,
            other => panic!("expected resting, got {other:?}"),
        }
    }

    pub fn status(&self, account: &str, oid: Oid) -> OrderStatus {
        self.e
            .order_status(account, &OrderRef::Oid(oid))
            .expect("order")
            .status
    }
}
