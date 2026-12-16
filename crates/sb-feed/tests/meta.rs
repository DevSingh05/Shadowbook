//! Meta parsing against the captured `/info` fixtures.

use std::path::PathBuf;

use rust_decimal::Decimal;
use sb_core::MarginTier;
use sb_feed::funding::{HOUR_MS, has_funding, next_hour, pick_settlement};
use sb_feed::meta::{assets_from_all_metas, assets_from_meta, perp_asset_id};
use sb_types::info::{FundingHistoryEntry, Meta, MetaAndAssetCtxs};

fn fixture<T: serde::de::DeserializeOwned>(name: &str) -> T {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/info")
        .join(name);
    serde_json::from_str(&std::fs::read_to_string(path).expect("fixture exists"))
        .expect("fixture parses")
}

fn tier(lower: i64, lev: u32) -> MarginTier {
    MarginTier {
        lower_bound: Decimal::from(lower),
        max_leverage: lev,
    }
}

#[test]
fn meta_fixture_maps_to_asset_meta() {
    let meta: Meta = fixture("meta.response.json");
    let assets = assets_from_meta(&meta, 0);
    assert_eq!(assets.len(), 6);
    let names: Vec<&str> = assets.iter().map(|a| a.coin.as_str()).collect();
    assert_eq!(names, ["BTC", "ETH", "ATOM", "MATIC", "HPOS", "XTEN"]);
    assert_eq!(
        assets.iter().map(|a| a.asset_id).collect::<Vec<_>>(),
        [0, 1, 2, 3, 4, 5]
    );
    assert_eq!(
        assets.iter().map(|a| a.sz_decimals).collect::<Vec<_>>(),
        [5, 4, 2, 1, 0, 0]
    );
    assert_eq!(
        assets.iter().map(|a| a.max_leverage).collect::<Vec<_>>(),
        [40, 25, 5, 20, 3, 3]
    );

    // Explicit tables (ids 50+) come from `marginTables`.
    assert_eq!(
        assets[0].margin_tiers,
        vec![tier(0, 40), tier(150_000_000, 20)]
    );
    assert_eq!(
        assets[1].margin_tiers,
        vec![tier(0, 25), tier(100_000_000, 15)]
    );
    // Ids below 50 are implicit: one tier at that leverage, no table entry.
    assert_eq!(assets[2].margin_tiers, vec![tier(0, 5)]);
    assert_eq!(assets[3].margin_tiers, vec![tier(0, 20)]);
    assert_eq!(assets[4].margin_tiers, vec![tier(0, 3)]);

    // Delisted assets stay in place; flags are false when the key is absent.
    assert_eq!(
        assets.iter().map(|a| a.is_delisted).collect::<Vec<_>>(),
        [false, false, false, true, true, false]
    );
    assert_eq!(
        assets.iter().map(|a| a.only_isolated).collect::<Vec<_>>(),
        [false, false, false, false, true, true]
    );
    for a in &assets {
        assert!(
            a.margin_tiers
                .windows(2)
                .all(|w| w[0].lower_bound < w[1].lower_bound)
        );
        assert_eq!(a.margin_tiers[0].lower_bound, Decimal::ZERO);
    }
}

#[test]
fn meta_and_asset_ctxs_fixture_is_index_aligned() {
    let (meta, ctxs): MetaAndAssetCtxs = fixture("metaAndAssetCtxs.response.json");
    let assets = assets_from_meta(&meta, 0);
    assert_eq!(assets.len(), ctxs.len());
    assert_eq!(
        assets,
        assets_from_meta(&fixture::<Meta>("meta.response.json"), 0)
    );
    assert_eq!(
        ctxs[0].oracle_px.get(),
        "59182.0".parse::<Decimal>().expect("decimal")
    );
    assert_eq!(
        ctxs[0].mark_px.get(),
        "59154.0".parse::<Decimal>().expect("decimal")
    );
    // The delisted asset has no two-sided book.
    assert!(assets[3].is_delisted && ctxs[3].mid_px.is_none() && ctxs[3].impact_pxs.is_none());
}

#[test]
fn builder_dex_assets_get_offset_ids() {
    let xyz: Meta = fixture("meta__dex_xyz.response.json");
    let assets = assets_from_meta(&xyz, 1);
    assert_eq!(assets[0].coin, "xyz:XYZ100");
    assert_eq!(assets[0].asset_id, 110_000);
    assert_eq!(assets[1].asset_id, 110_001);
    assert_eq!(assets[0].margin_tiers, vec![tier(0, 30)]);

    let all: Vec<Meta> = fixture("allPerpMetas.response.json");
    assert_eq!(all.len(), 11);
    let assets = assets_from_all_metas(&all);
    let id = |coin: &str| assets.iter().find(|a| a.coin == coin).map(|a| a.asset_id);
    assert_eq!(id("BTC"), Some(0));
    assert_eq!(id("ETH"), Some(1));
    assert_eq!(id("xyz:XYZ100"), Some(110_000));
    assert_eq!(id("flx:NVDA"), Some(120_001));
    assert_eq!(id("io:OAI"), Some(200_000));
    assert_eq!(id("io:ANTH"), Some(200_001));
    // The fixture keeps every margin table its assets reference (issue #33): BTC's table 56.
    let btc = assets.iter().find(|a| a.coin == "BTC").expect("BTC");
    assert_eq!(btc.margin_tiers, vec![tier(0, 40), tier(150_000_000, 20)]);
    // Coin names are unique across dexes.
    let mut names: Vec<&str> = assets.iter().map(|a| a.coin.as_str()).collect();
    names.sort_unstable();
    names.dedup();
    assert_eq!(names.len(), assets.len());
}

