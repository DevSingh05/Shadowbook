//! The session ledger behind `portfolio` and the leaderboard: every way money moves changes
//! PnL exactly once, or not at all, in each of the three ledgers (first perp dex, every perp
//! dex, the whole account). The numbers are worked out by hand.

use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use sb_core::{AssetMeta, Level, MarginTier, MarketEvent, Side, SpotPairMeta, SpotToken};
use sb_engine::*;
use sb_recorder::{Input, SessionCapital};

const A: &str = "0x00000000000000000000000000000000000000aa";
const B: &str = "0x00000000000000000000000000000000000000bb";
const SUB: &str = "0x00000000000000000000000000000000000000c1";
const VAULT: &str = "0x00000000000000000000000000000000000000d1";
const BTC: &str = "BTC";
const XYZ: &str = "xyz:XYZ100";
const PURR: &str = "PURR/USDC";
const YES: &str = "#520";

fn perp(coin: &str, id: u32, sz_decimals: u32, max: u32) -> AssetMeta {
    AssetMeta {
        coin: coin.into(),
        asset_id: id,
        sz_decimals,
        max_leverage: max,
        margin_tiers: vec![MarginTier {
            lower_bound: Decimal::ZERO,
            max_leverage: max,
        }],
        only_isolated: false,
        no_cross: false,
        is_delisted: false,
        spot: None,
        deployer_fee_scale: None,
        growth_mode: false,
        collateral_token: 0,
    }
}

fn token(name: &str, index: u32) -> SpotToken {
    SpotToken {
        index,
        name: name.into(),
        sz_decimals: 0,
        wei_decimals: 8,
    }
}

fn spot(coin: &str, id: u32, base: SpotToken) -> AssetMeta {
    let mut a = perp(coin, id, 0, 1);
    a.margin_tiers.clear();
    a.spot = Some(SpotPairMeta {
        base,
        quote: token("USDC", 0),
    });
    a
}

fn book(coin: &str, t: u64, bid: Decimal, ask: Decimal) -> MarketEvent {
    let lv = |px| Level {
        px,
        sz: dec!(1000),
        n: 1,
    };
    MarketEvent::Book {
        coin: coin.into(),
        time_ms: t,
        bids: vec![lv(bid)],
        asks: vec![lv(ask)],
    }
}

fn mark(coin: &str, t: u64, px: Decimal) -> MarketEvent {
    MarketEvent::AssetCtx {
        coin: coin.into(),
        time_ms: t,
        mark_px: px,
        oracle_px: px,
        mid_px: None,
        funding: Decimal::ZERO,
        open_interest: Decimal::ZERO,
    }
}

fn usdc() -> TokenRef {
    TokenRef {
        name: "USDC".into(),
        index: 0,
    }
}

/// An engine and its ledger, fed the way the server feeds them: each input, then its effects.
struct T {
    e: Engine,
    c: SessionCapital,
    req: u64,
    t: u64,
}

impl T {
    /// BTC (book 59118 / 59119, mark 59119), `xyz:XYZ100`, PURR/USDC (mid 2) and the Yes side
    /// of outcome 52 (mid 0.5).
    fn new() -> Self {
        let e = Engine::new(EngineConfig::default());
        let c = SessionCapital::new(&e);
        let mut t = T { e, c, req: 0, t: 1 };
        let mut yes = spot(YES, 100_000_520, token("+520", 100_000_520));
        yes.asset_id = 100_000_520;
        t.ev(MarketEvent::Meta {
            time_ms: 1,
            assets: vec![
                perp(BTC, 0, 5, 40),
                perp(XYZ, 110_000, 4, 30),
                spot(PURR, 10_000, token("PURR", 1)),
                yes,
            ],
        });
        t.ev(book(BTC, 1000, dec!(59118), dec!(59119)));
        t.ev(mark(BTC, 1000, dec!(59119)));
        t.ev(book(PURR, 1000, dec!(1.99), dec!(2.01)));
        t.ev(book(YES, 1000, dec!(0.49), dec!(0.51)));
        t
    }

    fn ev(&mut self, ev: MarketEvent) -> Vec<Effect> {
        self.t = self.t.max(ev.time_ms());
        self.apply(Input::Event(ev))
    }

    fn apply(&mut self, input: Input) -> Vec<Effect> {
        let (_, fx) = input.apply(&mut self.e);
        self.c.input(&input, &self.e);
        self.c.results(&fx, &self.e);
        fx
    }

