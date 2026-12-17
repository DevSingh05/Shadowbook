//! TWAP slicing over exchange time (order-types docs): a slice every 30 s aimed at
//! `elapsed / total × size`, catch-up capped at 3 normal slices, at most 3% through the mark,
//! slices exempt from the minimum order value. Numbers are worked out by hand.

mod common;

use common::*;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use sb_core::{MarketEvent, Side};
use sb_engine::*;

const START: u64 = 10_000;

fn twap(sz: Decimal, minutes: u64) -> Command {
    Command::TwapOrder {
        coin: BTC.into(),
        side: Side::Bid,
        sz,
        reduce_only: false,
        minutes,
        randomize: false,
    }
}

/// The BTC book of the harness, refreshed at `t` so consumption never runs it dry.
fn deep_book(t: u64) -> MarketEvent {
    book(
        BTC,
        t,
        &[(dec!(59118), dec!(5.0))],
        &[(dec!(59119), dec!(5.0)), (dec!(59120), dec!(5.0))],
    )
}

fn started(h: &mut H, sz: Decimal, minutes: u64) -> u64 {
    h.ev(MarketEvent::Clock { time_ms: START });
    match h.cmd(A, twap(sz, minutes)).0 {
        CommandOutcome::Twap(Ok(Some(id))) => id,
        other => panic!("not started: {other:?}"),
    }
}

fn state(h: &H, id: u64) -> Twap {
    h.e.account(A).unwrap().twaps[&id].clone()
}

fn slice_fills(h: &H, id: u64) -> Vec<Fill> {
    h.e.account(A)
        .unwrap()
        .fills
        .iter()
        .filter(|f| f.twap_id == Some(id))
        .cloned()
        .collect()
}

#[test]
fn ten_even_slices_over_five_minutes() {
    let mut h = H::new();
    h.open(A, dec!(100000));
    let id = started(&mut h, dec!(0.1), 5);
    h.ev(deep_book(START + 29_999));
    assert!(slice_fills(&h, id).is_empty(), "nothing before 30 s");
    for k in 1..=10u64 {
        h.ev(deep_book(START + k * 30_000));
        let fills = slice_fills(&h, id);
        assert_eq!(fills.len() as u64, k);
        let last = fills.last().unwrap();
        assert_eq!(last.sz, dec!(0.01));
        assert_eq!(last.px, dec!(59119));
        assert_eq!(last.time, START + k * 30_000);
        assert!(last.crossed);
        assert_eq!(last.hash, format!("0x{}", "0".repeat(64)));
    }
    let t = state(&h, id);
    assert_eq!(t.status, TwapStatus::Finished);
    assert_eq!(t.ended, Some(START + 300_000));
    assert_eq!(t.executed_sz, dec!(0.1));
    assert_eq!(t.executed_ntl, dec!(5911.9));
    assert_eq!(t.slice_oids.len(), 10);
}

#[test]
fn missed_slices_catch_up_at_most_three_normal_slices_at_a_time() {
    let mut h = H::new();
    h.open(A, dec!(100000));
    let id = started(&mut h, dec!(0.1), 5);
    // Slices 1-3 find no ask within 3% of the reference price (at most the 61559 mid of this
    // book, so a limit of at most 63405.8): nothing fills.
    // An event moves time first, which sends the due slice, and then applies itself: each book
    // goes in 1 ms before the slice it is for.
    for k in 1..=3u64 {
        h.ev(book(
            BTC,
            START + k * 30_000 - 1,
            &[(dec!(59118), dec!(5.0))],
            &[(dec!(64000), dec!(5.0))],
        ));
        h.ev(MarketEvent::Clock {
            time_ms: START + k * 30_000,
        });
    }
    assert!(slice_fills(&h, id).is_empty());
    assert_eq!(state(&h, id).slices_done, 3);
    // Slice 4 wants 0.04 but may take 3 × 0.01; slice 5 then needs 0.02, slice 6 back to 0.01.
    let mut sizes = Vec::new();
    for k in 4..=10u64 {
        h.ev(deep_book(START + k * 30_000 - 1));
        h.ev(MarketEvent::Clock {
            time_ms: START + k * 30_000,
        });
        sizes.push(slice_fills(&h, id).last().unwrap().sz);
    }
    assert_eq!(
        sizes,
        vec![
            dec!(0.03),
            dec!(0.02),
            dec!(0.01),
            dec!(0.01),
            dec!(0.01),
            dec!(0.01),
            dec!(0.01)
        ]
    );
    assert_eq!(state(&h, id).executed_sz, dec!(0.1));
    assert_eq!(state(&h, id).status, TwapStatus::Finished);
}

#[test]
fn slice_counts_follow_the_docs_examples() {
    // "$10,000 order over 1 hour is split into ~121 suborders of ~$83, sent every 30 seconds".
    assert_eq!(Twap::slice_count_for(60, dec!(10000)), 120);
    // "$10,000 order over 4 days is split into ~1,000 suborders of ~$10, sent roughly every 6
    // minutes": 5760 min / 1000 = 5.76 min.
    assert_eq!(Twap::slice_count_for(4 * 24 * 60, dec!(10000)), 1000);
    assert_eq!(Twap::slice_count_for(5, dec!(100)), 10);
    assert_eq!(Twap::slice_count_for(5, dec!(59.9)), 5);
}