#[test]
fn asset_id_rule() {
    assert_eq!(perp_asset_id(0, 0), 0);
    assert_eq!(perp_asset_id(0, 234), 234);
    assert_eq!(perp_asset_id(1, 0), 110_000);
    assert_eq!(perp_asset_id(10, 3), 200_003);
}

#[test]
fn funding_settlement_row_is_picked_by_hour() {
    let rows: Vec<FundingHistoryEntry> = fixture("fundingHistory.response.json");
    let last = rows.last().expect("rows");
    assert_eq!(last.time, 1_795_212_000_074);
    let hour = 1_795_212_000_000;
    assert_eq!(hour % HOUR_MS, 0);
    let row = pick_settlement(&rows, hour).expect("settlement of that hour");
    assert_eq!(row.time, last.time);
    assert_eq!(
        row.funding_rate.get(),
        "0.0000125".parse::<Decimal>().expect("decimal")
    );
    // An earlier hour finds its own row, the next hour is not there yet.
    assert_eq!(
        pick_settlement(&rows, 1_795_197_600_000).map(|r| r.time),
        Some(1_795_197_600_028)
    );
    assert!(pick_settlement(&rows, hour + HOUR_MS).is_none());
    assert!(pick_settlement(&[], hour).is_none());

    let (wait, next) = next_hour(hour + 1_000);
    assert_eq!(next, hour + HOUR_MS);
    assert_eq!(wait.as_millis(), u128::from(HOUR_MS - 1_000));
    assert!(has_funding("BTC") && has_funding("xyz:XYZ100"));
    assert!(!has_funding("@107") && !has_funding("PURR/USDC"));
}

#[test]
fn builder_dex_assets_carry_their_fee_scale_and_growth_mode() {
    let xyz: Meta = fixture("meta__dex_xyz.response.json");
    let assets = assets_from_meta(&xyz, 1);
    // xyz:XYZ100: `"deployerFeeScale": "1.0"`, `"growthMode": "enabled"`; xyz:GOLD has no
    // growth mode (trading-rules 7.4).
    assert_eq!(assets[0].deployer_fee_scale, Some(Decimal::ONE));
    assert!(assets[0].growth_mode);
    assert_eq!(assets[1].coin, "xyz:GOLD");
    assert!(!assets[1].growth_mode);
    assert_eq!(assets[0].dex(), Some("xyz"));
    let main: Meta = fixture("meta.response.json");
    let btc = &assets_from_meta(&main, 0)[0];
    assert_eq!(
        (btc.deployer_fee_scale, btc.growth_mode, btc.dex()),
        (None, false, None)
    );
}

#[test]
fn spot_pairs_map_to_assets_by_pair_index() {
    let spot: sb_types::info::SpotMeta = fixture("spotMeta.response.json");
    let assets = sb_feed::meta::assets_from_spot_meta(&spot);
    let get = |coin: &str| assets.iter().find(|a| a.coin == coin).expect(coin);
    // PURR/USDC is pair 0; every other pair is `@index` (info.md 3.1). HYPE is token 150, pair
    // `@107`, asset 10107; sizes use the base token's szDecimals.
    let purr = get("PURR/USDC");
    assert_eq!((purr.asset_id, purr.sz_decimals), (10_000, 0));
    let hype = get("@107");
    assert_eq!((hype.asset_id, hype.sz_decimals), (10_107, 2));
    let pair = hype.spot.as_ref().expect("spot");
    assert_eq!((pair.base.name.as_str(), pair.base.index), ("HYPE", 150));
    assert_eq!((pair.quote.name.as_str(), pair.quote.index), ("USDC", 0));
    assert_eq!(pair.quote.wei_decimals, 8);
    assert!(hype.is_spot() && hype.dex().is_none());
    assert_eq!(assets.len(), spot.universe.len());
}

/// Outcome sides carry the market's `deployerFeeScale` (live `outcomeMeta` rows: `"1.0"` on
/// most markets, absent on the recurring `priceBinary` series).
#[test]
fn outcome_sides_carry_the_deployer_fee_scale() {
    let usdc = sb_core::SpotToken {
        index: 0,
        name: "USDC".into(),
        sz_decimals: 8,
        wei_decimals: 8,
    };
    let meta = serde_json::json!({"outcomes": [
        {"outcome": 53892, "name": "template:priceTouch", "description": "",
         "sideSpecs": [{"name": "Yes"}, {"name": "No"}], "quoteToken": "USDC",
         "venue": "out", "deployerFeeScale": "1.0"},
        {"outcome": 74062, "name": "Recurring", "description": "class:priceBinary",
         "sideSpecs": [{"name": "Yes"}, {"name": "No"}], "quoteToken": "USDC"}
    ]});
    let assets = sb_feed::meta::assets_from_outcome_meta(&meta, &usdc);
    let scale = |coin: &str| {
        assets
            .iter()
            .find(|a| a.coin == coin)
            .map(|a| a.deployer_fee_scale)
    };
    assert_eq!(scale("#538920"), Some(Some(Decimal::ONE)));
    assert_eq!(scale("#538921"), Some(Some(Decimal::ONE)));
    assert_eq!(scale("#740620"), Some(None));
}
