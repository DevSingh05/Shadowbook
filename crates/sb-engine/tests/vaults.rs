//! Vaults (`sb_engine::vault`): creation, deposits for shares, the lockup, withdrawals with the
//! leader's profit share, the leader's 5% floor, `vaultModify`, `vaultDistribute`, the market
//! rule, and serialization of old states.

mod common;

use common::*;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use sb_core::Side;
use sb_engine::*;

const V: &str = "0x00000000000000000000000000000000000000f1";
const DAY: u64 = 86_400_000;

fn create(h: &mut H, leader: &str, initial: Decimal) -> CommandOutcome {
    h.cmd(
        leader,
        Command::CreateVault {
            vault: V.into(),
            name: "Momentum".into(),
            description: "A paper momentum vault".into(),
            initial,
        },
    )
    .0
}

fn transfer(h: &mut H, user: &str, deposit: bool, amount: Decimal) -> CommandOutcome {
    h.cmd(
        user,
        Command::VaultTransfer {
            vault: V.into(),
            is_deposit: deposit,
            amount,
        },
    )
    .0
}

fn cash(h: &H, a: &str) -> Decimal {
    h.e.account(a).expect("account").cash
}

fn error(o: CommandOutcome) -> String {
    match o {
        CommandOutcome::Error(m) => m,
        other => panic!("expected an error, got {other:?}"),
    }
}

fn value_of(h: &H, user: &str) -> Decimal {
    h.e.vault_holders(V)
        .into_iter()
        .find(|v| v.user == user)
        .map_or(Decimal::ZERO, |v| v.equity)
}

/// Moves engine time (and the BTC mark) forward.
fn at(h: &mut H, t: u64, mark: Decimal) {
    h.ev(ctx(BTC, t, mark, mark));
}

#[test]
fn create_rules() {
    let mut h = H::new();
    h.open(A, dec!(1000));
    assert_eq!(
        error(create(&mut h, A, dec!(99))),
        policy::ERR_VAULT_INITIAL
    );
    assert_eq!(
        error(create(&mut h, A, dec!(1001))),
        policy::ERR_VAULT_CREATE_BALANCE
    );
    let short = h.cmd(
        A,
        Command::CreateVault {
            vault: V.into(),
            name: "ab".into(),
            description: "A paper momentum vault".into(),
            initial: dec!(100),
        },
    );
    assert_eq!(error(short.0), policy::ERR_VAULT_NAME);
    assert_eq!(create(&mut h, A, dec!(400)), CommandOutcome::Default);
    assert_eq!(cash(&h, A), dec!(600));
    assert_eq!(cash(&h, V), dec!(400));
    let v = h.e.vault(V).expect("vault");
    assert_eq!((v.leader.as_str(), v.total_shares), (A, dec!(400)));
    assert_eq!(value_of(&h, A), dec!(400));
    // The address is now taken, and a vault cannot open one.
    assert_eq!(
        error(create(&mut h, A, dec!(100))),
        policy::ERR_VAULT_ADDRESS_TAKEN
    );
}

#[test]
fn a_mainnet_creation_fee_is_charged_when_configured() {
    let mut h = H::with(EngineConfig {
        vault_create_fee: dec!(10000),
        ..EngineConfig::default()
    });
    h.open(A, dec!(10050));
    assert_eq!(
        error(create(&mut h, A, dec!(100))),
        policy::ERR_VAULT_CREATE_BALANCE
    );
    h.open(B, dec!(10100));
    assert_eq!(create(&mut h, B, dec!(100)), CommandOutcome::Default);
    assert_eq!(cash(&h, B), dec!(0));
}