    fn cmd(&mut self, account: &str, command: Command) -> Vec<Effect> {
        self.req += 1;
        let fx = self.apply(Input::Execute(Submission {
            request_id: self.req,
            account: account.into(),
            apply_at: 0,
            command,
            tx_hash: None,
        }));
        let ok = fx.iter().any(|e| {
            matches!(
                e,
                Effect::CommandResult {
                    outcome: CommandOutcome::Default | CommandOutcome::Order(_),
                    ..
                }
            )
        });
        assert!(ok, "{fx:?}");
        fx
    }

    fn buy(&mut self, account: &str, coin: &str, px: Decimal, sz: Decimal) -> Fill {
        let fx = self.cmd(
            account,
            Command::Order {
                orders: vec![OrderRequest {
                    coin: coin.into(),
                    side: Side::Bid,
                    limit_px: px,
                    sz,
                    reduce_only: false,
                    kind: OrderKind::Limit { tif: Tif::Ioc },
                    cloid: None,
                }],
                grouping: Grouping::Na,
                builder: None,
            },
        );
        fx.into_iter()
            .find_map(|e| match e {
                Effect::Fill { fill, .. } => Some(fill),
                _ => None,
            })
            .expect("a fill")
    }

    fn open(&mut self, account: &str, balance: Decimal) {
        self.cmd(
            account,
            Command::CreateAccount {
                balance: Some(balance),
            },
        );
    }

    /// `(first, perp, total)` PnL now.
    fn pnl(&self, a: &str) -> (Decimal, Decimal, Decimal) {
        let first = self.e.clearinghouse_state(a).margin_summary.account_value;
        (
            self.c.get(a).pnl(first),
            self.c.perp(a).pnl(self.e.perp_value(a)),
            self.c.total(a).pnl(self.e.total_value(a)),
        )
    }

    fn transfer(&mut self, from: Pool, to: Pool, amount: Decimal) {
        self.cmd(
            A,
            Command::Transfer {
                from,
                to,
                token: usdc(),
                amount,
            },
        );
    }
}

const ZERO: (Decimal, Decimal, Decimal) = (Decimal::ZERO, Decimal::ZERO, Decimal::ZERO);

#[test]
fn deposits_and_moves_between_balances_are_never_pnl() {
    let mut t = T::new();
    t.open(A, dec!(1000));
    t.cmd(A, Command::Fund { amount: dec!(500) });
    // usdClassTransfer to spot and sendAsset to the xyz dex.
    t.transfer(Pool::Perp(String::new()), Pool::Spot, dec!(300));
    t.transfer(
        Pool::Perp(String::new()),
        Pool::Perp("xyz".into()),
        dec!(100),
    );
    // A sub-account gets 200 of perp USDC and 50 of spot USDC.
    t.cmd(
        A,
        Command::CreateSubAccount {
            sub: SUB.into(),
            name: "s".into(),
        },
    );
    for (pool, amount) in [
        (Pool::Perp(String::new()), dec!(200)),
        (Pool::Spot, dec!(50)),
    ] {
        t.cmd(
            A,
            Command::SubAccountTransfer {
                sub: SUB.into(),
                is_deposit: true,
                pool,
                token: usdc(),
                amount,
            },
        );
    }
    // A vault led by A with 100.
    t.cmd(
        A,
        Command::CreateVault {
            vault: VAULT.into(),
            name: "paper vault".into(),
            description: "a paper vault".into(),
            initial: dec!(100),
        },
    );
    // Values: first dex 1500 - 300 - 100 - 200 - 100 = 800; xyz 100; spot 300 - 50 = 250;
    // vault shares 100. Total 1250 = 1500 in, 250 to the sub-account.
    assert_eq!(
        t.e.clearinghouse_state(A).margin_summary.account_value,
        dec!(800)
    );
    assert_eq!(t.e.perp_value(A), dec!(900));
    assert_eq!(t.e.spot_value(A), dec!(250));
    assert_eq!(t.e.total_value(A), dec!(1250));
    for x in [A, SUB, VAULT] {
        assert_eq!(t.pnl(x), ZERO, "{x}");
    }
    // Net flows per ledger: first 500 - 300 - 100 - 200 - 100; perp 500 - 300 - 200 - 100 (the
    // xyz move stays inside); total 500 - 250 (spot and vault moves stay inside).
    assert_eq!(t.c.get(A).net, dec!(-200));
    assert_eq!(t.c.perp(A).net, dec!(-100));
    assert_eq!(t.c.total(A).net, dec!(250));
    assert_eq!(t.c.total(SUB).net, dec!(250));
    assert_eq!(t.c.perp(SUB).net, dec!(200));
    assert_eq!(t.c.total(VAULT).net, dec!(100));

    // Back again: still no PnL.
    t.transfer(Pool::Spot, Pool::Perp(String::new()), dec!(250));
    t.transfer(
        Pool::Perp("xyz".into()),
        Pool::Perp(String::new()),
        dec!(100),
    );
    t.cmd(
        A,
        Command::SubAccountTransfer {
            sub: SUB.into(),
            is_deposit: false,
            pool: Pool::Perp(String::new()),
            token: usdc(),
            amount: dec!(200),
        },
    );
    for x in [A, SUB, VAULT] {
        assert_eq!(t.pnl(x), ZERO, "{x}");
    }
}

