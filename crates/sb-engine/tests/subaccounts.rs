//! Sub-accounts (`sb_engine::subaccount`): creation rules, transfers both ways in perp USDC and
//! spot tokens, renaming, trading on the sub-account, and serialization of old states.

mod common;

use common::*;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use sb_core::Side;
use sb_engine::*;

const S1: &str = "0x00000000000000000000000000000000000000c1";
const S2: &str = "0x00000000000000000000000000000000000000c2";

fn create(h: &mut H, master: &str, sub: &str, name: &str) -> CommandOutcome {
    h.cmd(
        master,
        Command::CreateSubAccount {
            sub: sub.into(),
            name: name.into(),
        },
    )
    .0
}

fn usdc_transfer(
    h: &mut H,
    master: &str,
    sub: &str,
    deposit: bool,
    amount: Decimal,
) -> CommandOutcome {
    h.cmd(
        master,
        Command::SubAccountTransfer {
            sub: sub.into(),
            is_deposit: deposit,
            pool: Pool::Perp(String::new()),
            token: TokenRef {
                name: "USDC".into(),
                index: 0,
            },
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

#[test]
fn create_links_an_empty_account_and_lists_it_in_order() {
    let mut h = H::new();
    h.open(A, dec!(1000));
    assert_eq!(create(&mut h, A, S2, "alpha"), CommandOutcome::Default);
    assert_eq!(create(&mut h, A, S1, "beta"), CommandOutcome::Default);
    assert_eq!(cash(&h, S1), Decimal::ZERO);
    assert_eq!(h.e.sub_account_master(S1), Some(A));
    assert_eq!(h.e.sub_account_master(A), None);
    let listed: Vec<(&str, &str)> =
        h.e.sub_accounts_of(A)
            .into_iter()
            .map(|(a, l)| (a, l.name.as_str()))
            .collect();
    assert_eq!(listed, vec![(S2, "alpha"), (S1, "beta")]);
    assert!(h.e.sub_accounts_of(B).is_empty());
}

#[test]
fn create_refusals() {
    let mut h = H::new();
    h.open(A, dec!(1000));
    h.open(B, dec!(1000));
    assert_eq!(
        error(create(&mut h, A, S1, "")),
        policy::ERR_SUB_ACCOUNT_NAME
    );
    assert_eq!(
        error(create(&mut h, A, S1, "seventeen-chars!!")),
        policy::ERR_SUB_ACCOUNT_NAME
    );
    assert_eq!(
        create(&mut h, A, S1, "sixteen-chars!!!"),
        CommandOutcome::Default
    );
    assert_eq!(
        error(create(&mut h, A, S2, "sixteen-chars!!!")),
        policy::ERR_SUB_ACCOUNT_NAME_TAKEN
    );
    // Another master may reuse the name, not the address.
    assert_eq!(
        error(create(&mut h, B, S1, "x")),
        policy::ERR_SUB_ACCOUNT_ADDRESS_TAKEN
    );
    assert_eq!(
        create(&mut h, B, S2, "sixteen-chars!!!"),
        CommandOutcome::Default
    );
    // A sub-account cannot open sub-accounts.
    assert_eq!(
        error(create(
            &mut h,
            S1,
            "0x00000000000000000000000000000000000000c3",
            "y"
        )),
        policy::ERR_SUB_ACCOUNT_OF_SUB_ACCOUNT
    );
}

#[test]
fn allowance_is_ten_plus_one_per_100m_capped_at_80() {
    assert_eq!(policy::sub_account_allowance(Decimal::ZERO), 10);
    assert_eq!(policy::sub_account_allowance(dec!(100_099_999)), 10);
    assert_eq!(policy::sub_account_allowance(dec!(100_100_000)), 11);
    assert_eq!(policy::sub_account_allowance(dec!(1_000_000_000_000)), 80);

    let mut h = H::new();
    h.open(A, dec!(1000));
    for i in 0..10u8 {
        let sub = format!("0x00000000000000000000000000000000000001{i:02x}");
        assert_eq!(
            create(&mut h, A, &sub, &format!("s{i}")),
            CommandOutcome::Default
        );
    }
    assert_eq!(
        error(create(&mut h, A, S1, "eleventh")),
        policy::ERR_TOO_MANY_SUB_ACCOUNTS
    );
}

#[test]
fn volume_requirement_when_configured() {
    let mut h = H::with(EngineConfig {
        sub_account_min_volume: policy::SUB_ACCOUNT_VOLUME,
        ..EngineConfig::default()
    });
    h.open(A, dec!(1000));
    assert_eq!(
        error(create(&mut h, A, S1, "a")),
        "Cannot create sub-accounts until enough volume traded. Required: $100000. Traded: $0."
    );
}

#[test]
fn usdc_moves_both_ways_and_only_for_the_owner() {
    let mut h = H::new();
    h.open(A, dec!(1000));
    h.open(B, dec!(1000));
    assert_eq!(create(&mut h, A, S1, "a"), CommandOutcome::Default);

    assert_eq!(
        usdc_transfer(&mut h, A, S1, true, dec!(250.5)),
        CommandOutcome::Default
    );
    assert_eq!((cash(&h, A), cash(&h, S1)), (dec!(749.5), dec!(250.5)));
    assert_eq!(
        usdc_transfer(&mut h, A, S1, false, dec!(0.5)),
        CommandOutcome::Default
    );
    assert_eq!((cash(&h, A), cash(&h, S1)), (dec!(750), dec!(250)));

    assert_eq!(
        error(usdc_transfer(&mut h, A, S1, false, dec!(250.01))),
        policy::ERR_INSUFFICIENT_TRANSFER
    );
    assert_eq!(
        error(usdc_transfer(&mut h, A, S1, true, dec!(750.01))),
        policy::ERR_INSUFFICIENT_TRANSFER
    );
    assert_eq!(
        error(usdc_transfer(&mut h, B, S1, true, dec!(1))),
        format!("Invalid sub-account transfer from {B} to {S1}")
    );
    assert_eq!(
        error(usdc_transfer(&mut h, B, S1, false, dec!(1))),
        format!("Invalid sub-account transfer from {S1} to {B}")
    );
    assert_eq!(
        (cash(&h, A), cash(&h, S1), cash(&h, B)),
        (dec!(750), dec!(250), dec!(1000))
    );
}

#[test]
fn spot_tokens_move_between_spot_balances() {
    let mut h = H::new();
    h.open(A, dec!(1000));
    assert_eq!(create(&mut h, A, S1, "a"), CommandOutcome::Default);
    let usdc = TokenRef {
        name: "USDC".into(),
        index: 0,
    };
    let to_spot = Command::Transfer {
        from: Pool::Perp(String::new()),
        to: Pool::Spot,
        token: usdc.clone(),
        amount: dec!(100),
    };
    assert_eq!(h.cmd(A, to_spot).0, CommandOutcome::Default);
    let spot = |h: &H, a: &str| h.e.account(a).unwrap().spot_total("USDC");
    let move_spot = |deposit, amount| Command::SubAccountTransfer {
        sub: S1.into(),
        is_deposit: deposit,
        pool: Pool::Spot,
        token: usdc.clone(),
        amount,
    };
    assert_eq!(
        h.cmd(A, move_spot(true, dec!(40))).0,
        CommandOutcome::Default
    );
    assert_eq!((spot(&h, A), spot(&h, S1)), (dec!(60), dec!(40)));
    assert_eq!(cash(&h, S1), Decimal::ZERO, "spot stays spot");
    assert_eq!(
        error(h.cmd(A, move_spot(false, dec!(41))).0),
        policy::ERR_INSUFFICIENT_TRANSFER
    );
    assert_eq!(
        h.cmd(A, move_spot(false, dec!(40))).0,
        CommandOutcome::Default
    );
    assert_eq!((spot(&h, A), spot(&h, S1)), (dec!(100), dec!(0)));
}

#[test]
fn rename_checks_owner_and_name() {
    let mut h = H::new();
    h.open(A, dec!(1000));
    h.open(B, dec!(1000));
    assert_eq!(create(&mut h, A, S1, "a"), CommandOutcome::Default);
    assert_eq!(create(&mut h, A, S2, "b"), CommandOutcome::Default);
    let rename = |sub: &str, name: &str| Command::RenameSubAccount {
        sub: sub.into(),
        name: name.into(),
    };
    assert_eq!(
        error(h.cmd(B, rename(S1, "z")).0),
        format!("Sub-account {S1} is not registered to {B}.")
    );
    assert_eq!(
        error(h.cmd(A, rename(S1, "b")).0),
        policy::ERR_SUB_ACCOUNT_NAME_TAKEN
    );
    assert_eq!(h.cmd(A, rename(S1, "a")).0, CommandOutcome::Default);
    assert_eq!(h.cmd(A, rename(S1, "renamed")).0, CommandOutcome::Default);
    assert_eq!(h.e.sub_accounts_of(A)[0].1.name, "renamed");
}

#[test]
fn a_sub_account_trades_on_its_own_balance() {
    let mut h = H::new();
    h.open(A, dec!(1000));
    assert_eq!(create(&mut h, A, S1, "a"), CommandOutcome::Default);
    // Nothing to trade with yet: 0.01 BTC at 59119 needs margin.
    let order = limit(BTC, Side::Bid, dec!(59119), dec!(0.01), Tif::Ioc);
    assert!(matches!(
        h.place(S1, order.clone()).0,
        PlaceStatus::Error { .. }
    ));
    assert_eq!(
        usdc_transfer(&mut h, A, S1, true, dec!(500)),
        CommandOutcome::Default
    );
    assert!(matches!(h.place(S1, order).0, PlaceStatus::Filled { .. }));
    assert_eq!(
        h.e.clearinghouse_state(S1).asset_positions.len(),
        1,
        "the position is the sub-account's"
    );
    assert!(h.e.clearinghouse_state(A).asset_positions.is_empty());
}

#[test]
fn states_without_sub_accounts_serialize_without_the_key_and_round_trip() {
    let mut h = H::new();
    h.open(A, dec!(1000));
    let before = serde_json::to_string(&h.e).unwrap();
    assert!(!before.contains("sub_account"), "{before}");
    assert_eq!(create(&mut h, A, S1, "a"), CommandOutcome::Default);
    let text = serde_json::to_string(&h.e).unwrap();
    let back: Engine = serde_json::from_str(&text).unwrap();
    assert_eq!(back.sub_account_master(S1), Some(A));
    assert_eq!(serde_json::to_string(&back).unwrap(), text);
}
