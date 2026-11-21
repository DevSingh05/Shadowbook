//! Turning Hyperliquid's `meta` into [`sb_core::AssetMeta`].

use sb_core::{AssetMeta, MarginTier};
use sb_types::info::Meta;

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