#[test]
fn a_spot_token_sent_to_a_sub_account_moves_its_value_not_pnl() {
    let mut t = T::new();
    t.open(A, dec!(1000));
    t.transfer(Pool::Perp(String::new()), Pool::Spot, dec!(500));
    // 100 PURR at 2.01; spot taker fee 0.07% of the 100 PURR received: 0.07 PURR.
    let f = t.buy(A, PURR, dec!(2.01), dec!(100));
    assert_eq!(
        (f.px, f.fee, f.fee_token.as_str()),
        (dec!(2.01), dec!(0.07), "PURR")
    );
    // Value: perp 500, spot 500 - 201 = 299 USDC + 99.93 PURR at the mid 2.00 = 199.86.
    // Total 998.86: PnL -1.14 (bought 1 cent over the mid, and the fee).
    assert_eq!(t.e.total_value(A), dec!(998.86));
    let before = t.pnl(A);
    assert_eq!(before, (dec!(0), dec!(0), dec!(-1.14)));
    t.cmd(
        A,
        Command::CreateSubAccount {
            sub: SUB.into(),
            name: "s".into(),
        },
    );
    t.cmd(
        A,
        Command::SubAccountTransfer {
            sub: SUB.into(),
            is_deposit: true,
            pool: Pool::Spot,
            token: TokenRef {
                name: "PURR".into(),
                index: 1,
            },
            amount: dec!(50),
        },
    );
    // 50 PURR at 2.00 = 100 leave A's total and arrive in the sub-account's.
    assert_eq!(t.c.total(A).net, dec!(-100));
    assert_eq!(t.pnl(A), before);
    assert_eq!(t.pnl(SUB), ZERO);
    // The price moves: both hold PURR, both make PnL on it, once.
    t.ev(book(PURR, 2000, dec!(2.19), dec!(2.21)));
    assert_eq!(t.pnl(SUB).2, dec!(10));
    assert_eq!(t.pnl(A).2, dec!(-1.14) + dec!(49.93) * dec!(0.2));
}

#[test]
fn fees_funding_and_marks_are_pnl_once_in_every_ledger() {
    let mut t = T::new();
    t.open(A, dec!(1000));
    // 0.1 BTC at 59119: taker fee 0.045% of 5911.9 = 2.660355.
    let f = t.buy(A, BTC, dec!(59119), dec!(0.1));
    assert_eq!(f.fee, dec!(2.660355));
    let fee = dec!(-2.660355);
    assert_eq!(t.pnl(A), (fee, fee, fee));
    // Funding at 0.01% on an oracle of 59000: the long pays 0.1 x 59000 x 0.0001 = 0.59.
    t.ev(MarketEvent::FundingSettlement {
        coin: BTC.into(),
        time_ms: 3_600_000,
        rate: dec!(0.0001),
        oracle_px: dec!(59000),
    });
    let paid = fee - dec!(0.59);
    assert_eq!(t.pnl(A), (paid, paid, paid));
    // The mark rises 881: +88.1 unrealized.
    t.ev(mark(BTC, 3_600_001, dec!(60000)));
    let up = paid + dec!(88.1);
    assert_eq!(t.pnl(A), (up, up, up));
    // Moving USDC to spot changes the perp value, not any PnL.
    t.transfer(Pool::Perp(String::new()), Pool::Spot, dec!(100));
    assert_eq!(t.pnl(A), (up, up, up));
}

