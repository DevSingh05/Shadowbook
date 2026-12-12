//! Consecutive takers share depth even across identical real market samples.
mod common;
use common::*;
use rust_decimal_macros::dec;
use sb_core::Side;
use sb_engine::*;

#[test]
fn repeated_book_does_not_replenish_paper_liquidity() {
    let mut h = H::new();
    let buy = limit(BTC, Side::Bid, dec!(59121), dec!(1), Tif::Ioc);
    let first = fills_of(&h.place(A, buy.clone()).1);
    assert_eq!(first[0].px, dec!(59119));
    assert!(first.iter().all(|f| !f.modelled));
    h.ev(book(
        BTC,
        1001,
        &[(dec!(59118), dec!(1))],
        &[
            (dec!(59119), dec!(0.5)),
            (dec!(59120), dec!(1)),
            (dec!(59121), dec!(2)),
        ],
    ));
    let second = fills_of(&h.place(B, buy).1);
    assert_eq!(second[0].px, dec!(59120));
    assert_eq!(second[1].px, dec!(59121));
}

#[test]
fn impact_is_opt_in_size_limited_and_obeys_limit_price() {
    let mut h = H::with(EngineConfig {
        impact_share: dec!(0.5),
        ..Default::default()
    });
    let (_, fx) = h.place(A, limit(BTC, Side::Bid, dec!(59119), dec!(1), Tif::Ioc));
    let fills = fills_of(&fx);
    assert_eq!(fills.len(), 1);
    assert_eq!(fills[0].sz, dec!(0.25));
    assert!(fills[0].modelled);
    assert!(fx.iter().any(|e| matches!(
        e,
        Effect::Warning {
            warning: Warning::LargeOrder { .. },
            ..
        }
    )));
    let small = fills_of(
        &h.place(B, limit(BTC, Side::Bid, dec!(59119), dec!(0.25), Tif::Ioc))
            .1,
    );
    assert_eq!(small[0].sz, dec!(0.25));
    assert!(!small[0].modelled);
}
