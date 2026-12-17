# Trading rules — what the matching, margin, fee and funding engines must do

Research spec for Shadowbook. `exchange.md` covers how a request is parsed, signed and answered;
this document covers what the exchange *decides*: whether an order is valid, what it costs, how much
margin it needs, when a position is liquidated, and when a client is throttled.

Not repeated here (see `exchange.md`): wire shape of `order`/`cancel`/`modify` (section 11), response
shapes (12), the error-string catalogue (13), number formatting (10), asset ids (11).

## 0. Sources

| Tag | Meaning |
| --- | --- |
| **[DOCS]** | `hyperliquid.gitbook.io/hyperliquid-docs`, fetched 2026-11-20 as `<page>.md`. Page named in the text. |
| **[PY]** / **[RS]** | Official SDKs, same pins as `exchange.md` section 0. |
| **[LIVE]** | Read-only `POST https://api.hyperliquid.xyz/info`, 2026-11-20 ~23:10 UTC. Raw captures: `.research/trading-rules/live/` (gitignored) and `fixtures/info/`. |
| **[CCXT]** | ccxt `hyperliquid.py` — third party, **not** a primary source. Used only for server strings ccxt recorded in comments; treat as strong hints. |
| **UNVERIFIED** | Not confirmed by any primary source. |

No `/exchange` request was sent. Every statement about how the server *rejects* an order is
therefore [DOCS] at best. Statements tagged [LIVE] were recomputed from live responses and matched
to the last printed digit unless a tolerance is stated.

All formulas use: `sz` = absolute size in base units, `szi` = signed size (long > 0),
`side` = +1 long / −1 short, `ntl` = `sz × px`.

---

## 1. The three prices

| Price | Definition [DOCS "Robust price indices", "Oracle"] | Used for |
| --- | --- | --- |
| **Oracle** (`oraclePx`) | Stake-weighted median of validators' weighted-median CEX **spot** mids (Binance 3, OKX 2, Bybit 2, Kraken 1, Kucoin 1, Gate 1, MEXC 1, Hyperliquid 1). Published ~every 3 s. | Funding rate, funding payment notional, price band. |
| **Mark** (`markPx`) | Median of: (1) oracle + 150 s EMA of (HL mid − oracle); (2) median(best bid, best ask, last trade); (3) weighted median of CEX **perp** mids (Binance 3, OKX 2, Bybit 2, Gate 1, MEXC 1). If only two exist, the 30 s EMA of (2) is added. Updated with the oracle (~3 s). | Margin, liquidation, TP/SL triggering, unrealized PnL, `positionValue`. |
| **Mid** (`midPx`, `allMids`) | (best bid + best ask) / 2 | SDK market-order reference price. |

EMA update for a `sample` after `t` since last update: `num ← num·exp(−t/2.5min) + sample·t`,
`den ← den·exp(−t/2.5min) + t`, `ema = num/den` [DOCS].

[LIVE] BTC at 23:11:24 UTC: `oraclePx "59149.6"`, `markPx "59119.0"`, `midPx "59118.5"`,
`impactPxs ["59118.0","59119.0"]`, `premium "-0.0005173323"`.

Shadowbook does not have to derive these: all three arrive in `metaAndAssetCtxs` / the
`activeAssetCtx` ws channel and should be mirrored from mainnet, not recomputed.

---

## 2. Order types and time-in-force

There are exactly two wire forms (`exchange.md` 11.1): `{"limit":{"tif":…}}` and
`{"trigger":{…}}`. Everything else is a client-side convention.

### 2.1 Limit orders

| `tif` | Behaviour [DOCS "Order types"] | If it cannot do its job |
| --- | --- | --- |
| `Gtc` | Match what crosses, rest the remainder until filled or canceled. | — |
| `Ioc` | Match what crosses immediately, cancel the remainder. | Nothing matched → per-order error `Order could not immediately match against any resting orders.`, status `iocCancelRejected` ([LIVE] status seen in `historicalOrders`). |
| `Alo` | Post-only: added to the book only if it would not match. | Would cross → `Post only order would have immediately matched, bbo was {bbo}.`, status `badAloPxRejected`. Never repriced. |

Matching is price-time priority; price is an integer multiple of tick, size of lot [DOCS "Order book"].
A partially filled `Ioc` returns `filled` with the partial `totalSz` (inferred; `exchange.md` 12.2).

Block-level ordering [DOCS HyperCore "Order book"]: within a consensus batch, (1) actions that send
no GTC/IOC order (i.e. ALO-only and non-order actions), then (2) cancels, then (3) actions with at
least one GTC or IOC. A modify is classed by the order it places. A simulator processing one request
at a time does not need this, but it explains why a real ALO placed "at the same time" as a taker
wins.

A fourth tif value, `"FrontendMarket"`, appears in **responses** as `tif` with
`orderType: "Market"` for orders placed from the web UI [LIVE `historicalOrders`]. Whether the
server accepts it on the wire from API clients is UNVERIFIED (a third-party SDK lists it as accepted
and "similar to Ioc"). Neither official SDK sends it.

### 2.2 "Market" orders are aggressive IOC limits

There is no market order type on the wire. Both official SDKs do the same thing:

```
px  = mid (allMids) unless the caller passed px
px *= (1 + slippage) for buys, (1 − slippage) for sells      # default slippage = 0.05
px  = round(float(f"{px:.5g}"), (6 if perp else 8) − szDecimals)
order(tif = "Ioc", reduce_only = False)        # market_open
order(tif = "Ioc", reduce_only = True)         # market_close, sz defaults to |szi|
```

[PY] `Exchange._slippage_price`, `market_open`, `market_close`; `DEFAULT_SLIPPAGE = 0.05`.
[RS] `calculate_slippage_price`, same 5% default. ccxt also defaults to 5% [CCXT `defaultSlippage`].

Worked [LIVE numbers]: BTC mid 59118.5, `szDecimals` 5. Buy: `59118.5 × 1.05 = 62074.425` →
5 significant figures `62074` → 1 decimal → wire `"62074"`. Sell: `56162.575` → `"56163"`.
ETH mid 1624.45 (`szDecimals` 4) buy → `1705.6725` → `"1705.7"`.

Consequences for the simulator:

- The limit price is a *cap*, not the execution price. Fill at the book, level by level, and stop
  at the limit. `avgPx` is the size-weighted fill price.
- If the book cannot fill the full size within the limit, the rest is canceled (IOC). Nothing
  matched at all → `iocCancelRejected` as above.
- `No liquidity available for market order.` (`marketOrderNoLiquidityRejected`) exists [DOCS] but is
  only reachable by server-side market orders (UI `FrontendMarket`, triggered market TP/SL,
  liquidations) — inferred. An SDK "market" order that finds an empty book gets the IOC error.

Server-side slippage figures for the order kinds the server itself turns into market orders [DOCS]:

| Kind | Max slippage | Source page |
| --- | --- | --- |
| TP/SL market (`isMarket: true`) | 10% | "Take profit and stop loss orders" |
| TWAP suborder | 3% | "Order types" |

### 2.3 Trigger orders (stop / take-profit)

`{"trigger":{"isMarket":bool,"triggerPx":"…","tpsl":"tp"|"sl"}}`.

| Rule | Detail | Source |
| --- | --- | --- |
| Trigger reference | **Mark price**, not last trade | [DOCS] TP/SL page |
| `isMarket: true` | On trigger, becomes a market order with 10% slippage tolerance. The request's `p` is still required on the wire; whether the server uses `p` or its own 10% bound is UNVERIFIED. | [DOCS] |
| `isMarket: false` | On trigger, a limit order at `p` is placed. It can rest if the market has moved through `p`. | [DOCS] |
| Direction check | `sl`: a sell triggers when mark ≤ `triggerPx`, a buy when mark ≥ `triggerPx`. `tp`: a sell triggers when mark ≥ `triggerPx`, a buy when mark ≤ `triggerPx`. | [DOCS] "Order types" (stop: trigger above mid for longs/buys, below for shorts/sells; take: the reverse); [LIVE] `triggerCondition` strings below |
| Already-triggered price | A trigger that would fire immediately is rejected: `Invalid TP/SL price.` (`badTriggerPxRejected`) | [DOCS] error table + TP/SL page ("dragging in a way that causes the order to immediately execute will lead to an error") |
| Margin | Untriggered trigger orders are not on the book. That they reserve no margin is UNVERIFIED. | |
| Cancel | `cancel` works on trigger orders by oid, except with `f: true` (fast cancel), which is rejected for trigger orders | [DOCS] exchange endpoint |

How trigger orders look in `historicalOrders` / `frontendOpenOrders` [LIVE fixture]:

| Field | Untriggered | After trigger |
| --- | --- | --- |
| `isTrigger` | `true` | `false` |
| `triggerCondition` | `"Price above 136.77"` / `"Price below 121.6"` | `"Triggered"` |
| `triggerPx` | `"136.77"` | `"0.0"` |
| `orderType` | `"Stop Market"`, `"Stop Limit"`, `"Take Profit Market"`, `"Take Profit Limit"` | unchanged |
| `tif` | `null` | `"Gtc"` |
| `status` sequence | `open` → `triggered` | same oid then `open` → `filled` |

For non-trigger orders: `triggerCondition: "N/A"`, `triggerPx: "0.0"`, `isTrigger: false`,
`orderType: "Limit"` (or `"Market"` for UI orders).

Trailing stop and TWAP are separate actions (`trailingStop`, `twapOrder`), not order types. TWAP:
30 s minimum interval, 5 min – 7 d duration, $100 minimum total, suborders capped at 3× normal size
when catching up [DOCS].

TWAP as Shadowbook runs it:

- **Slice count:** fixed at the start, at one slice per 30 s but no more than one per 10 USDC of the
  order's value at the mark. The docs' two examples give this rule: "$10,000 order over 1 hour is
  split into ~121 suborders of ~$83, sent every 30 seconds" and "$10,000 order over 4 days is split
  into ~1,000 suborders of ~$10, sent roughly every 6 minutes". Slices are evenly spaced over the
  running time.
- **Slice size:** slice k aims at `k / n × size` and takes at most 3 normal slices, rounded down to
  the lot. With `t` (randomize), every slice but the last is scaled by up to ±20%. That factor
  comes from a hash of the TWAP id and slice number, so a replay sends the same slices.
- **Execution:** a slice is an IOC at most 3% through the touch midpoint (the node's 1.03 / 0.97
  mid-price builder with an IOC tif; reading it as the TWAP slice is an inference; same grid rule
  as liquidation orders, 11.3), exempt from the
  10 USDC minimum order value. A slice that finds nothing to fill is caught up later. Slice fills
  have `hash` 0x00…0 [DOCS] and carry `twapId` in `userFills` and `userTwapSliceFills`.
- **Responses** [DOCS, exchange-endpoint]: `{"running":{"twapId":N}}`, `"success"` and `{"error":…}`
  inside `data.status`.
  - From the node's error table (`exchange.md` 13.3): `TWAP order value too small. Min is $100.`,
    and `Reduce-only TWAP order would increase position.` for a reduce-only TWAP with no position
    or on the position's own side. Assumed: `Invalid TWAP size.`
  - The twapId comes from the order-id sequence.
