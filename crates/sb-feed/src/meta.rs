//! Turning Hyperliquid's `meta` into [`sb_core::AssetMeta`].

use sb_core::{AssetMeta, MarginTier, SpotPairMeta, SpotToken};
use sb_types::info::{Meta, SpotMeta};

/// Asset id offset of spot pairs: a pair's id is `10000 + spotMeta.universe[i].index`.
pub const SPOT_ASSET_OFFSET: u32 = 10_000;

/// Margin table ids below this are implicit: a single tier at `marginTableId` times leverage,
/// with no entry in `marginTables` (docs/spec/info.md 4.1).
pub const FIRST_EXPLICIT_MARGIN_TABLE_ID: u32 = 50;

/// Asset id of position `index` in the universe of perp dex `dex_index` (0 = the first dex):
/// the bare index on the first dex, `100000 + dex_index * 10000 + index` on a builder dex.
pub fn perp_asset_id(dex_index: usize, index: usize) -> u32 {
    let dex = u32::try_from(dex_index).unwrap_or(u32::MAX);
    let index = u32::try_from(index).unwrap_or(u32::MAX);
    if dex == 0 {
        index
    } else {
        100_000u32
            .saturating_add(dex.saturating_mul(10_000))
            .saturating_add(index)
    }
}

/// The margin tiers of one asset: the implicit single tier for ids below
/// [`FIRST_EXPLICIT_MARGIN_TABLE_ID`], otherwise the table from `marginTables`. A table id that
/// is missing from `marginTables` falls back to a single tier at the asset's `maxLeverage`.
pub fn margin_tiers(meta: &Meta, margin_table_id: u32, max_leverage: u32) -> Vec<MarginTier> {
    let single = |lev: u32| {
        vec![MarginTier {
            lower_bound: rust_decimal::Decimal::ZERO,
            max_leverage: lev,
        }]
    };
    if margin_table_id < FIRST_EXPLICIT_MARGIN_TABLE_ID {
        return single(margin_table_id);
    }
    match meta
        .margin_tables
        .iter()
        .find(|(id, _)| *id == margin_table_id)
    {
        Some((_, table)) if !table.margin_tiers.is_empty() => {
            let mut tiers: Vec<MarginTier> = table
                .margin_tiers
                .iter()
                .map(|t| MarginTier {
                    lower_bound: t.lower_bound.get(),
                    max_leverage: t.max_leverage,
                })
                .collect();
            tiers.sort_by_key(|t| t.lower_bound);
            tiers
        }
        _ => single(max_leverage),
    }
}

/// The assets of one perp dex. Delisted assets are kept so indexes never shift.
pub fn assets_from_meta(meta: &Meta, dex_index: usize) -> Vec<AssetMeta> {
    meta.universe
        .iter()
        .enumerate()
        .map(|(i, a)| AssetMeta {
            coin: a.name.clone(),
            asset_id: perp_asset_id(dex_index, i),
            sz_decimals: a.sz_decimals,
            max_leverage: a.max_leverage,
            margin_tiers: margin_tiers(meta, a.margin_table_id, a.max_leverage),
            only_isolated: a.only_isolated,
            is_delisted: a.is_delisted,
            spot: None,
            deployer_fee_scale: a.deployer_fee_scale.map(|n| n.get()),
            growth_mode: a.growth_mode.as_deref() == Some("enabled"),
        })
        .collect()
}

/// The spot pairs of `spotMeta` as tradable assets: coin `PURR/USDC` or `@{index}` (the pair's
/// `name`), asset id `10000 + index`, `szDecimals` of the base token (`info.md` 3.1, 3.2). A
/// pair naming a token missing from `tokens` is skipped. Spot has no leverage: `max_leverage`
/// is 1 and there are no margin tiers.
pub fn assets_from_spot_meta(meta: &SpotMeta) -> Vec<AssetMeta> {
    let token = |i: u32| {
        meta.tokens
            .iter()
            .find(|t| t.index == i)
            .map(|t| SpotToken {
                index: t.index,
                name: t.name.clone(),
                sz_decimals: t.sz_decimals,
                wei_decimals: t.wei_decimals,
            })
    };
    meta.universe
        .iter()
        .filter_map(|p| {
            let (base, quote) = (token(p.tokens[0])?, token(p.tokens[1])?);
            Some(AssetMeta {
                coin: p.name.clone(),
                asset_id: SPOT_ASSET_OFFSET.saturating_add(p.index),
                sz_decimals: base.sz_decimals,
                max_leverage: 1,
                margin_tiers: Vec::new(),
                only_isolated: false,
                is_delisted: false,
                spot: Some(SpotPairMeta { base, quote }),
                deployer_fee_scale: None,
                growth_mode: false,
            })
        })
        .collect()
}

/// The assets of every perp dex, given the `allPerpMetas` response (position = perp dex index).
pub fn assets_from_all_metas(metas: &[Meta]) -> Vec<AssetMeta> {
    metas
        .iter()
        .enumerate()
        .flat_map(|(dex, m)| assets_from_meta(m, dex))
        .collect()
}
