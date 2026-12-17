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
    /// One map per upstream connection ("link"); a single-connection feed only uses link 0.
    links: Vec<HashMap<String, CoinCache>>,
    metas: Arc<Vec<Meta>>,
    assets: Arc<Vec<AssetMeta>>,
}

impl Inner {
    /// The entry readers see for a coin: of the links that hold it, the one with a book in sync,
    /// then the one updated last. A link that lost its connection clears its book, so reads fall
    /// through to the connection that is still up.
    fn pick(&self, coin: &str) -> Option<&CoinCache> {
        self.links
            .iter()
            .filter_map(|m| m.get(coin))
            .max_by_key(|c| (c.book.is_some(), c.updated_local_ms))
    }

    fn link(&mut self, link: usize) -> &mut HashMap<String, CoinCache> {
        if self.links.len() <= link {
            self.links.resize_with(link + 1, HashMap::new);
        }
        &mut self.links[link]
    }
}

/// A cheaply cloneable handle on the cache. Reads take a short lock and clone what they return.
///
/// Every handle writes to one link (connection); reads see all links (see [`Self::with_link`]).
#[derive(Debug, Clone, Default)]
pub struct MarketCache {
    inner: Arc<RwLock<Inner>>,
    link: usize,
}

impl MarketCache {
    /// An empty cache.
    pub fn new() -> Self {
        Self::default()
    }

    /// A handle on the same cache whose writes go to `link`. A second upstream connection
    /// writes to its own link, so losing one connection never erases what the other holds.
    pub fn with_link(&self, link: usize) -> Self {
        Self {
            inner: self.inner.clone(),
            link,
        }
    }

    fn read(&self) -> RwLockReadGuard<'_, Inner> {
        self.inner.read().unwrap_or_else(|e| e.into_inner())
    }

    fn write(&self) -> RwLockWriteGuard<'_, Inner> {
        self.inner.write().unwrap_or_else(|e| e.into_inner())
    }

    /// Everything held for a coin.
    pub fn coin(&self, coin: &str) -> Option<CoinCache> {
        self.read().pick(coin).cloned()
    }

    /// Coins with any cached state.
    pub fn coins(&self) -> Vec<String> {
        let g = self.read();
        let mut v: Vec<String> = g.links.iter().flat_map(|m| m.keys().cloned()).collect();
        v.sort();
        v.dedup();
        v
    }

    /// The current book of a coin, if it is in sync.
    pub fn book(&self, coin: &str) -> Option<L2Book> {
        self.read().pick(coin).and_then(|c| c.book.clone())
    }

    /// The latest `bbo` frame of a coin.
    pub fn bbo(&self, coin: &str) -> Option<WsBbo> {
        self.read().pick(coin).and_then(|c| c.bbo.clone())
    }

    /// The latest asset context of a coin.
    pub fn ctx(&self, coin: &str) -> Option<PerpAssetCtx> {
        self.read().pick(coin).and_then(|c| c.ctx.clone())
    }

    pub(crate) fn trade(&self, coin: &str, tid: u64, hash: &str) -> Option<WsTrade> {
        self.read()
            .pick(coin)?
            .trades
            .iter()
            .rev()
            .find(|t| t.tid == tid && t.hash == hash)
            .cloned()
    }

    /// Recent trades of a coin, oldest first.
    pub fn recent_trades(&self, coin: &str) -> Vec<WsTrade> {
        self.read()
            .pick(coin)
            .map(|c| c.trades.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// The mid price: the context's `midPx`, else the middle of the cached best bid and ask,
    /// else the middle of the book's touch. A recording with only book frames has neither a
    /// context nor a `bbo`, and its mids must still follow the book the engine fills against.
    pub fn mid(&self, coin: &str) -> Option<Decimal> {
        let g = self.read();
        let c = g.pick(coin)?;
        if let Some(mid) = c.ctx.as_ref().and_then(|x| x.mid_px) {
            return Some(mid.get());
        }
        if let Some(b) = c.bbo.as_ref()
            && let [Some(bid), Some(ask)] = &b.bbo
        {
            return Some((bid.px.get() + ask.px.get()) / Decimal::TWO);
        }
        let [bids, asks] = &c.book.as_ref()?.levels;
        Some((bids.first()?.px.get() + asks.first()?.px.get()) / Decimal::TWO)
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

    /// Drops everything this handle's link holds for a coin.
    pub fn remove(&self, coin: &str) {
        self.write().link(self.link).remove(coin);
    }

    /// Runs `f` on the coin's entry, creating it if needed.
    pub(crate) fn update<R>(&self, coin: &str, f: impl FnOnce(&mut CoinCache) -> R) -> R {
        let mut g = self.write();
        let coins = g.link(self.link);
        match coins.get_mut(coin) {
            Some(c) => f(c),
            None => f(coins.entry(coin.to_string()).or_default()),
        }
    }

    /// Runs `f` on every coin's entry.
    pub(crate) fn update_all(&self, mut f: impl FnMut(&mut CoinCache)) {
        self.write().link(self.link).values_mut().for_each(&mut f);
    }
}
