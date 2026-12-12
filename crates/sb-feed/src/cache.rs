//! The latest upstream state per coin, readable by the server without another round trip.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard};

use rust_decimal::Decimal;
use sb_core::AssetMeta;
use sb_types::common::{L2Book, PerpAssetCtx};
use sb_types::info::Meta;
use sb_types::ws::{WsBbo, WsTrade};

/// What the feed last saw for one coin, in Hyperliquid's wire types.
#[derive(Debug, Clone, Default)]
pub struct CoinCache {
    /// The diff-maintained 20-level book (what an `l2Book` request would return). `None` until
    /// the first snapshot and while the book is being resynced. A level's `n` is `0` when the
    /// order count is unknown (diffs do not carry it).
    pub book: Option<L2Book>,
    /// The latest frame of the default `l2Book` channel (every ~12 s, with order counts), when
    /// the feed subscribes to it.
    pub l2_book_frame: Option<L2Book>,
    /// The latest `bbo` frame.
    pub bbo: Option<WsBbo>,
    /// The latest perp asset context.
    pub ctx: Option<PerpAssetCtx>,
    /// Recent trades, oldest first.
    pub trades: VecDeque<WsTrade>,
    /// Local wall-clock ms of the last frame for this coin.
    pub updated_local_ms: u64,
}

#[derive(Debug, Default)]
struct Inner {
    coins: HashMap<String, CoinCache>,
    metas: Arc<Vec<Meta>>,
    assets: Arc<Vec<AssetMeta>>,
}

/// A cheaply cloneable handle on the cache. Reads take a short lock and clone what they return.
#[derive(Debug, Clone, Default)]
pub struct MarketCache {
    inner: Arc<RwLock<Inner>>,
}

impl MarketCache {
    /// An empty cache.
    pub fn new() -> Self {
        Self::default()
    }

    fn read(&self) -> RwLockReadGuard<'_, Inner> {
        self.inner.read().unwrap_or_else(|e| e.into_inner())
    }

    fn write(&self) -> RwLockWriteGuard<'_, Inner> {
        self.inner.write().unwrap_or_else(|e| e.into_inner())
    }

    /// Everything held for a coin.
    pub fn coin(&self, coin: &str) -> Option<CoinCache> {
        self.read().coins.get(coin).cloned()
    }

    /// Coins with any cached state.
    pub fn coins(&self) -> Vec<String> {
        let mut v: Vec<String> = self.read().coins.keys().cloned().collect();
        v.sort();
        v
    }

    /// The current book of a coin, if it is in sync.
    pub fn book(&self, coin: &str) -> Option<L2Book> {
        self.read().coins.get(coin).and_then(|c| c.book.clone())
    }

    /// The latest `bbo` frame of a coin.
    pub fn bbo(&self, coin: &str) -> Option<WsBbo> {
        self.read().coins.get(coin).and_then(|c| c.bbo.clone())
    }

    /// The latest asset context of a coin.
    pub fn ctx(&self, coin: &str) -> Option<PerpAssetCtx> {
        self.read().coins.get(coin).and_then(|c| c.ctx.clone())
    }

    pub(crate) fn trade(&self, coin: &str, tid: u64, hash: &str) -> Option<WsTrade> {
        self.read()
            .coins
            .get(coin)?
            .trades
            .iter()
            .rev()
            .find(|t| t.tid == tid && t.hash == hash)
            .cloned()
    }

    /// Recent trades of a coin, oldest first.
    pub fn recent_trades(&self, coin: &str) -> Vec<WsTrade> {
        self.read()
            .coins
            .get(coin)
            .map(|c| c.trades.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// The mid price: the context's `midPx`, else the middle of the cached best bid and ask.
    pub fn mid(&self, coin: &str) -> Option<Decimal> {
        let g = self.read();
        let c = g.coins.get(coin)?;
        if let Some(mid) = c.ctx.as_ref().and_then(|x| x.mid_px) {
            return Some(mid.get());
        }
        let [bid, ask] = &c.bbo.as_ref()?.bbo;
        Some((bid.as_ref()?.px.get() + ask.as_ref()?.px.get()) / Decimal::TWO)
    }

    /// The last `allPerpMetas` response (position = perp dex index). Empty until loaded.
    pub fn metas(&self) -> Arc<Vec<Meta>> {
        self.read().metas.clone()
    }

    /// The assets derived from the last meta load. Empty until loaded.
    pub fn assets(&self) -> Arc<Vec<AssetMeta>> {
        self.read().assets.clone()
    }

    /// Stores a meta load.
    pub fn set_meta(&self, metas: Vec<Meta>, assets: Vec<AssetMeta>) {
        let mut g = self.write();
        g.metas = Arc::new(metas);
        g.assets = Arc::new(assets);
    }

    /// Drops everything held for a coin.
    pub fn remove(&self, coin: &str) {
        self.write().coins.remove(coin);
    }

    /// Runs `f` on the coin's entry, creating it if needed.
    pub(crate) fn update<R>(&self, coin: &str, f: impl FnOnce(&mut CoinCache) -> R) -> R {
        let mut g = self.write();
        match g.coins.get_mut(coin) {
            Some(c) => f(c),
            None => f(g.coins.entry(coin.to_string()).or_default()),
        }
    }

    /// Runs `f` on every coin's entry.
    pub(crate) fn update_all(&self, mut f: impl FnMut(&mut CoinCache)) {
        self.write().coins.values_mut().for_each(&mut f);
    }
}