#[test]
fn deposit_lockup_profit_share_and_exact_payout() {
    let mut h = H::new();
    h.open(A, dec!(5000));
    h.open(B, dec!(5000));
    assert_eq!(create(&mut h, A, dec!(1000)), CommandOutcome::Default);
    assert_eq!(
        transfer(&mut h, B, true, dec!(1000)),
        CommandOutcome::Default
    );
    assert_eq!(h.e.vault(V).unwrap().total_shares, dec!(2000));
    assert_eq!(cash(&h, B), dec!(4000));

    // The leader trades the vault: 0.1 BTC bought, then the mark rises 1000.
    let buy = limit(BTC, Side::Bid, dec!(59119), dec!(0.1), Tif::Ioc);
    assert!(matches!(h.place(V, buy).0, PlaceStatus::Filled { .. }));
    at(&mut h, 2000, dec!(60119));
    let equity = h.e.vault_equity(V);
    assert!(equity > dec!(2090) && equity < dec!(2100), "{equity}");

    // Locked for a day after the deposit.
    assert_eq!(
        error(transfer(&mut h, B, false, dec!(100))),
        "Cannot withdraw during lockup period after depositing."
    );
    // Deposits start at $5 (the node's text states the rule).
    assert_eq!(
        error(transfer(&mut h, B, true, dec!(4.99))),
        policy::ERR_VAULT_MIN_DEPOSIT
    );
    at(&mut h, 1000 + DAY, dec!(60119));

    let b_value = value_of(&h, B);
    let a_value = value_of(&h, A);
    assert_eq!(b_value + a_value, h.e.vault_equity(V));
    let profit = b_value - dec!(1000);
    assert!(profit > Decimal::ZERO);
    // B receives exactly what was asked; 10% of the profit part goes to A inside the vault.
    let (vault_cash, b_cash) = (cash(&h, V), cash(&h, B));
    assert_eq!(
        transfer(&mut h, B, false, dec!(500)),
        CommandOutcome::Default
    );
    assert_eq!(cash(&h, B) - b_cash, dec!(500));
    assert_eq!(vault_cash - cash(&h, V), dec!(500));
    let rate = dec!(0.1) * profit / b_value;
    let commission = dec!(500) / (Decimal::ONE - rate) - dec!(500);
    let diff = (value_of(&h, A) - a_value - commission).abs();
    assert!(
        diff < dec!(0.000001),
        "leader gained the profit share: {diff}"
    );
    let left = value_of(&h, A) + value_of(&h, B);
    assert!((left - h.e.vault_equity(V)).abs() < dec!(0.000001));

    // Withdrawing more than the rest of B's value is refused; the rest itself is not.
    let max =
        h.e.vault_holders(V)
            .into_iter()
            .find(|v| v.user == B)
            .unwrap()
            .max_withdrawable;
    assert_eq!(
        error(transfer(&mut h, B, false, max + dec!(1))),
        policy::ERR_VAULT_WITHDRAW_TOO_MUCH
    );
    assert_eq!(transfer(&mut h, B, false, max), CommandOutcome::Default);
    assert!(value_of(&h, B) < dec!(0.000001));
}

#[test]
fn the_leader_keeps_five_percent() {
    let mut h = H::new();
    h.open(A, dec!(5000));
    h.open(B, dec!(5000));
    assert_eq!(create(&mut h, A, dec!(200)), CommandOutcome::Default);
    assert_eq!(
        transfer(&mut h, B, true, dec!(1800)),
        CommandOutcome::Default
    );
    // 200 of 2000 is 10%; taking 150 would leave 50 of 1850 (2.7%).
    assert_eq!(
        error(transfer(&mut h, A, false, dec!(150))),
        policy::ERR_VAULT_LEADER_FLOOR
    );
    let max = h.e.vault_holders(V)[0].max_withdrawable;
    assert_eq!(
        h.e.vault_holders(V)[0].user,
        A,
        "the leader is listed first"
    );
    assert_eq!(transfer(&mut h, A, false, max), CommandOutcome::Default);
    let share = value_of(&h, A) / h.e.vault_equity(V);
    assert!((share - dec!(0.05)).abs() < dec!(0.0000001), "{share}");
}

#[test]
fn modify_and_distribute_are_the_leaders() {
    let mut h = H::new();
    h.open(A, dec!(5000));
    h.open(B, dec!(5000));
    h.open(ETH_HOLDER, dec!(5000));
    assert_eq!(create(&mut h, A, dec!(1000)), CommandOutcome::Default);
    assert_eq!(
        transfer(&mut h, B, true, dec!(3000)),
        CommandOutcome::Default
    );
    let close = |allow| Command::VaultModify {
        vault: V.into(),
        allow_deposits: Some(allow),
        always_close_on_withdraw: None,
    };
    assert_eq!(
        error(h.cmd(B, close(false)).0),
        policy::ERR_VAULT_ONLY_LEADER
    );
    assert_eq!(h.cmd(A, close(false)).0, CommandOutcome::Default);
    assert_eq!(
        error(transfer(&mut h, ETH_HOLDER, true, dec!(10))),
        policy::ERR_VAULT_DEPOSITS_CLOSED
    );
    assert_eq!(transfer(&mut h, A, true, dec!(10)), CommandOutcome::Default);

    let distribute = |amount| Command::VaultDistribute {
        vault: V.into(),
        amount,
    };
    assert_eq!(
        error(h.cmd(B, distribute(dec!(100))).0),
        policy::ERR_VAULT_ONLY_LEADER
    );
    let (a, b) = (cash(&h, A), cash(&h, B));
    assert_eq!(h.cmd(A, distribute(dec!(401))).0, CommandOutcome::Default);
    // 1010 : 3000 of 4010.
    assert_eq!(cash(&h, A) - a, dec!(101));
    assert_eq!(cash(&h, B) - b, dec!(300));
    assert_eq!(h.e.vault_equity(V), dec!(3609));
    assert_eq!(value_of(&h, B), dec!(2700));
}

const ETH_HOLDER: &str = "0x00000000000000000000000000000000000000cc";