#[test]
fn a_liquidation_is_pnl_once() {
    let mut t = T::new();
    t.open(A, dec!(1000));
    t.buy(A, BTC, dec!(59119), dec!(0.1));
    // The book falls to 49700 / 49800 and the mark to 49767: liquidated at 49700 with the
    // taker fee 0.045% of 4970 = 2.2365. Value 997.339645 - 941.9 - 2.2365 = 53.203145
    // (the engine's worked example), so PnL is 53.203145 - 1000.
    t.ev(book(BTC, 2000, dec!(49700), dec!(49800)));
    let fx = t.ev(mark(BTC, 3000, dec!(49767)));
    assert!(
        fx.iter().any(|e| matches!(e, Effect::Liquidation { .. })),
        "{fx:?}"
    );
    assert_eq!(
        t.e.clearinghouse_state(A).margin_summary.account_value,
        dec!(53.203145)
    );
    let lost = dec!(-946.796855);
    assert_eq!(t.pnl(A), (lost, lost, lost));
    // The liquidation fill counts as volume, like any fill: 0.1 x 49700 = 4970, after the
    // opening 5911.90.
    assert_eq!(t.c.volume(A), (dec!(10881.90), dec!(10881.90)));
}

#[test]
fn outcome_shares_are_valued_and_settlement_is_pnl_once() {
    let mut t = T::new();
    t.open(A, dec!(1000));
    t.transfer(Pool::Perp(String::new()), Pool::Spot, dec!(100));
    // 100 Yes at 0.51: opening an outcome position is free.
    let f = t.buy(A, YES, dec!(0.51), dec!(100));
    assert_eq!(f.fee, dec!(0));
    // Shares at the mid 0.50: total 900 + 49 + 50 = 999, PnL -1. They are spot: the perp
    // ledgers see only the 100 moved out.
    assert_eq!(t.e.total_value(A), dec!(999));
    assert_eq!(t.pnl(A), (dec!(0), dec!(0), dec!(-1)));
    // Yes settles at 1: 100 USDC less the 0.07% taker rate on the payout, 0.07.
    t.ev(MarketEvent::OutcomeSettled {
        time_ms: 5000,
        outcome: 52,
        settle_fraction: dec!(1),
    });
    assert_eq!(t.e.spot_value(A), dec!(148.93));
    // Total 1048.93: the 50 the shares gained at settlement less the fee, counted once.
    assert_eq!(t.pnl(A), (dec!(0), dec!(0), dec!(48.93)));
    // Volume: the buy (51.00) and the settlement fill (100.00); neither is a perp fill.
    assert_eq!(t.c.volume(A), (dec!(151.00), dec!(0)));
}

#[test]
fn vault_deposits_withdrawals_and_distributions_move_value_not_pnl() {
    let mut t = T::new();
    t.open(A, dec!(1000));
    t.open(B, dec!(1000));
    t.cmd(
        A,
        Command::CreateVault {
            vault: VAULT.into(),
            name: "paper vault".into(),
            description: "a paper vault".into(),
            initial: dec!(400),
        },
    );
    t.cmd(
        B,
        Command::VaultTransfer {
            vault: VAULT.into(),
            is_deposit: true,
            amount: dec!(600),
        },
    );
    t.cmd(
        A,
        Command::VaultDistribute {
            vault: VAULT.into(),
            amount: dec!(100),
        },
    );
    t.cmd(
        A,
        Command::VaultTransfer {
            vault: VAULT.into(),
            is_deposit: false,
            amount: dec!(50),
        },
    );
    // Holders' whole values do not change: A 1000 = 600 perp + 40 + 50 back + 310 in shares.
    assert_eq!(t.e.total_value(A), dec!(1000));
    assert_eq!(t.e.perp_value(A), dec!(690));
    for x in [A, B, VAULT] {
        assert_eq!(t.pnl(x), ZERO, "{x}");
    }
    // Perp ledgers count the vault moves as flows; the total ledger does not.
    assert_eq!(t.c.perp(A).net, dec!(-310));
    assert_eq!(t.c.total(A).net, dec!(0));
    assert_eq!(t.c.total(VAULT).net, dec!(850));
}