#[test]
fn a_long_twap_spaces_its_slices_to_keep_each_near_ten_usdc() {
    let mut h = H::new();
    h.open(A, dec!(100000));
    // 0.002 BTC at 59119 is 118.238 USDC: 11 slices over 7 days, one every 604800000 / 11 ms.
    let id = started(&mut h, dec!(0.002), 7 * 24 * 60);
    assert_eq!(state(&h, id).slice_count, 11);
    h.ev(deep_book(START + 54_981_817));
    assert!(slice_fills(&h, id).is_empty());
    h.ev(deep_book(START + 54_981_818));
    let fills = slice_fills(&h, id);
    assert_eq!(fills.len(), 1, "{fills:?}");
    // 0.002 / 11 = 0.000181818..., rounded down to the 5-decimal lot.
    assert_eq!(fills[0].sz, dec!(0.00018));
    h.ev(deep_book(START + 604_800_000));
    let t = state(&h, id);
    assert_eq!(t.status, TwapStatus::Finished);
    assert_eq!(t.executed_sz, dec!(0.002));
}

#[test]
fn several_overdue_slices_all_run_when_time_jumps() {
    let mut h = H::new();
    h.open(A, dec!(100000));
    let id = started(&mut h, dec!(0.1), 5);
    h.ev(deep_book(START + 95_000));
    assert_eq!(slice_fills(&h, id).len(), 3);
    assert_eq!(state(&h, id).executed_sz, dec!(0.03));
}

#[test]
fn cancel_stops_a_running_twap_and_bad_requests_are_refused() {
    let mut h = H::new();
    h.open(A, dec!(100000));
    let id = started(&mut h, dec!(0.1), 5);
    h.ev(deep_book(START + 60_000));
    let cancel = |id| Command::TwapCancel {
        coin: BTC.into(),
        twap_id: id,
    };
    assert_eq!(
        h.cmd(
            A,
            Command::TwapCancel {
                coin: ETH.into(),
                twap_id: id
            }
        )
        .0,
        CommandOutcome::Twap(Err(policy::ERR_TWAP_CANCEL.into())),
        "wrong coin"
    );
    assert_eq!(h.cmd(A, cancel(id)).0, CommandOutcome::Twap(Ok(None)));
    assert_eq!(
        h.cmd(A, cancel(id)).0,
        CommandOutcome::Twap(Err(policy::ERR_TWAP_CANCEL.into()))
    );
    h.ev(deep_book(START + 300_000));
    let t = state(&h, id);
    assert_eq!(t.status, TwapStatus::Canceled);
    assert_eq!(t.executed_sz, dec!(0.02));
    assert_eq!(t.ended, Some(START + 60_000));

    for (cmd, want) in [
        (twap(dec!(0.1), 4), "Invalid TWAP duration: 4 min(s)"),
        (
            twap(dec!(0.1), 10_081),
            "Invalid TWAP duration: 10081 min(s)",
        ),
        (twap(dec!(0.001), 5), policy::ERR_TWAP_MIN_NTL),
        (twap(dec!(0.000001), 60), policy::ERR_TWAP_SIZE),
    ] {
        assert_eq!(h.cmd(A, cmd).0, CommandOutcome::Twap(Err(want.into())));
    }
}

#[test]
fn a_reduce_only_twap_must_reduce_an_open_position() {
    let mut h = H::new();
    h.open(A, dec!(100000));
    h.ev(MarketEvent::Clock { time_ms: START });
    let ro = |side: Side| Command::TwapOrder {
        coin: BTC.into(),
        side,
        sz: dec!(0.01),
        reduce_only: true,
        minutes: 30,
        randomize: false,
    };
    // No position: nothing to reduce (the node's text).
    assert_eq!(
        h.cmd(A, ro(Side::Ask)).0,
        CommandOutcome::Twap(Err("Reduce-only TWAP order would increase position.".into()))
    );
    h.place(A, limit(BTC, Side::Bid, dec!(59119), dec!(0.01), Tif::Ioc));
    // Long: a reduce-only buy would grow it; a sell reduces it.
    assert_eq!(
        h.cmd(A, ro(Side::Bid)).0,
        CommandOutcome::Twap(Err(policy::ERR_TWAP_REDUCE_ONLY.into()))
    );
    assert!(matches!(
        h.cmd(A, ro(Side::Ask)).0,
        CommandOutcome::Twap(Ok(Some(_)))
    ));
}

#[test]
fn randomized_slices_vary_within_twenty_percent_and_the_total_still_fills() {
    let mut h = H::new();
    h.open(A, dec!(100000));
    h.ev(MarketEvent::Clock { time_ms: START });
    let CommandOutcome::Twap(Ok(Some(id))) = h
        .cmd(
            A,
            Command::TwapOrder {
                coin: BTC.into(),
                side: Side::Bid,
                sz: dec!(0.1),
                reduce_only: false,
                minutes: 5,
                randomize: true,
            },
        )
        .0
    else {
        panic!("not started");
    };
    for k in 1..=10u64 {
        h.ev(deep_book(START + k * 30_000));
    }
    let sizes: Vec<Decimal> = slice_fills(&h, id).iter().map(|f| f.sz).collect();
    assert_eq!(sizes.iter().sum::<Decimal>(), dec!(0.1), "{sizes:?}");
    assert!(sizes.iter().any(|s| *s != dec!(0.01)), "{sizes:?}");
    // Slice 1 aims at 0.01 × (1 ± 0.2): it cannot be outside [0.008, 0.012].
    assert!(
        sizes[0] >= dec!(0.008) && sizes[0] <= dec!(0.012),
        "{sizes:?}"
    );
    for k in 1..=200 {
        let j = policy::twap_jitter(id, k);
        assert!(j >= dec!(-0.2) && j <= dec!(0.2), "{j}");
    }
}