#[test]
fn a_vault_trades_validator_perps_only() {
    let mut h = H::new();
    h.open(A, dec!(5000));
    assert_eq!(create(&mut h, A, dec!(1000)), CommandOutcome::Default);
    let msg = h.err(
        V,
        limit("xyz:XYZ100", Side::Bid, dec!(25000), dec!(0.01), Tif::Gtc),
    );
    assert_eq!(msg, policy::ERR_VAULT_MARKET);
    // An ordinary account may still order it (the rule is the vault's).
    let other = h.err(
        A,
        limit("xyz:XYZ100", Side::Bid, dec!(25000), dec!(0.01), Tif::Gtc),
    );
    assert_ne!(other, policy::ERR_VAULT_MARKET);
}

#[test]
fn states_without_vaults_serialize_without_the_key_and_round_trip() {
    let mut h = H::new();
    h.open(A, dec!(1000));
    let before = serde_json::to_string(&h.e).unwrap();
    assert!(!before.contains("vault"), "{before}");
    assert_eq!(create(&mut h, A, dec!(500)), CommandOutcome::Default);
    assert_eq!(
        transfer(&mut h, A, true, dec!(100)),
        CommandOutcome::Default
    );
    let text = serde_json::to_string(&h.e).unwrap();
    let back: Engine = serde_json::from_str(&text).unwrap();
    assert_eq!(back.vault(V).map(|v| v.total_shares), Some(dec!(600)));
    assert_eq!(serde_json::to_string(&back).unwrap(), text);
}

#[test]
fn usd_zero_withdraws_everything() {
    let mut h = H::new();
    h.open(A, dec!(5000));
    h.open(B, dec!(5000));
    assert_eq!(create(&mut h, A, dec!(1000)), CommandOutcome::Default);
    assert_eq!(
        transfer(&mut h, B, true, dec!(1000)),
        CommandOutcome::Default
    );
    // The vault gains: B is in profit, so the leader's share applies to the full withdrawal.
    let buy = limit(BTC, Side::Bid, dec!(59119), dec!(0.1), Tif::Ioc);
    assert!(matches!(h.place(V, buy).0, PlaceStatus::Filled { .. }));
    at(&mut h, 1000 + DAY, dec!(60119));
    let b =
        h.e.vault_holders(V)
            .into_iter()
            .find(|v| v.user == B)
            .unwrap();
    let before = cash(&h, B);
    assert_eq!(
        transfer(&mut h, B, false, Decimal::ZERO),
        CommandOutcome::Default
    );
    let paid = cash(&h, B) - before;
    assert!(
        (paid - b.max_withdrawable).abs() < dec!(0.000001),
        "{paid} vs {}",
        b.max_withdrawable
    );
    assert!(paid < b.equity, "the profit share was taken");
    assert_eq!(value_of(&h, B), Decimal::ZERO);
    assert_eq!(h.e.vault(V).unwrap().holders[B].last_withdrawal, paid);
    // Nothing left to take.
    assert_eq!(
        error(transfer(&mut h, B, false, Decimal::ZERO)),
        policy::ERR_VAULT_NO_SHARES
    );
    // A deposit of 0 is still refused.
    assert_eq!(
        error(transfer(&mut h, B, true, Decimal::ZERO)),
        policy::ERR_INVALID_AMOUNT
    );
}

/// A withdrawal the vault's free margin cannot cover first cancels the vault's open orders
/// (`vaultWithdrawalCanceled`, info-endpoint docs), then pays.
#[test]
fn a_withdrawal_cancels_the_vaults_orders_to_free_margin() {
    let mut h = H::new();
    h.open(A, dec!(5000));
    h.open(B, dec!(5000));
    assert_eq!(create(&mut h, A, dec!(1000)), CommandOutcome::Default);
    assert_eq!(
        transfer(&mut h, B, true, dec!(1000)),
        CommandOutcome::Default
    );
    let (o, _) = h.cmd(
        V,
        Command::UpdateLeverage {
            coin: BTC.into(),
            is_cross: true,
            leverage: 10,
        },
    );
    assert_eq!(o, CommandOutcome::Default);
    // 0.3 BTC at 50000 at 10x holds 1500 of the vault's 2000.
    let oid = h.resting(V, limit(BTC, Side::Bid, dec!(50000), dec!(0.3), Tif::Gtc));
    assert!(h.e.vault_releasable(V) < dec!(1000));
    at(&mut h, 1000 + DAY, dec!(59119));
    let before = cash(&h, B);
    assert_eq!(
        transfer(&mut h, B, false, dec!(1000)),
        CommandOutcome::Default
    );
    assert_eq!(cash(&h, B) - before, dec!(1000));
    assert_eq!(h.status(V, oid), OrderStatus::VaultWithdrawalCanceled);
    assert_eq!(
        h.e.historical_orders(V, 1)[0].status,
        OrderStatus::VaultWithdrawalCanceled
    );
}