- **`twapHistory`** (shape from the TypeScript SDK's `TwapHistoryResponse`): an `activated` row
  when a TWAP starts and a `finished` / `terminated` row when it ends. `time` is in seconds, and
  `state` carries `stopPx` and `trigger` as `null`, since the API action has neither.
- **Websocket:** `userTwapHistory` and `userTwapSliceFills` send a snapshot (`isSnapshot: true`)
  on subscribe: every `twapHistory` row, and the newest 30 slice fills oldest first, like the
  `userFills` snapshot. After that they stream a history row when a TWAP starts or ends and a
  `{fill, twapId}` row for each slice fill. `twapStates` lists `[twapId, state]` for the running
  TWAPs on its dex (`state` as in `twapHistory`, with the size and notional executed so far). It
  pushes on subscribe, on the user-state timer, and when a TWAP starts, ends or fills a slice. Row
  shapes for the three channels come from the docs and the TypeScript SDK; Hyperliquid has only
  been seen sending them empty (`websocket.md` 5.19).

Trailing stop [DOCS, order-types]: "a market order that is activated when the mark price retraces
from its best level by the selected distance or percentage". A sell follows the highest mark since
activation, a buy the lowest; "the trigger price never moves in the opposite direction"; perps only.
Shadowbook implements it as a stop-market trigger order whose `triggerPx` the engine moves on every
mark update. Assumptions, since the docs are silent on them [ASSUMED]:

- `activationPx` starts trailing when the mark reaches it (at or above for a sell, at or below for a
  buy); `null` starts it at placement. Before activation the order cannot fire, and its `triggerPx`
  shows one retracement from the mark at placement.
- The level is `best × (1 ∓ pct)` or `best ∓ px`, rounded away from the mark to a valid perp price
  (5 significant figures, `6 − szDecimals` decimals), so it never fires early.
- `pct` must carry a `%` sign and lie strictly between 0% and 100%; `px` must be positive and below
  the mark for a sell. Anything else is `{"status":"err","response":"Trailing stop retracement is invalid."}`
  (the node table's text, `exchange.md` 13.3; which values it refuses is still assumed).
- In the order views it is a `"Stop Market"` order (no trailing-specific `orderType` is documented),
  and it is canceled with `cancel` / `cancelByCloid` like any trigger order.
- A spot asset is `"Trailing stops are only available for perp markets."`; a per-order rejection
  (size, notional, reduce-only) is an `err` response with the order's message.

### 2.4 `reduceOnly`

- An order with `r: true` may only decrease `|szi|`. If at placement it would increase the position
  (no position, or same direction):
  `Reduce only order would increase position. asset=<id>` (`reduceOnlyRejected`) [DOCS; suffix
  from a testnet capture].
- A resting reduce-only order that stops being reducing (position closed or flipped by other fills)
  is canceled with status `reduceOnlyCanceled` [DOCS status table].
- An oversized reduce-only order is shrunk to the position, IOC or resting, and never flips it;
  a resting one shows `sz` = the position and `origSz` = the requested size [TESTNET, tickwright
  probes P1 and P3, 2026-10-06]. A resting reduce-only order also shrinks with the position.
- A reduce-only IOC with size `"0"` closes the whole position: a dust amount that a client rounded
  to `"0"` was accepted on mainnet and the position closed in full [REPORT ccxt#30036]. Shadowbook
  does the same and raises a `ZeroSizeClosedPosition` warning (`policy::
  ZERO_SIZE_REDUCE_ONLY_IOC_CLOSES_ALL`).
- [PY] `market_close` always sends `r: true`.

### 2.5 `grouping`

| `grouping` | Meaning [DOCS TP/SL page] | Constraints |
| --- | --- | --- |
| `"na"` | Independent orders. | — |
| `"normalTpsl"` | First order is the **parent**; following trigger orders are its children (OCO). Children have a fixed size equal to the parent's. | Children must be `r: true` trigger orders — "non-reduce-only TP/SL orders" is a whole-request pre-validation error [DOCS error page]; wording UNVERIFIED. |
| `"positionTpsl"` | All orders are TP/SL attached to the **existing position**. Size `"0"` = entire position at trigger time (resizes with the position); an explicit size is fixed. | Same reduce-only requirement. Orders show `isPositionTpsl: true`, `sz: "0.0"`, `origSz: "0.0"` [LIVE fixture]. |

`normalTpsl` child lifecycle [DOCS], quoted because it is easy to get wrong:

1. Parent fully fills at placement → children are placed immediately.
2. Parent rests (unfilled or partially filled) → children are **untriggered and not placed**; they
   appear in the parent's `children` array [LIVE fixture: `"children":[{…"orderType":"Stop Market"…}]`].
3. User cancels the parent, even after a partial fill → **children are canceled too**.
4. Parent is partially filled and then canceled *for insufficient margin* → children are placed as
   if the parent had fully filled.
5. One child fills → the sibling is canceled with status `siblingFilledCanceled` [DOCS status table].

Response statuses for bracket legs: see `exchange.md` 12.2 (`"waitingForFill"` /
`"waitingForTrigger"`, mapping UNVERIFIED).

---

## 3. Tick, lot and minimum-notional validation

Inputs: `szDecimals` per asset from `meta.universe` (perp) or `spotMeta.tokens` (spot base token).
`MAX_DECIMALS` = 6 for perps, 8 for spot.

| Check | Rule [DOCS "Tick and lot size"] | Rejection |
| --- | --- | --- |
| Size lot | `s` has at most `szDecimals` decimals. | UNVERIFIED string. [CCXT] lists `Order has invalid size` (substring). |
| Size zero | `s` > 0, except `"0"` on position TP/SL. | [CCXT] `Order has zero size.` |
| Price tick | `p` has at most **5 significant figures** AND at most `MAX_DECIMALS − szDecimals` decimals. **Integer prices are always valid** regardless of significant figures. | `Price must be divisible by tick size.` (`tickRejected`) [DOCS] |
| Min notional (perp) | `sz × px ≥ 10` USD | `Order must have minimum value of $10.` (`minTradeNtlRejected`) [DOCS] |
| Min notional (spot) | `sz × px ≥ 10` quote tokens | `Order must have minimum value of 10 {quote_token}.` [DOCS]; status `minTradeNtlRejected` [LIVE: a 1 PURR @ 0.09 spot order] |

Notes:

- There is no fixed tick size. The tick at a given price is `10^(max(⌊log10 px⌋ − 4, −(MAX_DECIMALS − szDecimals)))`
  for non-integer prices; above 99999 any integer is valid.
- Docs examples (perp): `1234.5` ok, `1234.56` not; `0.001234` ok, `0.0012345` not; with
  `szDecimals = 1`, `0.01234` ok, `0.012345` not. `123456` ok, `12345.6` not.
- Live consequence: BTC (`szDecimals` 5) allows 1 decimal, but at ~59,000 five significant figures
  already forces integer prices — the live book is quoted in whole dollars [LIVE `l2Book`].
- Trailing zeros are irrelevant to validity (`"59119.0"` and `"59119"` are the same price) but not
  to signing (`exchange.md` section 10).
- Which price the min-notional check uses for a limit order (limit price vs mark) is UNVERIFIED;
  limit price is the natural reading. The $10 minimum spares only an order that closes the whole
  position (any type, or a reduce-only order larger than it); a partial close under $10 is
  rejected, reduce-only or not [TESTNET, tickwright probes P7 and P9, 2026-10].
- `triggerPx` presumably obeys the same tick rule; UNVERIFIED.
- Several per-order errors carry an ` asset=<id>` suffix on the live server. Captured on testnet:
  reduce-only, minimum value, IOC no-match, and the cancel error `Order was never placed, already
  canceled, or filled. asset=4`; in client reports: insufficient margin (`asset=15`) and TP/SL price
  (`asset=0`). A captured post-only error has none. Shadowbook appends it to exactly those
  (`RejectReason::has_asset_suffix`). See `exchange.md` 13.1.
- Some tick errors are raised in pre-validation and come back as **one** error for the whole batch
  [DOCS "Error responses"]; `exchange.md` 12.5.

Live `szDecimals` distribution, main dex, 179 listed perps [LIVE `meta`]: 0 → 99 assets, 1 → 51,
2 → 22, 3 → 5, 4 → 1 (ETH), 5 → 1 (BTC).

---

## 4. Price bands and order-size caps

### 4.1 Price band

| Rule | String | Source |
| --- | --- | --- |
| A limit price too far from the reference price is rejected in pre-validation (whole request). | `Order price cannot be more than 80% away from the reference price` | Existence: [DOCS] "order too far from reference price". Exact string and the 80% figure: [CCXT] only — UNVERIFIED against a primary source. |
| Per-order oracle check. | `Order price too far from oracle` (`oracleRejected`) | [DOCS] error table. Threshold not documented — UNVERIFIED. |

What "reference price" is (mark, oracle or mid) is UNVERIFIED. The SDK's 5% market slippage and the
server's 10% TP/SL slippage are both far inside the band, so a simulator that implements the 80%
rule against mark covers every realistic client.

**The band is not symmetric.** The node's band gate (release #115, reconstructed from the binary in
github.com/lalalune/hyperliquid-source, `research/work-items/RE-004-order-band-gates-115`) admits
`r = px / ref − 1` when `0.8 > |r|`, or when `r > 0` and `r ≤ 1 / (1 − 0.8) − 1 = 4`: "80% away"
is measured from the order price above the reference, so the upper edge is **5×** (inclusive) and
the lower edge 0.2× (strict).

**Only the aggressive side is bounded.** Live open orders (`frontendOpenOrders` of about 1,790
leaderboard accounts, `historicalOrders`, and `candleSnapshot` at each order's timestamp,
2026-12-16) show passive orders far past both edges, from accounts with `userRole` `user` that are
not on the exemption list:

| Account | Order | Price when placed | Ratio |
| --- | --- | --- | --- |
| `0x469e…58a5` | SOL bid 5.0 (ladder 5.0–11.15) | 54.8–55.6 (15 m candle) | 0.090–0.091× |
| `0x469e…58a5` | SOL bid 10.0 | 53.82–53.98 (1 m) | 0.185–0.186× |
| `0x601c…4f54` | SOL bid 10.1 | 53.8–54.8 (15 m) | 0.184–0.188× |
| `0x601c…4f54` | ONDO bid 0.029 | 0.234–0.236 (15 m) | 0.123× |
| `0xa5fd…15ff` | MET bid 0.028 | 0.338–0.347 (1 h) | 0.081–0.083× |
| `0xa5fd…15ff` | ALGO ask 0.95, GTC, not reduce-only | 0.0876–0.0925 (15 m) | **10.3–10.8×** |
| several | asks at 1.9–4.3× (MELANIA, HYPE) | | |

The ALGO ask is past the 5× edge as well, so neither edge bounds a passive order. A resting order
can only show the passive side (a buy far above the market fills at once), and a
refused order leaves no public trace, so the aggressive edges rest on the gate and on ccxt's error
string. Shadowbook refuses a buy above 5× the reference and a sell at or below 0.2× of it, and
admits any passive price.

**Exempt accounts.** Before the band the perp gate calls an exemption test (binary `0x421a520`,
GOT slot `0x64e5ae8`) that compares the user with eight hard-coded addresses and admits a match
without the band. Their mainnet `userRole`: HLP `0xdfc2…f303` and its children Strategy A
`0x0104…703a` and Strategy B `0x31ca…974b` (vaults); `0x7684…9b08` and `0xc64c…18d8` (users);
`0x07be…c2ad`, `0x93e2…333d`, `0xa150…a0b0` (`missing`). Shadowbook exempts the same eight
(`policy::PRICE_BAND_EXEMPT`); a paper account can only be one of them by opening it at that
address. Neither SOL bidder above is on the list, so the exemption does not explain them.

**The other three writers of the band status.** Besides the perp and spot gates, three functions
of the node write the band refusal (`0x63`): `0x5a21510`, `0x5a21ed0` and `0x2d3a160`, which are
copies of one order price shaping step (`RE-006-order-price-shape-115` in the same repository).
They build a limit price for an order the node prices itself: a reference (the request's own or
the mark row), moved by an amount or by a fraction in units of 1/100000, then × 1.1 for a buy or
× 0.9 for a sell put on the tick grid (a sell one tick up). The 10% factor is the TP/SL market
slippage of 2.3. On that price they run, in order: a size × price overflow cap (`0x6d`), an
available-amount cap (`0x6c`), a minimum value of 10 USDC (`0xc8`, skipped for two
system-looking users of 20 bytes `0xff` or `0xee`), a time gate (`0x78`), then the same band
(`0x63`) of the final limit against the moved reference, with the same exemption slot. Since the
limit is 1.1× or about 0.9× that reference, the band cannot refuse it at p = 0.8, so for the
orders this step builds the band is inert; Shadowbook does not model it there.

### 4.2 Maximum order value

[DOCS "Contract specifications"], confirmed by [LIVE] `{"type":"maxMarketOrderNtls"}` →
`[[25,"30000000.0"],[20,"5000000.0"],[10,"2000000.0"],[1,"500000.0"]]` (rows: minimum max-leverage,
cap):

| Asset max leverage | Max market order value | Max limit order value |
| --- | --- | --- |
| ≥ 25 (BTC, ETH) | $30,000,000 | $300,000,000 |
| 20 – 24 (SOL, XRP) | $5,000,000 | $50,000,000 |
| 10 – 19 | $2,000,000 | $20,000,000 |
| < 10 | $500,000 | $5,000,000 |

Limit cap = 10 × market cap [DOCS]. Rejection string: `Order value too large. Max is $<cap>.`, from
the node's error table (`exchange.md` 13.3). Which API orders count as "market"
(only `FrontendMarket`, or any marketable IOC) is UNVERIFIED.

### 4.3 Open-interest caps

Per-asset OI caps exist on the main dex. [LIVE] `{"type":"perpsAtOpenInterestCap"}` →
`["CANTO","FTM","HMSTR","JELLY","LOOM","RESOLV","RLB","SAGA","SOPH","VINE","ZEREBRO"]`. For an asset
at its cap [DOCS error table]:

| Situation | String | Status |
| --- | --- | --- |
| Order would increase the user's position | `Order would increase open interest while open interest is capped` | `positionIncreaseAtOpenInterestCapRejected` |
| Order would flip the position | same string | `positionFlipAtOpenInterestCapRejected` |
| Price more aggressive than oracle | `Order rejected due to price more aggressive than oracle while at open interest cap` | `tooAggressiveAtOpenInterestCapRejected` |
| OI rising too fast (any asset) | `Order would increase open interest too quickly` | `openInterestIncreaseRejected` |
| Resting order canceled later for the same reason | — | `openInterestCapCanceled` |

The cap values for main-dex assets are not exposed by any info request found. HIP-3 dexes expose
theirs in `perpDexLimits` (`totalOiCap`, `oiSzCapPerPerp`, `coinToOiCap`) [LIVE].

**HIP-3 streaming OI caps.** [LIVE] 2026-12-17, all 10 builder dexes:

- `perpDexs[].assetToStreamingOiCap` equals `perpDexLimits.coinToOiCap` of the same dex, coin for
  coin and value for value (xyz 150 coins, flx 15, km 22, and the rest). They are notional caps
  in the dex's collateral: `xyz:AAPL` 200,000,000, `xyz:ANT` 750,000,000, `km:XIAOMI` 140,000.
  xyz's `totalOiCap` is 10,000,000,000 and `oiSzCapPerPerp` 20,000,000,000; flx 200,000,000
  and 10,000,000,000.
- `perpsAtOpenInterestCap` takes `dex` and honours it: `"xyz"` → `[]`, `""` → the first dex's
  list, an unknown dex → HTTP 500 `null`.
- The cap is compared with the one-sided open interest. At the same moment `xyz:ANT` had
  `openInterest` 4,077,022 × mark 134.65 = 549M against its 750M cap (0.73), and `xyz:IREN` 0.55,
  yet xyz reported no capped coin. Counting both sides (1.46 and 1.10) would have capped both.
- The node's error table has no HIP-3-specific text. Docs [DOCS HIP-3 "Open interest caps"]:
  notional caps apply per asset and to the dex total, a size cap of `oiSzCapPerPerp` per asset.
  Which `streaming` refers to (a cap that moves toward a newly set value over time, by the name)
  could not be observed: no builder-dex coin was at or near its cap, and every streaming cap
  equalled its set cap.

Simulator shortcut: mirror `perpsAtOpenInterestCap` from mainnet, for the first dex and every
builder dex, and reject position-increasing orders in those coins with the texts above; a paper
account cannot move real OI. Shadowbook polls each dex once a minute (one request per dex).

---

## 5. Open-order and position limits

| Limit | Value | Source |
| --- | --- | --- |
| Open orders per user | `1000 + floor(volume / 5,000,000)`, capped at **5000** | [DOCS "Rate limits and user limits"] |
| At ≥ 1000 open orders | a new order is rejected if it is **reduce-only or a trigger order** | [DOCS] |
| Position size limit | "N/A" — no per-address position limit | [DOCS "Contract specifications"] |
| Position vs leverage | A position's notional may not reach a margin tier whose max leverage is below the user's set leverage: `Order would cause position to exceed margin tier limit at current leverage` (`perpMaxPositionRejected`) | [DOCS]; tiers in section 10 |
| Builder approvals | 10 active per user | [DOCS "Builder codes"] |
| `scheduleCancel` | time ≥ now + 5 s; 10 triggers per UTC day; $1,000,000 traded volume | [DOCS] exchange endpoint; volume from a mainnet reply (`exchange.md` 11.6) |
| Unified / portfolio-margin accounts | 50,000 user actions per day | [DOCS "Account abstraction modes"] |

Rejection string for the open-order cap is UNVERIFIED. Whether the cap counts untriggered trigger
orders and bracket children is UNVERIFIED. Shadowbook counts untriggered trigger orders and refuses
a trigger order (reduce-only or not) and any reduce-only order once 1000 orders are open, even when
volume has raised the cap above 1000 (test `trigger_orders_are_refused_at_1000_open_orders`).

---

## 6. Self-trade behaviour

[DOCS "Self-trade prevention"]: "Trades between the same address cancel the resting order instead of
causing a fill. No fees are deducted, nor does the cancel show up in the trade feed." This is
"expire maker":

1. The aggressing order walks the book.
2. On meeting a resting order from the same address, that resting order is canceled with status
   `selfTradeCanceled` ([DOCS] status table).
3. The aggressor **continues** against the liquidity behind it, up to its limit price.

Scope is the address: sub-accounts and vaults are separate addresses, so they can trade with each
other and with the master.

In a paper exchange that matches users only against the mirrored mainnet book, a user's own resting
orders are the only orders that can self-trade. The rule still matters: a user with a resting bid
at 100 who sends a marketable sell must get the bid canceled and then fill against mainnet bids, not
fill against themselves.

---

## 7. Fees

### 7.1 Schedule

[LIVE] `userFees.feeSchedule` for an address with no history is the base schedule; it matches the
docs table exactly. Rates are decimal fractions as strings.

| Tier | 14-day weighted volume | Perp taker (`cross`) | Perp maker (`add`) | Spot taker (`spotCross`) | Spot maker (`spotAdd`) |
| --- | --- | --- | --- | --- | --- |
| 0 | — | `0.00045` | `0.00015` | `0.0007` | `0.0004` |
| 1 | > $5M | `0.0004` | `0.00012` | `0.0006` | `0.0003` |
| 2 | > $25M | `0.00035` | `0.00008` | `0.0005` | `0.0002` |
| 3 | > $100M | `0.0003` | `0.00004` | `0.0004` | `0.0001` |
| 4 | > $500M | `0.00028` | `0.0` | `0.00035` | `0.0` |
| 5 | > $2B | `0.00026` | `0.0` | `0.0003` | `0.0` |
| 6 | > $7B | `0.00024` | `0.0` | `0.00025` | `0.0` |

Wire names: tier 0 is `feeSchedule.{cross,add,spotCross,spotAdd}`; tiers 1–6 are
`feeSchedule.tiers.vip[i]` with `ntlCutoff` (`"5000000.0"` …).

- Volume: rolling 14 days, assessed at the end of each UTC day.
  `weighted volume = perp volume + 2 × spot volume` [DOCS]. `userFees.dailyUserVlm` carries
  `{date, userCross, userAdd, exchange}` per day (15 entries [LIVE]).
- Sub-accounts share the master's tier; vaults are separate [DOCS].
- One tier across perps, HIP-3 perps and spot [DOCS].

Maker rebate tiers (`feeSchedule.tiers.mm`) — by the user's share of 14-day **maker** volume:

| `makerFractionCutoff` | Maker rate (`add`) |
| --- | --- |
| `0.005` (> 0.5%) | `-0.00001` |
| `0.015` (> 1.5%) | `-0.00002` |
| `0.03` (> 3.0%) | `-0.00003` |

Rebates are paid on each fill to the trading wallet [DOCS]; a negative `fee` in a fill is a rebate.

Staking discount (`feeSchedule.stakingDiscountTiers`; `bpsOfMaxSupply` is basis points of HYPE max
supply, i.e. `0.0001` bps of 1B = 10 HYPE):

| Tier | HYPE staked | `bpsOfMaxSupply` | `discount` |
| --- | --- | --- | --- |
| — | 0 | `0.0` | `0.0` |
| Wood | > 10 | `0.0001` | `0.05` |
| Bronze | > 100 | `0.001` | `0.1` |
| Silver | > 1,000 | `0.01` | `0.15` |
| Gold | > 10,000 | `0.1` | `0.2` |
| Platinum | > 100,000 | `1.0` | `0.3` |
| Diamond | > 500,000 | `5.0` | `0.4` |

Referral: `feeSchedule.referralDiscount "0.04"` — 4% off for the first $25M of volume when a
referral code is set; the referrer earns 10% of the referee's fees for the first $1B. Does not apply
to vaults or sub-accounts [DOCS "Referrals"].

### 7.2 How the rate for a fill is composed

`userFees` returns the user's rates **after tier and staking discount, before referral discount**:
`userCrossRate`, `userAddRate`, `userSpotCrossRate`, `userSpotAddRate`, plus
`activeReferralDiscount` and `activeStakingDiscount`.

[LIVE] for a Diamond-staked tier-6 account: `userCrossRate "0.000144"` = `0.00024 × (1 − 0.4)`,
`userAddRate "0.0"`.

Per fill, from the docs' "Fee formula for developers" (reduced to the main-dex perp case):

```
taker_rate = userCrossRate × (1 − activeReferralDiscount)
maker_rate = userAddRate × (1 − activeReferralDiscount)     if userAddRate > 0
           = userAddRate                                    if ≤ 0   (rebates are not discounted)
fee        = ntl × rate            # ntl = fill px × fill sz
```

Verified on real fills [LIVE `userFills` fixture], which decompose as base × (1 − 4% referral) ×
(1 − 15% Silver):

| Fill | `ntl` | Rate | Computed | `fee` on the wire |
| --- | --- | --- | --- | --- |
| HYPE perp, taker (`crossed: true`), 39.29 @ 71.877 | 2824.04733 | `0.00045 × 0.96 × 0.85 = 0.0003672` | 1.036990… | `"1.03699"` |
| HYPE perp, maker (`crossed: false`), 10.0 @ 85.0 | 850 | `0.00015 × 0.96 × 0.85 = 0.0001224` | 0.104040 | `"0.104039"` |
| `@107` spot sell, taker, 52.57 @ 71.844 | 3776.83908 | `0.0007 × 0.96 × 0.85 = 0.0005712` | 2.15733048… | `"2.15733048"` |

The maker row shows the server does **not** round half-up: the exact product is 0.104040 and the
wire says `0.104039`. Fees are floating-point or truncated toward zero at 6 decimals (perp, USDC) /
8 decimals (spot). Shadowbook should truncate, and should not expect to reproduce the last digit.

Fill fields: `fee` (string, positive = paid), `feeToken` (`"USDC"` for perps), `crossed`
(`true` = this side was the taker), optional `builderFee` (string) when a builder fee was charged. `fee` includes the builder fee and
`builderFee` repeats that share (live mainnet fills, 2026-12-16; see `docs/spec/info.md` `userFills`).

When the fee is charged: on every fill, deducted from the perp balance. `closedPnl` in `userFills`
is **gross of fees**: the HYPE row above has `closedPnl "829.92267"` for closing 39.29 short at
71.877, which is exactly `(93.000 − 71.877) × 39.29` — a clean entry price only if the 1.03699 fee
is not netted [LIVE]. (The docs' "Entry price and pnl" page writes closed pnl as
`fee + side × (px − entry) × sz`; that is the UI figure, not the wire field.) Liquidation fills pay
ordinary fees; "there is no clearance fee on liquidations" [DOCS].

### 7.3 Builder fee

- Per order: `builder: {"b": address, "f": n}`, `f` in tenths of a basis point of fill notional
  (`f = 10` → 1 bp) [DOCS].
- Caps: **0.1% on perps** (`f ≤ 100`), **1% on spot** (`f ≤ 1000`) [DOCS].
- The user must first `approveBuilderFee` with a `maxFeeRate` ≥ the order's rate; signed by the
  main wallet, not an agent. `maxBuilderFee` info returns the approved maximum as a JSON number in
  tenths of a bp (`0` when none [LIVE]).
- Charged only where the fee is collected in the quote/collateral asset: both sides of perp trades,
  not the buying side of spot trades [DOCS].
- Charged **in addition** to the exchange fee, on the user who attached it.
- The builder needs ≥ 100 USDC perp account value and standard account mode [DOCS].
- Error when not approved: UNVERIFIED (`exchange.md` 13.2).

### 7.4 Spot and HIP-3 differences

| Case | Effect [DOCS "Fees"] |
| --- | --- |
| Spot | Separate rate columns (table above). Spot volume counts double toward the tier. Fee is charged in the asset received: buyer pays in base token, seller in quote (hence `feeToken`). |
| Spot pair of two quote assets ("stable pair") | 80% lower taker fee, maker rebate and volume contribution (× 0.2). [LIVE] fills on `@150` USDE/USDC and `@166` USDT0/USDC (2026-12-16): base-tier taker paid 0.00014 (0.0007 × 0.2; 0.0001344 with the referral discount), maker 0.00008 (0.0004 × 0.2), a −0.00001 rebate −0.000002: the positive maker fee is scaled too. Shadowbook scales the spot rate by 0.2 on a pair whose base is the quote of a listed pair; the volume factor is not modelled. |
| Aligned quote asset | Taker × 0.8, maker rebate × 1.5, +20% volume contribution. |
| HIP-3 perp | Rate × `scaleIfHip3`, where `deployerFeeScale` comes from `meta` (dex) `universe[i].deployerFeeScale`: `< 1` → `× (1 + scale)`; `≥ 1` → `× (2 × scale)`. With the common `"1.0"` the fee is **2×** the main-dex rate. Rebates are not scaled. |
| HIP-3 growth mode (`growthMode: "enabled"`) | Fees, rebates and volume contribution × 0.1. All-in baseline taker 0.0045% – 0.009%. |
| Outcome tokens | Fee only on closing/settling; no rebates. |

[LIVE] `xyz:XYZ100`: `"deployerFeeScale": "1.0"`, `"growthMode": "enabled"` → taker
`0.00045 × 2 × 0.1 = 0.00009`.

### 7.5 Worked example (base tier, no discounts)

Market buy 0.1 BTC, filled at the best ask 59119.0 [LIVE book at 23:11:24 UTC]:

```
ntl        = 0.1 × 59119.0          = 5911.90
taker fee  = 5911.90 × 0.00045      = 2.660355  USDC
same fill as maker (resting bid)    = 5911.90 × 0.00015 = 0.886785 USDC
with a referral code (first $25M)   = 2.660355 × 0.96   = 2.553941 USDC
with builder f = 10 (1 bp) on top   = + 0.591190 USDC to the builder
round trip (open + close as taker)  ≈ 0.09% of notional ≈ 5.32 USDC, i.e. 1.8% of the 295.60
                                      margin at 20× — the number an agent most often gets wrong
```

---

## 8. Funding

### 8.1 Formula

[DOCS "Funding"]. Rates are computed as an 8-hour rate and paid **hourly at one eighth**.

```
impact_bid_px, impact_ask_px = average execution price to sell / buy impact_notional on the book
impact_notional              = 20000 USDC for BTC and ETH, 6000 USDC for all other assets
premium  = ( max(impact_bid_px − oracle_px, 0) − max(oracle_px − impact_ask_px, 0) ) / oracle_px
P        = average of premium samples over the hour, sampled every 5 seconds
F_8h     = P + clamp(interest − P, −0.0005, +0.0005)        interest = 0.0001 (0.01% per 8 h)
F_hour   = F_8h / 8                                          # this is `fundingRate` on the wire
cap      : |F_hour| ≤ 0.005 (0.5% per hour), asset-independent
payment  = szi × oracle_px × F_hour                          # long pays when positive
```

Equivalent piecewise form of the hourly rate: if `−0.0004 ≤ P ≤ 0.0006` then `F_hour = 0.0000125`
(the interest-only rate, `0.00125%`/h); above that `F_hour = (P − 0.0005)/8`; below,
`F_hour = (P + 0.0005)/8`.

Checks against live data:

| What | Live value | Recomputed |
| --- | --- | --- |
| Instant premium, BTC [LIVE ctx] | `premium "-0.0005173323"` with oracle 59149.6, `impactPxs ["59118.0","59119.0"]` | `−(59149.6 − 59119.0)/59149.6 = −0.00051733232` |
| BTC hour ending 20:00 UTC [LIVE `fundingHistory`] | `premium "-0.0004675179"`, `fundingRate "0.0000040603"` | `(−0.0004675179 + 0.0005)/8 = 0.00000406026` |
| BTC hour ending 19:00 | `premium "-0.0004140877"`, `fundingRate "0.000010739"` | `0.0000107390375` |
| BTC hour ending 22:00 | `premium "-0.0003710319"`, `fundingRate "0.0000125"` | clamp inactive → `0.0001/8` |
| INIT hour ending 22:00 | `premium "-0.010093265"`, `fundingRate "-0.0011991581"` | `(−0.010093265 + 0.0005)/8 = −0.00119915813` |

So `fundingRate` is printed with at most 10 decimals, trailing zeros stripped. 104 of 179 listed
main-dex assets were at exactly `"0.0000125"` in the live snapshot.

The 0.5%/hour cap ("much less aggressive capping than CEX counterparts" [DOCS]) was never binding
in live data; the largest magnitude seen was INIT at −0.126%/h.

Field semantics:

- `metaAndAssetCtxs[i].funding`: the hourly rate that *would* be charged if the hour ended now,
  from the running premium average (inferred: BTC showed `"0.0000077946"` while the instant premium
  implied a different value). `premium`: the latest sample. `impactPxs`: `[bid, ask]`, strings;
  `null` when the book is empty [UNVERIFIED for the null case].
- `predictedFundings`: `[coin, [[venue, {fundingRate, nextFundingTime, fundingIntervalHours}]]]`;
  the Hyperliquid row is `"HlPerp"` with `fundingIntervalHours: 1` [LIVE].
- `fundingHistory`: `{coin, fundingRate, premium, time}`; one row per hour.

### 8.2 When it is charged

- Once per hour, on the hour UTC. [LIVE] timestamps are a few tens of ms after the boundary and
  identical across all coins for a given hour: `1795208400046`, `1795212000074`, `1795215600008`.
- Charged on the position held **at that instant**. There is no pro-rating: a position opened at
  hh:59:59 pays the full hour, one closed at hh:59:59 pays nothing (follows from the formula; no
  primary source states it explicitly).
- Settled in USDC against the perp balance (cross balance, or the isolated position's margin for
  isolated positions — the latter inferred from "isolated … only inputs are the isolated margin").
- "Funding is purely peer-to-peer and no fees are collected on the payments" [DOCS].

### 8.3 Which price

**Oracle price, not mark** [DOCS: "the spot oracle price is used to convert the position size to
notional value, not the mark price"]. Confirmed [LIVE] on a public vault's `userFunding` rows by
dividing out the price, in two markets trading well below oracle:

| Row (22:00 UTC) | Implied price `|usdc / (szi × rate)|` | Last trades at 22:00 (1m candle) |
| --- | --- | --- |
| INIT, `szi "-246663.0"`, `fundingRate "-0.0011991581"`, `usdc "-27.112218"` | 0.091661 | 0.09045 – 0.09060 |
| YGG, `szi "-1804941.0"`, `fundingRate "-0.0002414272"`, `usdc "-7.839356"` | 0.017990 | 0.017911 – 0.017932 |

The implied prices are clean 5-significant-figure oracle values and sit 1.3% / 0.4% above the
traded price, matching each market's negative premium.

### 8.4 How it appears

`userFunding` (and `userNonFundingLedgerUpdates` does **not** include it) [LIVE]:

```json
{ "time": 1795215600008,
  "hash": "0x0000000000000000000000000000000000000000000000000000000000000000",
  "delta": { "type": "funding", "coin": "BTC", "usdc": "0.074131", "szi": "-0.10023",
             "fundingRate": "0.0000125", "nSamples": null } }
```

- `usdc`: signed change to the user's balance, 6 decimals. **Positive = received.**
  `usdc = −szi × oracle_px × fundingRate`.
- `szi`: signed position at the funding instant. `hash`: all zeros (not a user transaction).
  `nSamples`: `null` on every row seen.
- One row per (hour, coin with a non-zero position).
- Also reflected in `clearinghouseState…position.cumFunding` = `{allTime, sinceOpen, sinceChange}`
  with the **opposite sign**: positive = the user has paid funding [LIVE: a short that received
  funding shows negative `sinceOpen`]. `sinceChange` resets when the position size changes.
- Funding is not in `unrealizedPnl` and does not move `entryPx`; it moves `totalRawUsd` directly.

### 8.5 Worked example (live numbers)

Long 0.1 BTC held through 22:00:00 UTC on 2026-11-20. `fundingRate = 0.0000125`; oracle at that
instant ≈ 59168.7 (implied by the vault row above: `0.074131 / (0.10023 × 0.0000125)`).

```
payment = 0.1 × 59168.7 × 0.0000125 = 0.073961 USDC paid by the long
userFunding.delta = { "coin":"BTC", "usdc":"-0.073961", "szi":"0.1", "fundingRate":"0.0000125", "nSamples":null }
annualised = 0.0000125 × 24 × 365 = 10.95%  of notional (the docs' "11.6% APR" compounds it)
```

A short of the same size receives `+0.073961`.

### 8.5a Synthetic funding in replays (Shadowbook)

Live, Shadowbook applies mainnet's own settlements. A websocket recording (`fixtures/ws/*.jsonl`)
has none, so a replay would charge no funding at all. With `replay_funding` (on by default in a
replay) the engine computes it for main-dex perps from what it replays:

- On every event, once per 5-second slot, it samples the premium of 8.1 from the visible book:
  impact prices for 20000 USDC (BTC, ETH) or 6000 USDC (others), averaged over the levels shown
  (a thinner book averages what it has), against the oracle; the mark, then the mid, stand in
  when the recording has no `activeAssetCtx`.
- When the hour ends, `F_hour = (P + clamp(0.0001 − P, ±0.0005)) / 8` from the hour's average,
  capped at ±0.5%, rounded to 10 decimals. [LIVE] `fundingHistory` (2026-12-16, last 48 hours of BTC, ETH,
  SOL, kPEPE, VVV, INIT, ZEC): every one of the 336 `fundingRate` values equals this formula
  applied to the row's `premium` to within 1e-10, so `premium` is the hour's average. An hour without samples pays the interest rate alone,
  `0.0000125`.
- The payment is made one minute after the hour (stamped on the hour) and only if no mirrored
  settlement for that hour arrived by then, so a recording that has settlements keeps them. The
  position is the one held at that minute, not at the hour itself.
- HIP-3 perps (deployer funding parameters) and hyperps are not computed.

### 8.6 Variants

| Market | Difference | Source |
| --- | --- | --- |
| HIP-3 perps | `premium = 0.5 × (impact_bid_px + impact_ask_px) / oracle_px − 1`. Verified [LIVE] on `xyz:XYZ100`: `25326/25296 − 1 = 0.0011859583`. Deployers set a funding multiplier, interest rate and clamp per asset (`perpDexs[].assetToFundingMultiplier`, `assetToFundingInterestRate`, `assetToFundingClamp`). | [DOCS], [LIVE] |
| HIP-3 observed | Two `xyz:XYZ100` hours fit `F_hour = 0.5 × (P − 0.0003)/8` exactly (multiplier 0.5, clamp 0.0003) — inferred from two points, not documented in this form. | [LIVE] |
| Hyperps | Oracle replaced by an 8 h EMA of the hyperp's own mark; premium samples are 1% of the usual formula. | [DOCS "Hyperps"] |

---

## 9. Margin modes and leverage

### 9.1 Modes

| Mode | Behaviour [DOCS "Margining"] | `leverage` object in `clearinghouseState` |
| --- | --- | --- |
| Cross (default) | All cross positions share the cross balance and each other's unrealized PnL. | `{"type":"cross","value":20}` |
| Isolated | Margin is assigned to one position. Its liquidation does not touch other positions, and vice versa. Margin can be added/removed (`updateIsolatedMargin`). | `{"type":"isolated","value":3,"rawUsd":"28.60603"}` |
| Strict isolated (`marginMode: "strictIsolated"`) | Isolated, and margin **cannot be removed**; it is released proportionally as the position closes. | as isolated |
| No cross (`marginMode: "noCross"`, HIP-3 only) | Isolated only, margin removal allowed. | as isolated |

`onlyIsolated: true` is deprecated and means "either `strictIsolated` or `noCross`" [DOCS]. On the
main dex exactly one listed asset carries it [LIVE]: `XTEN` (`strictIsolated`, 3×). [LIVE]
2026-12-17: the main dex has 8 isolated-only assets, all `strictIsolated`; every isolated-only
asset of `xyz` is `noCross`. Shadowbook reads `marginMode`: a `noCross` asset is isolated only but
lets margin be removed, and refuses `topUpIsolatedOnlyMargin` (`Asset not strict isolated`); it
used to treat every isolated-only asset as strict.

The mode is per (user, asset), set with `updateLeverage.isCross`. One position per asset
(`"type":"oneWay"`); there is no hedge mode [DOCS: `updateIsolatedMargin.isBuy` "won't have any
effect until hedge mode is introduced"].

### 9.2 Leverage setting

- Integer from 1 to the asset's `maxLeverage` [DOCS].
- **Default for an address that has never touched the asset** [LIVE `activeAssetData` on an unused
  address]: cross, `min(20, maxLeverage)` — BTC (max 40) → 20, ETH (max 25) → 20, ATOM (max 5) → 5,
  GMX (max 3) → 3; `XTEN` → `{"type":"isolated","value":3,"rawUsd":"0.0"}`.
- "The leverage of an existing position can be increased without closing the position. Leverage is
  only checked upon opening a position." [DOCS]. Decreasing leverage on an open position raises its
  initial margin; presumably rejected when the account cannot cover it — string UNVERIFIED.
- Switching cross ↔ isolated with an open position: rules and error strings UNVERIFIED.
- Leverage has no effect on a **cross** position's liquidation price — only on how much margin it
  locks [DOCS "Liquidations"]. It does set an isolated position's liquidation price.

### 9.3 Max leverage per asset

From `meta.universe[i].maxLeverage`; mirror it, do not hard-code it. [LIVE] snapshot of the 179
listed main-dex perps (56 more are `isDelisted: true`):

| `maxLeverage` | `marginTableId` | Count | Assets |
| --- | --- | --- | --- |
| 40 | 56 | 1 | BTC |
| 25 | 55 | 1 | ETH |
| 20 | 54 | 1 | SOL |
| 20 | 53 | 1 | XRP |
| 10 | 52 | 21 | AVAX, LTC, DOGE, SUI, kPEPE, CRV, LINK, BCH, APT, AAVE, WLD, UNI, ADA, NEAR, kBONK, ENA, HYPE, FARTCOIN, TRUMP, PUMP, ZEC |
| 10 | 51 | 9 | BNB, ARB, TRX, kSHIB, DOT, JUP, ONDO, PAXG, XPL |
| 5 | 5 | 56 | ATOM, DYDX, APE, OP, INJ, LDO, STX, CFX, COMP, SEI, RUNE, ZRO, TIA, PENDLE, FET, NEO, ZEN, FIL, PYTH, IMX, JTO, WIF, ENS, ETC, W, STRK, TAO, AR, kFLOKI, ETHFI, MNT, HBAR, EIGEN, ZK, RENDER, POL, XLM, SAND, ALGO, VIRTUAL, PENGU, SPX, S, MORPHO, BERA, KAITO, WLFI, ASTER, AVNT, MON, ICP, LIT, XMR, AXS, DASH, GRAM |
| 3 | 3 | 89 | all others (GMX, SNX, PURR, …) |

`position.maxLeverage` in `clearinghouseState` is normally the asset's value, but protocol vaults
differ: an HLP component vault shows `"maxLeverage": 50` on BTC and every other coin, with
maintenance margin computed from 50 [LIVE fixture `clearinghouseState`]. Do not use that fixture as
a model for a normal user.

---

## 10. Initial and maintenance margin

### 10.1 Formulas

| Quantity | Formula | Source |
| --- | --- | --- |
| Position value | `positionValue = sz × markPx` | [LIVE] |
| Initial margin, cross | `marginUsed = positionValue / leverage` — **floats with mark**, not fixed at entry | [DOCS]; [LIVE] exact on every cross position checked |
| Initial margin to place an order | `sz × px / leverage` must be available. Buying power uses **mark**: `maxTradeSz = availableToTrade × leverage / markPx` | [LIVE `activeAssetData`: `4075.68564 = 12048745.676451 × 20 / 59125.0`] |
| Maintenance margin rate | `mmr = 1 / (2 × maxLeverage_of_tier)` — "half of the initial margin at max leverage" | [DOCS] |
| Maintenance margin | `positionValue × mmr − maintenance_deduction` | [DOCS "Margin tiers"] |
| Transfer requirement | `max(initial_margin_required, 0.1 × total_position_value)` must remain after any withdrawal / transfer / isolated-margin removal. [LIVE] 2026-12-17: the max is taken **per cross position**, and on a builder dex there is no 10% floor (below) | [DOCS]; [LIVE] (section 12) |
| Order rejected for margin | `Insufficient margin to place order.` (`perpMarginRejected`); resting order canceled later at match time: `marginCanceled` | [DOCS] |

"Margin checks happen on the opening of a new order, and again for the resting side at the matching
of each order" [DOCS HyperCore "Order book"]. So a resting order can be canceled (`marginCanceled`)
at the moment it would fill.

Not documented, UNVERIFIED: how much margin a resting order reserves, and which price (limit or
mark) the placement check uses. Live observation: `withdrawable` equalled
`accountValue − totalMarginUsed` to the last digit for an account with resting orders on both sides
of an existing position, and was lower than that for another account with resting orders in a coin
where it had no position. A model consistent with both: an order reserves `sz × px / leverage` only
for the part that would increase the position beyond its current size; reducing orders reserve
nothing. Orders that reduce a position never need margin.

**`withdrawable`, per position** [LIVE 2026-12-17, the 6 standard-mode accounts of 11.2]:
`withdrawable = max(0, crossAccountValue − Σ_cross positions max(ntl/leverage, ntl/10) − order
reserve)`. The three accounts without resting orders match to 1e-6 (one holding 3x and 40x
positions sits 2,848.47 below the account-level `max(Σ margin, Σ ntl / 10)`); the two with a few
orders match once each order's increase × limit px / leverage is added (10.06 for one ZEC bid,
1,660.95 for a DOGE flip and an ETHFI add); the market maker with 802 orders, read in a separate
request from its state, lands within 85 of 2.49M. On `xyz` (unified accounts, 11.2a) a 20x cross
account's `withdrawable` is `accountValue − Σ ntl/leverage`: no 10% floor. Shadowbook:
`policy::transfer_margin`.

### 10.2 Margin tiers

`maintenance_deduction` makes maintenance margin continuous across tiers [DOCS]:

```
deduction(0) = 0
deduction(n) = deduction(n−1) + lowerBound(n) × (mmr(n) − mmr(n−1))
```

Tables with id < 50 are implicit: a single tier whose max leverage equals the id (`marginTableId: 3`
→ 3×, `5` → 5×) and are **not** listed in `meta.marginTables` [DOCS; LIVE]. Explicit tables, from
[LIVE] `meta.marginTables` (shape:
`[56, {"description":"tiered 40x","marginTiers":[{"lowerBound":"0.0","maxLeverage":40},{"lowerBound":"150000000.0","maxLeverage":20}]}]`):

| id | `description` | Assets | Tier | `lowerBound` (USDC) | `maxLeverage` | `mmr` | deduction (USDC) |
| --- | --- | --- | --- | --- | --- | --- | --- |
| 56 | `tiered 40x` | BTC | 0 | 0 | 40 | 0.0125 | 0 |
| | | | 1 | 150,000,000 | 20 | 0.025 | 1,875,000 |
| 55 | `tiered 25x` | ETH | 0 | 0 | 25 | 0.02 | 0 |
| | | | 1 | 100,000,000 | 15 | 0.033333… | 1,333,333.33 |
| 54 | `tiered 20x (2)` | SOL | 0 | 0 | 20 | 0.025 | 0 |
| | | | 1 | 70,000,000 | 10 | 0.05 | 1,750,000 |
| 53 | `tiered 20x` | XRP | 0 | 0 | 20 | 0.025 | 0 |
| | | | 1 | 40,000,000 | 10 | 0.05 | 1,000,000 |
| 52 | `tiered 10x (2)` | 21 assets, 9.3 | 0 | 0 | 10 | 0.05 | 0 |
| | | | 1 | 20,000,000 | 5 | 0.1 | 1,000,000 |
| 51 | `tiered 10x` | 9 assets, 9.3 | 0 | 0 | 10 | 0.05 | 0 |
| | | | 1 | 3,000,000 | 5 | 0.1 | 150,000 |
| 50 | `` (empty) | none listed | 0 | 0 | 50 | 0.01 | 0 |
| 5 | implicit | 56 assets | 0 | 0 | 5 | 0.1 | 0 |
| 3 | implicit | 89 assets | 0 | 0 | 3 | 0.166666… | 0 |

`{"type":"marginTable","id":56}` returns one table without the id wrapper [LIVE].

Initial margin and tiers: a position's notional may only enter tier `n` if the user's leverage is
≤ that tier's `maxLeverage`; otherwise `perpMaxPositionRejected` (section 5). The first tier
boundary on the main dex is $3M, so paper accounts with realistic balances never reach tier 1 —
implement the lookup, but single-tier behaviour is what will be exercised.

---

## 11. Liquidation

### 11.1 Trigger

| Mode | Liquidatable when | Source |
| --- | --- | --- |
| Cross | `cross account value < Σ maintenance margin of cross positions` (= `crossMaintenanceMarginUsed`) | [DOCS] |
| Isolated | `isolated margin incl. unrealized PnL < maintenance margin of that position` | [DOCS] |

All evaluated at **mark price** [DOCS], on each mark update (~3 s).

### 11.2 Liquidation price

[DOCS "Liquidations"]:

```
liq_price = price − side × margin_available / position_size / (1 − l × side)

l                          = 1 / MAINTENANCE_LEVERAGE = mmr of the tier at the liquidation price
margin_available (cross)   = account_value − maintenance_margin_required      (all cross positions)
margin_available (isolated)= isolated_margin − maintenance_margin_required    (this position)
price                      = current mark price
```

Verified [LIVE] to all printed digits (10 decimals) on standard-mode accounts:

| Case | Inputs | `liquidationPx` on the wire |
| --- | --- | --- |
| Cross short, one position | `szi −0.12459` BTC, mark 59154.0, account value 3088.68923, MM `7369.99686/80 = 92.124961` | `"82908.4718568262"` = `59154 + (3088.68923 − 92.124961)/0.12459/1.0125` |
| Cross, three positions | ETH short and HYPE short in an account also long BTC | matched with `margin_available = accountValue − crossMaintenanceMarginUsed` (the whole account), other positions held constant |
| Isolated short | `szi −114.0` XTEN, mark 0.18795, `marginUsed 7.17973`, `mmr 1/6` | `"0.2150829323"` = `0.18795 + (7.17973 − 21.4263/6)/114/(1 + 1/6)` |
| Isolated long | `szi 1962.0` XTEN, `marginUsed 122.823796` | `"0.1504184122"` |

- **Across a margin tier.** `l` alone is not enough when the liquidation price lands in another
  tier than the current notional: that tier's maintenance deduction moves the price too. Solving
  `margin_available + MM(mark) + szi × (P − mark) = |szi| × P × l_t − d_t` for `P` gives
  `P = (margin_available + MM(mark) − szi × mark + d_t) / (|szi| × l_t − szi)`, which is the formula
  above inside one tier. [LIVE] 2026-12-17: 299 positions of 6 standard-mode accounts (public
  `clearinghouseState`; unified accounts skipped) all match to 1e-6, and the account sums of
  `ntl × mmr − deduction` equal `crossMaintenanceMarginUsed` to the cent on all 6. One position
  needed the tier term: a cross JUP short of 943,340 (table 51, 5x above 3,000,000) shows
  `3.6178670921`; this solution gives 3.61786709206, the rate-only formula 3.4819.
- `liquidationPx` is `null` when the formula gives a non-positive price (e.g. a long backed by more
  collateral than its notional) [LIVE].
- For cross it is an estimate that moves with every other position and with funding [DOCS].
- Accounts in `unifiedAccount` / `portfolioMargin` mode do **not** follow this formula from
  one dex's `clearinghouseState` alone: their collateral is the spot balance. [LIVE] a unified
  account showed a perp `accountValue` of 334.41 but a `liquidationPx` consistent with its 419.34
  spot USDC. See 11.2a.

### 11.2a Unified accounts: one cross check over every USDC dex

[LIVE] 2026-12-17: 16 `unifiedAccount` accounts (of 120 leaderboard addresses with positions; 6
more were `portfolioMargin`), each read with `spotClearinghouseState` and the `clearinghouseState`
of all 11 perp dexes in one concurrent burst. For every one of the 95 cross positions with a
`liquidationPx` (first dex and `xyz`), the price solves the 11.2 equation with

```
margin_available = spot USDC total − Σ isolated marginUsed (every dex) − Σ crossMaintenanceMarginUsed (every dex)
```

to 1e-6, other positions held at their marks. So:

- The spot USDC `total` of a unified account is the whole balance: cash, the uPnL of every dex's
  positions and the isolated margins. Removing the isolated margins leaves the pooled cross equity.
- The cross check is one pool over the first dex and every builder dex whose `collateralToken` is
  0 (`xyz`, `mkts`, `io`, `abcd`, `para` on 2026-12-17; `flx`, `vntl`, `km` use USDH, `hyna` USDE,
  `cash` USDT0, and keep their own check). A position on `xyz` and one on the first dex share one
  `margin_available`.
- The first attempt, `spot USDC total − crossMaintenanceMarginUsed` of the first dex only, matched
  the 9 accounts with nothing on builder dexes and missed the other 7 by exactly the other dexes'
  maintenance plus the isolated margins.
- Spot USDC `hold` is what every USDC dex keeps back from a transfer (10.1): per first-dex cross
  position `max(ntl / leverage, ntl / 10)`, per builder-dex cross position `ntl / leverage`, plus
  every isolated `marginUsed`. To the cent on 14 of the 16 accounts; the other two had resting
  perp orders (one BTC order: 10,661.56 more). Pooled or per-dex account-level maxima match only
  10. Shadowbook reports `hold` this way (`Engine::unified_perp_usdc`), plus the order reserve.
- The perp `accountValue` each dex reports for a unified account does not follow from the
  balance (it depends on how USDC moved between the sides) and is not modelled.

Shadowbook (`policy::UNIFIED_CROSS_POOL`): a unified account's cross liquidation check, its
`liquidationPx` and its liquidation scope cover the first dex, every USDC builder dex it holds a
balance or position on, and the spot USDC its open orders hold. A pooled liquidation cancels the
account's spot orders with its perp orders, closes the cross positions of every pooled dex, and a
backstop zeroes every pooled balance and the spot USDC. That a liquidation closes the positions of
every pooled dex at once is inferred from the shared check; no unified multi-dex liquidation was
in the sample. Order margin checks stay per dex: a unified account still funds a builder dex with
`sendAsset` before trading there.

### 11.3 Process

[DOCS "Liquidations"]:

1. **Book liquidation.** When equity < maintenance margin, the position is sent to the order book
   as a market order. Any margin left after closing stays with the trader. No liquidation fee.
2. **Partial liquidation.** For a liquidatable position **larger than 100,000 USDC**, only **20%**
   is sent. After any block with a partial liquidation there is a **30 s cooldown**, during which
   every market liquidation order for that user is for the **entire** position. (Testnet threshold:
   10,000 USDC.)
3. **Backstop.** If equity falls below **2/3 of maintenance margin** without the book having fixed
   it, the liquidator vault (an HLP component) takes over:
   - cross: **all** cross positions and **all** cross margin transfer to the liquidator — the trader
     keeps nothing in the cross account;
   - isolated: that position and its isolated margin transfer; cross is untouched.
   The maintenance margin is **not returned** in a backstop liquidation.
4. **ADL.** If an account or isolated position goes negative, opposite-side traders are ranked by
   `(mark_price / entry_price) × (notional_position / account_value)` and closed at the previous
   mark price [DOCS "Auto-deleveraging"]. The counterparty's fill has `dir` `"Auto-Deleveraging"` (no
   fixture; the spelling nautilus_trader's Hyperliquid adapter parses from mainnet fills).

Docs wording for step 1: "The orders are for the full size of the position" (below the 100k rule).
Seen on mainnet [LIVE, 2026-12-16, public `userFills` of the HLP vault's children and of the
accounts they liquidated, `orderStatus` of the liquidation orders]:

- **Every position at once.** Account `0x4a82…6ee2` held five cross shorts (BTC, ETH, XRP, VVV,
  ZEC; 25k USDC in all). One liquidation sent five `LiquidationMarket` orders in the same block,
  consecutive oids in asset-index order (0, 1, 25, 178, 214), each for the whole position, though
  ETH alone (9568 USDC) would have restored the account. Shadowbook sends every position of the
  scope, by asset id, in one pass.
- **20% of a large position:** kPEPE short of 76,962,076 (about 285k USDC): `origSz` 15,392,415,
  exactly a fifth.
- **The bound:** `limitPx` is 1.2× (buy) or 0.8× (sell) the **midpoint of the best bid and ask**,
  not of the mark. The node's mid-price builders (release #115, `RE-014-mid-market-order-builder-115`
  in github.com/lalalune/hyperliquid-source) load exactly 1.2 / 0.8 for the record with tif byte 4
  (`LiquidationMarket`), round down to the price grid, and add one whole tick to a sell even when
  it is on the grid. Live: BTC 53679 = 1.2 × 44732.5, the mid of a 44732 / 44733 touch, where
  1.2 × the mark 44733 would give 53680; PUMP 0.002933 and kPEPE 0.004456 are what one-tick touches
  at their marks give (1.2 × mark gives 0.002932 and 0.004453). Shadowbook prices liquidation
  orders this way (`policy::mid_market_px`), from the mark only when a side of the book is empty.
  The order is `orderType` `"Market"`, `tif` `"LiquidationMarket"`, `reduceOnly` true.
- **Book liquidation fills** read like any close: `dir` `"Close Short"`, `crossed` true, and the
  liquidated user pays the taker fee (0.045% on all five orders above).
- **Backstop fills** carry `method` `"backstop"`, `fee` `"0.0"`, and `dir`
  `"Liquidated Cross Short"`, `"Liquidated Isolated Long"` and so on, on both sides (the
  liquidator's fill repeats the liquidated position's description). The liquidated user's side is
  `crossed` false, the liquidator's true.
- **Backstop price:** not the mark. Every position of the scope is taken at its mark moved by one
  common relative share, against the trader, so the closes themselves use up the equity:
  `px = mark × (1 − side × equity / notional)`, **truncated** (toward zero) to the price decimals
  (`6 − szDecimals`, no significant-figure limit). Shadowbook does this (`policy::backstop_px`); a
  rounding residue is written off. Evidence: 462 backstops in the fills of HLP's child vaults
  (2026-12-16); all nine multi-position cross backstops moved every position by the same share
  (SOL, BTC and ETH longs of one account all at −1.1082%; BTC and ETH pairs at −0.8652%,
  −0.8632%, −0.9636%, −1.2306%).
- **Truncation, not rounding to nearest** (2026-12-17). The STRK/ARB pair of account `0x4af2…`
  (1796627421861: STRK short 450000 taken at 0.0685, mark 0.06663; ARB long 135000 at 0.10588,
  mark 0.10896) looked 2e-4 apart: rounded to nearest, STRK needs a share in [0.027988, 0.028138]
  and ARB one in [0.028262, 0.028354]. Truncated, STRK needs [0.028065, 0.0282155) and ARB
  (0.028175, 0.028267], which overlap: a share of 0.0282 gives 0.068508966 → 0.0685 and
  0.105887328 → 0.10588. Over all ten multi-position backstops on record, one share fits each
  only under truncation; rounding half-up, half-even or up leaves five of them without one. The
  marks are not the cause: `markPx` carries 6 significant figures where it has them (SOL 82.8795,
  BTC 53609.7), so 0.06663 and 0.10896 are exact. Pricing each position in turn from the equity
  left also fits STRK/ARB (STRK first), but across all ten only with truncation as well.
- **A bankrupt account goes to the vault, not to ADL.** Account `0x2f4a…` was backstopped with
  negative equity: its HYPE, XPL and ETH longs were taken 2.042% *above* their marks and its ZEC
  short 2.042% below, i.e. at the prices that bring its equity to zero, and none of the latest
  2,000 fills of any of HLP's seven children reads `Auto-Deleveraging`. Shadowbook's backstop does the same by default;
  paper ADL (step 4) is opt-in (`auto_deleverage`).

Traces left behind:

- Fills carry a `liquidation` object: `{"liquidatedUser":"0x…","markPx":"84.955","method":"market"}`
  on **both** sides of the fill [LIVE fixture: seen on the maker counterparty]. `method` is
  `"market"` for book liquidation and `"backstop"` for backstop [LIVE, above].
- The user's open orders are canceled with status `liquidatedCanceled` [DOCS status table].
- Web-socket `userEvents` has a `liquidation` event (`lid`, `liquidator`, `liquidated_user`,
  `liquidated_ntl_pos`, `liquidated_account_value`) [RS types]; see the ws spec.

### 11.4 Worked example

Paper account with 1000 USDC, default cross 20× on BTC. Market buy 0.1 BTC filled at 59119.0 with
mark = 59119.0 [LIVE prices].

```
ntl                 = 5911.90
fee (taker 0.045%)  = 2.660355
accountValue        = 1000 − 2.660355 + 0                       = 997.339645
marginUsed (IM)     = 5911.90 / 20                              = 295.595
maintenance margin  = 5911.90 × 0.0125 (BTC tier 0, 1/(2×40))   = 73.89875
withdrawable        = 997.339645 − max(295.595, 0.1 × 5911.90)  = 406.149645
liquidationPx       = 59119 − (997.339645 − 73.89875) / 0.1 / (1 − 0.0125)
                    = 59119 − 9351.30020                         = 49767.69980
check at 49767.6998 : accountValue = 997.339645 − 0.1 × 9351.3002 = 62.2096
                      maintenance  = 4976.76998 × 0.0125          = 62.2096   ✓
backstop threshold  : accountValue < 2/3 × maintenance
```

Position notional is under 100k, so the whole 0.1 BTC is sent to the book as a market sell when
mark ≤ 49767.70. If it fills at 49700, the account is left with
`997.339645 − 0.1 × (59119 − 49700) − fee(4970 × 0.00045 = 2.2365) = 53.20` USDC.

Same trade in **isolated** 20×: isolated margin = 295.595 (whether the opening fee is taken from the
isolated margin or the cross balance is UNVERIFIED) →
`liq = 59119 − (295.595 − 73.89875)/0.1/0.9875 = 56873.97`. The mirror-image isolated short:
`59119 + 221.69625/0.1/1.0125 = 61308.59`.

Changing cross leverage from 20× to 40× changes `marginUsed` to 147.80 and `withdrawable` to
`997.34 − max(147.80, 591.19) = 406.15` (unchanged: the 10% rule binds), and leaves
`liquidationPx` at 49767.70.

---

## 12. `clearinghouseState` definitions

Shape and field types: see the `/info` spec and `fixtures/info/clearinghouseState*.json`. Every
identity below was recomputed on live accounts.

| Field | Definition | Check [LIVE] |
| --- | --- | --- |
| `marginSummary.totalRawUsd` | Net USDC cash: deposits − withdrawals + realized PnL − fees ± funding − cost of open positions. Negative for a net-long account. | — |
| `marginSummary.accountValue` | `totalRawUsd + Σ szi × markPx` over all positions (= cash + unrealized PnL). Includes isolated positions' margin. | `3352341.845256 + (−132159.854949) = 3220181.990307`, exact, 177 positions |
| `marginSummary.totalNtlPos` | `Σ |szi| × markPx` | exact |
| `marginSummary.totalMarginUsed` | `Σ position.marginUsed` | exact |
| `crossMarginSummary.*` | Same four, restricted to the cross account: cross balance and cross positions only. | `marginSummary.accountValue = crossMarginSummary.accountValue + Σ isolated marginUsed`: `13.451301 + 7.17973 = 20.631031` |
| `crossMaintenanceMarginUsed` | `Σ maintenance margin` over cross positions (section 10) | BTC only: `605.14542/80 = 7.564317` |
| `withdrawable` | `max(0, crossAccountValue − Σ_cross positions max(marginUsed, 0.1 × positionValue))` on the first dex (no 10% floor on a builder dex), further reduced by margin reserved for resting orders (10.1) | `334.40944 − max(332.800404, 332.800404) = 1.609036` exact; `3074.052821 − 1246.465552 = 1827.587269` exact |
| `time` | Server ms timestamp of the snapshot | |
| `position.szi` | Signed size, string | |
| `position.entryPx` | Size-weighted average entry. Updated only by trades that increase `|szi|`; unchanged by reducing trades [DOCS "Entry price and pnl"]. `null`-ability for flat positions: flat positions are simply absent. | |
| `position.positionValue` | `|szi| × markPx` | exact |
| `position.unrealizedPnl` | `szi × (markPx − entryPx)`; matches to ~1e-3 because `entryPx` is printed rounded | |
| `position.returnOnEquity` | `unrealizedPnl / (|szi| × entryPx / leverage.value)` | `0.0342 / (114 × 0.18825 / 3) = 0.00478` |
| `position.marginUsed` | cross: `positionValue / leverage.value`. isolated: the position's **current equity** = `leverage.rawUsd + szi × markPx` (allocated margin + unrealized PnL) | cross exact; isolated `28.60603 − 21.4263 = 7.17973` exact |
| `position.leverage.rawUsd` | isolated only: the position's cash leg (margin + entry notional for shorts; margin − entry notional for longs, hence negative for longs) | long: `"-245.934104"` |
| `position.liquidationPx` | section 11.2; string or `null` | |
| `position.maxLeverage` | asset max leverage (number) | |
| `position.cumFunding` | `{allTime, sinceOpen, sinceChange}`, positive = paid (8.4) | |
| `assetPositions[i].type` | always `"oneWay"` | |

Unrealized PnL is immediately usable as cross margin and is counted in `accountValue`; for isolated
positions it stays inside the position's margin [DOCS].

Closing trades: `closedPnl = side × (fill px − entryPx) × closed sz`, gross of fees (7.2); the fee
is reported separately in `fee`. Opening trades: `closedPnl "0.0"`. `dir` values in the fixtures [LIVE]: `"Open Long"`,
`"Open Short"`, `"Close Long"`, `"Close Short"`, and for spot `"Buy"` / `"Sell"`. A fill that flips
a position reads `"Long > Short"` / `"Short > Long"` [LIVE: HLP Strategy A's `userFills`,
2026-12-16, which also show `"Net Child Vaults"` for the parent vault netting its children].

Empty account [LIVE]: all four summary numbers `"0.0"`, `crossMaintenanceMarginUsed "0.0"`,
`withdrawable "0.0"`, `assetPositions []`.

---

## 13. Rate limits

### 13.1 IP limits (REST)

[DOCS "Rate limits and user limits"]: all REST requests from one IP share **1200 weight per minute**.

| Request | Weight |
| --- | --- |
| Any `exchange` action | `1 + floor(batch_length / 40)` (79 orders → 2) |
| `info`: `l2Book`, `allMids`, `clearinghouseState`, `orderStatus`, `spotClearinghouseState`, `exchangeStatus` | 2 |
| `info`: `userRole` | 60 |
| All other documented `info` | 20 |
| `info` with per-item surcharge: `recentTrades`, `historicalOrders`, `userFills`, `userFillsByTime`, `fundingHistory`, `userFunding`, `nonUserFundingUpdates`, `twapHistory`, `userTwapSliceFills`, `userTwapSliceFillsByTime`, `delegatorHistory`, `delegatorRewards`, `validatorStats` | +1 per 20 items returned |
| `candleSnapshot` | +1 per 60 items returned |
| `explorer` requests | 40 |

**What the server sends when the IP budget is exceeded** [LIVE, captured 2026-11-20 23:15:21 UTC by
sending weight-60 `userRole` requests back to back]:

```
HTTP/1.1 429 Too Many Requests
Content-Type: application/json
Content-Length: 4
Connection: keep-alive
Server: nginx/1.22.1
access-control-expose-headers: *
access-control-allow-origin: *
vary: origin
vary: access-control-request-method
vary: access-control-request-headers
X-Cache: Error from cloudfront

null
```

- Status `429`, body is the 4 bytes `null` with `Content-Type: application/json`.
- **No `Retry-After`**, no `X-RateLimit-*` headers, no explanatory text.
- [PY] `API._handle_exception` has a dedicated branch for a 4xx body that parses to JSON `null`
  (`if err is None: raise ClientError(status_code, None, response.text, None, response.headers)`),
  so the SDK surfaces it as `ClientError(429, None, "null", …)`. An object body without
  `code`/`msg` keys would make the SDK raise `KeyError` instead — send exactly `null`.
- The budget behaved like a refilling bucket rather than a hard per-minute window: 44 consecutive
  `userRole` requests (2640 documented weight) succeeded within 16 s before the 45th got `429`, and
  a weight-2 request succeeded 8 s later. Either the bucket allows a burst above 1200 or the real
  `userRole` weight is below the documented 60. Shadowbook should implement a token bucket of
  capacity 1200 refilled at 20/s and not try to match the burst behaviour.
- Whether `/exchange` answers an IP-limit breach with the same response is UNVERIFIED (same nginx
  front end, so presumably yes).

### 13.2 Address-based limits (actions only)

[DOCS]; per user, sub-accounts counted separately. Applies to `/exchange` actions, never to info.

| Rule | Value |
| --- | --- |
| Allowance | 1 request per 1 USDC traded since inception, plus an initial buffer of **10,000** |
| Batches | a batch of `n` orders/cancels counts as **`n`** requests here (but as one for the IP limit) |
| When exhausted | one request every **10 seconds** |
| Cancels | separate, larger allowance: `min(limit + 100000, limit × 2)` — cancels still work when orders are throttled |
| Stale `expiresAfter` | costs 5× (`exchange.md` section 9) |
| Buying headroom | `reserveRequestWeight` action: 0.0005 USDC per request, paid from the perp balance [DOCS exchange endpoint]; `destination` pays for another existing user |
| Congestion | block space limited to the previous day's maker share; not relevant to a simulator |

Observable state — `{"type":"userRateLimit","user":…}` [LIVE]:

```json
{"cumVlm":"274398.81","nRequestsUsed":687,"nRequestsCap":284398,"nRequestsSurplus":0}
```

`nRequestsCap = 10000 + floor(cumVlm)`: `10000 + 274398 = 284398` ✓; an address with no volume shows
`"cumVlm":"0.0"`, `nRequestsCap: 10000`; a large vault shows `194132884469 = 10000 + 194132874469` ✓.
`cumVlm` is a string, the three counters are JSON numbers. `nRequestsUsed` can exceed
`nRequestsCap` (seen: `6988616` used against a cap of `10000`), i.e. the counter keeps counting
while throttled.

Response when exceeded — third-party capture only [CCXT], shape `status: "err"`, HTTP 200:

```json
{"status":"err","response":"Too many cumulative requests sent (37986 > 10436) for cumulative volume traded $437.92. Place taker orders to free up 1 request per USDC traded."}
```

UNVERIFIED against a primary source; note `10436 ≈ 10000 + 437.92` rounded down, consistent with
the cap formula.

Reserved requests (Shadowbook). `reserveRequestWeight` takes `weight × 0.0005` USDC from the
signer's cross perp balance (first dex) and credits `weight` requests to the signer or to
`destination`. The info docs define the counters as `nRequestsUsed = max(0, used − reserved)` and
`nRequestsSurplus = max(0, reserved − used)`; the limit compares `used − reserved` with the cap.
The action is counted but never throttled, since it is how a throttled address buys its way out
(`hyperliquid-python-sdk` issue 178 asks for exactly that). A balance that cannot pay, or
`weight: 0`, answers `Insufficient balance to reserve request weight.` (the node's text,
`exchange.md` 13.3); a `destination` that is no account answers Shadowbook's own
`Destination user 0x… does not exist.`

### 13.3 Open-order caps

Section 5: `1000 + floor(volume / 5M)`, max 5000; at ≥ 1000 open orders, reduce-only and trigger
orders are rejected.

### 13.4 WebSocket limits

[DOCS], per IP: 10 connections; 30 new connections per minute; 1000 subscriptions; 10 unique users
across user-specific subscriptions; 2000 messages sent per minute across all connections; 100
simultaneous in-flight `post` messages. Server behaviour on breach: see the ws spec; not tested here.

---

## 14. What a simulator must implement, in priority order

Target: LLM agents placing market and limit perp orders with leverage through an SDK, against the
mirrored mainnet book. Ordered by "an agent will notice within its first session if this is wrong".

**P0 — without these the numbers an agent reads are wrong**

1. **Tick / lot / $10 validation** with the exact strings of section 3. Agents generate bad prices
   constantly and recover by reading the error text.
2. **IOC and GTC limit matching against the mirrored L2 book**, walking levels, capped by the limit
   price; IOC remainder canceled; `iocCancelRejected` when nothing matches. This is the whole of
   "market orders" (2.2).
3. **Taker/maker fee on every fill** at the base tier (`0.00045` / `0.00015`), truncated to 6
   decimals, with `fee`, `feeToken: "USDC"`, `crossed` on fills (7.2, 7.5). Serve `userFees` with
   the base schedule.
4. **Position accounting**: `szi`, size-weighted `entryPx`, `closedPnl` on reducing fills, position
   flip handling, `dir` strings (12).
5. **`clearinghouseState` identities of section 12** recomputed from the mirrored **mark** price on
   every read: `positionValue`, `unrealizedPnl`, `marginUsed`, `accountValue`, `totalNtlPos`,
   `totalMarginUsed`, `crossMaintenanceMarginUsed`, `withdrawable`, `liquidationPx` (null when ≤ 0).
6. **Initial-margin check at placement** → `Insufficient margin to place order.`; cross mode;
   default leverage `min(20, maxLeverage)`; `updateLeverage` with the 1…`maxLeverage` bound (9.2).
7. **`reduceOnly`** rejection and `market_close` (2.4).

**P1 — needed for any session longer than an hour or any leveraged loss**

8. **Liquidation**: check each account on every mark update; cross first. Close the full position
   at the book as a market order when equity < maintenance margin; 20% + 30 s cooldown rule above
   100k notional; backstop (account zeroed) below 2/3. Emit the `liquidation` object on fills
   (11.3). Without this, agents learn that leverage is free.
9. **Hourly funding** at the top of each UTC hour using the **mainnet `fundingHistory` rate** for
   that hour and the mirrored **oracle** price; write `userFunding` rows and `cumFunding` (8.2–8.4).
   Mirror the rate rather than recomputing premium samples.
10. **Resting GTC orders** filled when the mirrored book trades through them; margin re-check at
    fill time (`marginCanceled`); `Alo` with the `bbo was …` rejection; self-trade = cancel the
    resting order (6). Queue position on a mirrored book is a modelling decision outside this spec.
11. **Maintenance margin via margin tables** from `meta` (10.2), including the implicit id < 50
    tables.

**P2 — correctness for bracket-using agents and well-behaved clients**

12. **Trigger orders** (`sl` / `tp`, market and limit) triggered on mark, `Invalid TP/SL price.`
    on already-triggered prices, and the `frontendOpenOrders` field conventions of 2.3.
13. **`normalTpsl` / `positionTpsl` grouping** with the child lifecycle of 2.5.
14. **Isolated margin** (`updateLeverage isCross:false`, `updateIsolatedMargin`), isolated
    liquidation, and `strictIsolated` assets defaulting to isolated.
15. **IP rate limit** with the exact `429` + `null` response (13.1) and `userRateLimit` served with
    `nRequestsCap = 10000 + floor(cumVlm)`. Enforcing the address-based limit is optional; a paper
    account's `cumVlm` grows with paper volume so honest agents never hit it.
16. **Price band** (80% from mark) and **max order value** (4.1, 4.2); mirror
    `perpsAtOpenInterestCap` and reject increases there (4.3).

**P3 — defer**

17. Fee tiers by volume, staking and referral discounts, maker rebates, builder fees (charge them
    if a `builder` is sent, since SDK examples do; otherwise accept and ignore).
18. Open-order cap of 1000/5000 (5).
19. Spot, HIP-3 dexes (fee scale, alternate premium formula, `noCross`), TWAP, trailing stops,
    unified / portfolio-margin account modes, ADL, hyperps. (Since built: spot, HIP-3 dexes,
    trailing stops, unified accounts.)

Three decisions the engine design should make early, because they change data structures:

- **Margin is recomputed, never stored.** `marginUsed` for cross positions floats with mark (10.1);
  only cash (`totalRawUsd`), `szi`, `entryPx`, leverage setting and isolated `rawUsd` are state.
- **Two price feeds per asset are required**: mark (margin, PnL, liquidation, triggers) and oracle
  (funding). They differed by 0.05% on BTC and 1.3% on INIT in the live snapshot.
- **Unified accounts** move the collateral into the spot balance and break the per-dex identities
  of section 12; their liquidation check is pooled (11.2a).

---

## 15. Open questions and UNVERIFIED items

Closing these needs a testnet capture with a funded throwaway key (same route as `exchange.md` 15).

1. Exact strings: zero/invalid size, 80% reference-price band (and which price is the reference),
   max order value, open-order cap, leverage change refused, cross↔isolated switch refused,
   non-reduce-only TP/SL in a grouping, address rate limit. Current values for these are [CCXT]
   or absent.
2. ~~Is the $10 minimum waived for reduce-only orders?~~ Settled (section 3). Which price does it
   use for limit orders?
3. Margin reserved by resting orders: formula and price basis (10.1).
4. ~~Is an oversized reduce-only order rejected or clipped (2.4)?~~ Clipped (testnet probe P1).
5. Does the server use the request's `p` for `isMarket: true` triggers, or its own 10% bound (2.3)?
6. Is the opening fee of an isolated position taken from the isolated margin (11.4)?
7. Answered 2026-12-16 from mainnet fills (11.3): every position at once by asset id,
   `"backstop"`, `"Liquidated Cross Long"` style `dir` for backstops only. Still open: the exact
   split of a multi-position backstop's price shift.
8. Answered 2026-12-16 (12, 11.3): flips read `"Long > Short"` / `"Short > Long"`.
9. IP limiter: real bucket size and whether `userRole` really weighs 60 (13.1); `/exchange`
   response under an IP-limit breach.
10. Funding cap: the docs say 0.5%/hour; never observed binding, so whether it clamps `F_hour`
    exactly as written in 8.1 is untested.
11. Fee rounding: truncation vs binary-float artefact (7.2).

## Appendix: settled by third-party testnet probes (2026-11-21)

The tickwright project (github.com/MarcosACH/tickwright, `docs/research/`) published testnet
captures and mainnet fill analyses. What Shadowbook adopted from them:

| Rule | Evidence | Shadowbook |
|---|---|---|
| Oversized reduce-only order is shrunk, `origSz` keeps the request | probe P1 | `OversizedReduceOnly::Clip` is the default |
| $10 minimum spares only whole-position closes | probes P7, P9 | `check_dynamic` |
| ` asset=<id>` suffix on five per-order errors and the cancel error | probes P3, P4, P6, P7 | `RejectReason::has_asset_suffix` |
| An action with more than 200 orders or cancels is refused whole, costs no rate limit: `Signed action over weight limit of 200.` | probes P4, P8 | `policy::MAX_ACTION_WEIGHT` |
| `reduceOnlyCanceled` is not sent as `nonUserCancel` | probe P2b | `policy::non_user_cancel` |
| Displayed `entryPx` is truncated to `6 − szDecimals` decimals | 108 of 108 live positions | `PositionView.entry_px` |
| `closedPnl = side × (px − displayed entryPx) × closed` | 6,308 of 6,382 live closing fills | `rules::apply_fill` |
| Cost basis after a partial close is truncated to micro-USDC | 6 of 6 live positions | `rules::apply_fill` |
| `withdrawable = accountValue − max(initial margin incl. resting orders, 10% of notional)` | measured, no raw capture in the note | `Totals::cross_transferable` |
