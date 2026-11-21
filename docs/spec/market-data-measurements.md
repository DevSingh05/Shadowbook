# Market data measurements

Status: measured 2026-11-20 from the recordings in `fixtures/ws/` (see its README): two runs of ~190 s on mainnet, coins `BTC`, `ETH`, `ENA`, `xyz:XYZ100`. Every number below is printed by `.research/ws/measure.py fixtures/ws` (standard library only; gitignored scratch, should be promoted into the repo if these numbers are to be regression-checked). Unless a file is named, figures come from the `*.all.jsonl` files, where all channels share one connection.

Limits of this sample: six minutes, one evening, four coins. Percentages are indicative, not stable constants. `ENA` had only 24 streamed trades. Lag figures include an unknown local clock offset. Statements not backed by the recordings are marked **UNVERIFIED**.

## 1. Summary for the designer

1. The default `l2Book` subscription pushed a 20-level snapshot only every **~12.3 s**. It is useless for fill simulation. The docs' "every 0.5 s" describes `l2Book` with the undocumented `fast:true` flag (5 levels per side) and the `l2` diff channel (20 levels per side, ~0.54 s).
2. `bbo` is the only per-block book signal (median 80 ms between frames on BTC), and only for the best level.
3. `trades` is per block and per resting order: each row is one maker order being hit, with both wallet addresses.
4. At the best level, 44-75 % of traded (block, price) groups reconcile exactly against `bbo`. One level down, resolution drops to 0.54 s windows and 26-59 % reconcile exactly.
5. **Trades explain under 5 % of the size that leaves the visible book** (0.1-0.7 % on BTC/ETH). Almost all queue shrinkage is cancels and re-quotes, and public data does not say where in the queue a cancel sat. This, not trade matching, is what bounds queue-position accuracy.
6. No public channel lists the orders at a level. Individual orders are visible only per wallet (`orderUpdates`, `openOrders`, `orderStatus`, readable for any address without auth).

## 2. Book channels: cadence, depth, size

Gap between consecutive frames, by exchange timestamp (`time` / `t`), ms. p10 / p50 / p90.

| Channel | BTC | ETH | ENA | xyz:XYZ100 | Levels per side | Frame bytes p50 | Type |
|---|---|---|---|---|---|---|---|
| `l2Book` (default) | 12001 / 12414 / 12524 | same | same | same | 20 | ~1600 | full snapshot |
| `l2Book` `fast:true` | 516 / 541 / 567 | same | same | same | 5 | ~470 | full snapshot |
| `l2` | 516 / 541 / 567 | 516 / 541 / 569 | 517 / 543 / 580 | 518 / 544 / 636 | 20 | 444 / 472 / 252 / 180 | snapshot once, then diffs |
| `bbo` | 63 / 83 / 200 | 62 / 84 / 201 | 65 / 139 / 749 | 67 / 200 / 877 | 1 | ~140 | on change, per block |

- All three snapshot/diff channels tick on the same blocks for every coin (identical timestamps across BTC, ETH, ENA, XYZ100): a global ~0.54 s tick and a global ~12.3 s tick, not per-coin timers. Both runs, 7 minutes apart, show the same 12.3 s figure.
- `l2Book` frames are sent on every tick even if nothing changed. `l2` sends no frame on a tick with no change (ENA: 341 diffs over 350 ticks; XYZ100: 308 over 351; longest silence 3.2 s).
- `l2` diffs replayed onto the snapshot reproduce every `l2Book` frame with the same timestamp exactly: 350/350 fast and 17/17 default frames on BTC and ETH, 341/341 and 17/17 on ENA, 308/308 and 11/11 on XYZ100.
- The reconstructed `l2` book always has exactly 20 levels per side. On BTC that is a $20 band at a $1 tick, about 3.4 bp from the touch. Nothing deeper is visible on any channel at full precision; `nSigFigs` aggregation widens the band but merges prices.
- A diff changes 31 levels at the median on BTC and ETH (of 40 visible), 11 on ENA, 4 on XYZ100. The book between two frames is mostly different, so 0.54 s is coarse relative to the rate of change.
- `l2` diffs carry price and size only. The per-level order count `n` exists in `l2Book`, in `bbo`, and in the first `l2` snapshot.

### Block clock

Distinct exchange timestamps seen on any channel for one coin give a lower bound on block frequency:

| Coin | Distinct timestamps in 190 s | Gap p10 / p50 / p90 / min (ms) |
|---|---|---|
| BTC | 1801 | 61 / 79 / 190 / 45 |
| ETH | 1785 | 60 / 79 / 197 / 44 |

So blocks arrive roughly every 60-80 ms when busy. Between two `l2` frames there are 5 `bbo` frames at the median on BTC (max 9). Only 236 of 350 BTC `l2` timestamps coincide with a `bbo` frame; the rest are blocks where the touch did not change.

## 3. Lag: exchange timestamp to local receipt

`recv_ms - time`, ms, streamed frames only.

| Channel | BTC p50 / p90 / p99 | ETH | ENA | xyz:XYZ100 |
|---|---|---|---|---|
| `bbo` | 315 / 407 / 626 | 322 / 414 / 629 | 337 / 438 / 684 | 293 / 362 / 573 |
| `trades` | 336 / 439 / 768 | 327 / 408 / 689 | 337 / 389 / 417 | 298 / 362 / 502 |
| `l2`, `l2Book` fast | 345 / 435 / 631 | 354 / 442 / 698 | 374 / 464 / 729 | 317 / 381 / 499 |
| `l2Book` default | 446 / 562 / 695 | 462 / 575 / 621 | 474 / 729 / 830 | 356 / 493 / 573 |

- The first run (three subscriptions per connection instead of five) was about 30 ms lower: `bbo` BTC 282 / 342 / 497.
- Application ping to pong took 150-180 ms round trip from the capture machine, so roughly 80 ms of the lag is network and the remaining ~220-260 ms is between block timestamp and API server emission. The split is an estimate; the local clock was not synchronised to a reference.
- `trades` and `bbo` frames for the same block arrive in the same instant (difference p90 0.1 ms), `bbo` first in every case observed (371/371 on BTC).
- Minimum observed lag on any channel: 227 ms. A paper exchange fed by this stream always sees the market at least a quarter of a second late.

## 4. Trades

| Property | Observation |
|---|---|
| Frame content | All trades of one coin in one block. No frame mixed two timestamps and no two consecutive frames shared one (0 of 1300+ frames). |
| Trades per frame | p50 1, p90 3-4, max 51 (BTC). |
| Snapshot on subscribe | 30 most recent trades, oldest first (covering 8 s on BTC, 74 s on ENA). No streamed trade duplicated a snapshot trade. |
| Ordering | `time` non-decreasing across the stream. Within one taker order the fills are in execution order: prices monotone away from the touch in 110/110 multi-fill groups on BTC, 51/51 ETH, 35/35 XYZ100. |
| `side` | Taker side. `B` 376 / `A` 404 on BTC. |
| `tid` | Number, max 50 bits, unique within every recording. Docs: hash of `(buyer_oid, seller_oid)`; globally unique key is `(time, coin, tid)`. The oids cannot be recovered from it. |
| `hash` | Transaction hash of the taker action. One hash covers 1-27 fills; all fills of a hash share one `time` (94/94 on BTC). 14-17 % of BTC trades, 12-16 % of ETH and 11-15 % of XYZ100 have the all-zero hash, which the docs assign to TWAP slices. |
| `users` | `[buyer, seller]`. With `side` this gives taker and maker wallet for every fill. No self-trades seen. |

### What `users`, `hash` and `tid` give us

- **One row per resting order hit.** In block/price groups that reconcile exactly against `bbo` and where the level survives, the level's order count `n` dropped by exactly `fills - 1` in 143/164 groups on BTC.all, 176/196 on BTC, 79/93 and 109/109 on ETH, 105/106 and 34/38 on XYZ100, 19/19 on ENA. That is the signature of FIFO consumption: every fill but the last removes one whole order, the last order is left partly filled. So the trade stream reveals the sizes of the orders at the front of the queue as they are consumed, in order.
- **Taker grouping.** Fills sharing a non-zero `hash` are one aggressive order: single taker in 92/94 multi-fill hashes on BTC and in every one on the other coins and runs, always a single `time`. Summing by hash gives true aggressor order sizes. (The two BTC exceptions were not investigated.)
- **Maker identity.** 140 distinct maker wallets filled on BTC in 190 s (top five: 25 % of fills), 81 on ETH (42 %), 30 on XYZ100 (52 %), 7 on ENA (92 %). On thin books a handful of wallets are the queue.
- **A path to individual orders.** Any maker address taken from `users` can be passed to `orderUpdates` / `openOrders` (WebSocket) or `frontendOpenOrders` / `orderStatus` / `userFills` (`/info`) without auth. Those return that wallet's orders with `oid`, price, remaining size and placement `timestamp`. Verified live for an active BTC maker.
- **Dedup and replay.** `(time, coin, tid)` is a stable key for reconnect backfill from the trades snapshot or `recentTrades`.
- **Observation, UNVERIFIED meaning:** hex characters 22-31 of a non-zero `hash` are a counter that increases with block time (`...04493d5347...`, `...04493d534f...`, `...04493d5351...` for three consecutive BTC trade blocks). If it is the block height it gives exact block boundaries; nothing in the design should depend on it.

## 5. Reconciling trades against book size

### 5.1 Best level, per block (`bbo`)

For each (block time, taker side, price) group of trades: compare the opposite-side best level in the last `bbo` frame before the block with the `bbo` frame at the block. Share of groups (share of traded volume in brackets).

| Outcome | BTC.all | ETH.all | ENA.all | XYZ100.all | BTC (run 1) | ETH (run 1) |
|---|---|---|---|---|---|---|
| Groups | 484 | 224 | 23 | 169 | 356 | 191 |
| Same best price, `after == before - traded` (exact) | 33.9 % (37.0) | 41.5 % (26.8) | 43.5 % (21.2) | 62.7 % (22.7) | 55.1 % (21.2) | 57.1 % (24.5) |
| Level gone, `traded >= displayed` (exact, level emptied) | 9.9 % (12.7) | 17.0 % (45.0) | 26.1 % (13.6) | 11.8 % (39.4) | 6.2 % (38.5) | 7.3 % (28.6) |
| Same best price, `after > expected` (adds in the same block) | 25.8 % (21.6) | 17.9 % (15.3) | 0 | 3.0 % (0.5) | 20.2 % (9.1) | 18.8 % (15.9) |
| Same best price, `after < expected` (cancels in the same block) | 10.3 % (13.5) | 8.9 % (9.0) | 0 | 3.6 % (1.9) | 8.1 % (16.1) | 11.5 % (1.5) |
| Trade price was not the previous best (book moved, or deeper level of a sweep) | 16.7 % (12.6) | 9.8 % (3.5) | 30.4 % (65.3) | 14.2 % (34.4) | 8.7 % (15.0) | 3.7 % (29.4) |
| Level gone, `traded < displayed` (rest cancelled) | 0.4 % | 2.2 % | 0 | 1.8 % | 0.6 % | 0 |
| No `bbo` frame at the trade's block | 2.9 % | 2.7 % | 0 | 3.0 % | 1.1 % | 1.6 % |
| **Fully determined (rows 1+2)** | **43.8 %** | **58.5 %** | **69.6 %** | **74.5 %** | **61.3 %** | **64.4 %** |

Reading: at the touch, a trade can be matched to the size change exactly about half the time on BTC/ETH and about three quarters of the time on a quieter HIP-3 market. In another 25-35 % the same block also contained adds or cancels at that price, so only the net is known. The "not previous best" row is mostly the second and later price levels of a sweep, which `bbo` cannot see.

### 5.2 Any visible level, per ~0.54 s window (`l2`)

For each (window between two `l2` frames, taker side, price) group: compare the level's size in the two frames.

| Outcome | BTC.all | BTC.l2diff | ETH.all | ENA.all | XYZ100.all |
|---|---|---|---|---|---|
| Groups | 402 | 299 | 194 | 21 | 160 |
| Exact: decrease == traded | 25.9 % | 34.8 % | 29.4 % | 38.1 % | 59.4 % |
| Decrease > traded (cancels too) | 29.9 % | 27.8 % | 32.5 % | 9.5 % | 16.9 % |
| Size increased despite trades | 29.6 % | 27.4 % | 27.8 % | 9.5 % | 12.5 % |
| 0 <= decrease < traded (adds too) | 5.5 % | 6.4 % | 2.6 % | 4.8 % | 6.9 % |
| Price absent from the previous frame (level created and hit inside the window) | 9.2 % | 3.7 % | 7.7 % | 38.1 % | 4.4 % |

71-85 % of traded groups were at rank 0 of the previous frame, so `bbo` already covers most trading. For levels behind the touch, `l2` is the only source and it is exact for roughly a quarter to a third of windows on liquid books.

### 5.3 How much of the queue movement do trades explain at all

For every price inside the visible range of two consecutive `l2` frames whose size fell, the fall was compared with the trades at that price in the window.

| | BTC.all | BTC.l2diff | ETH.all | ENA.all | XYZ100.all |
|---|---|---|---|---|---|
| Size-decrease events | 4888 | 3260 | 4778 | 3092 | 951 |
| Events with any trade at that price | 5.0 % | 6.3 % | 2.6 % | 0.4 % | 13.9 % |
| Decrease volume explained by trades, all visible levels | 0.5 % | 0.7 % | 0.1 % | 0.0 % | 4.7 % |
| Decrease volume explained by trades, best level only | 4.3 % | 5.8 % | 1.2 % | 0.3 % | 19.3 % |

This is the dominant fact for queue modelling. More than 95 % of displayed size that disappears from a BTC or ETH level is cancelled or re-priced, not traded, even at the touch. These are net figures per 0.54 s window; gross cancel volume is higher still, because an add and a cancel inside one window cancel out.

## 6. Does any public channel expose individual orders?

| Source | Granularity | Verdict |
|---|---|---|
| `l2Book`, `l2`, `bbo` (WS), `l2Book` (`/info`) | Price level: total size, order count `n` | Aggregated. No order ids, no per-order sizes, no ordering. |
| `trades` (WS), `recentTrades` (`/info`) | One row per (taker order, maker order) match, with both wallets | Reveals each resting order at the moment it is hit, never before. |
| `orderUpdates`, `openOrders` (WS); `openOrders`, `frontendOpenOrders`, `orderStatus`, `historicalOrders`, `userFills` (`/info`) | Individual orders with `oid`, price, remaining size, placement `timestamp` | Public for **any address**, but per wallet. Enumerating a level would need every wallet resting there. Documented cap: 10 distinct users over WebSocket (not enforced at 13 when tested), REST weight 20 per `frontendOpenOrders` call out of 1200/min. |
| Node output files plus `order_book_server` | Full order-level book | Requires running a non-validating node (docs, "Optimizing latency": "faster and more granular data than the API"). Not on the public API. **UNVERIFIED** here. |

There is no L3/L4 feed on `api.hyperliquid.xyz`. The best public approximation is: aggregated levels, plus exact FIFO consumption seen through `trades`, plus optional per-wallet order tracking for the few makers that dominate a book.

## 7. What a queue-position estimator can and cannot know

Matching is price-time priority (docs, HyperCore order book). For a paper order resting at price P with unknown true position:

**Known exactly**

- Total size and order count at P at each `l2` tick (~0.54 s), and per block while P is the best price.
- Every trade at P: size, block time, taker and maker wallets, and that it consumed the front of the queue.
- That the size ahead of us can never exceed the level's displayed size at any later sample. Every time the level shrinks below our assumed queue-ahead, the estimate is corrected for free.
- When the level empties or price trades through P, an order resting there would have been filled in full.

**Known approximately**

- Size ahead at the moment of placement: the displayed size, sampled up to 0.54 s (touch: one block) before the modelled arrival and seen ~0.3 s late.
- Net adds and cancels at P per window, after subtracting trades.

**Not knowable from public data**

- Whether a cancel was ahead of us or behind us. This is over 95 % of all queue movement (section 5.3).
- Adds and cancels that offset each other inside one sample window.
- The order of events inside a block (a new order placed and hit in the same block, cancel-then-trade versus trade-then-cancel).
- Anything about a price outside the 20 visible levels.
- Whether an existing order was modified in place (keeping or losing priority) or cancelled and re-added.
- How the real market would have reacted to our order being there. Paper fills reuse liquidity that real makers also received.

## 8. Recommended estimator

### 8.1 Inputs

| Purpose | Channel | Why |
|---|---|---|
| Depth (20 levels) | `l2` | Only 20-level source faster than 12 s. Apply diffs; resubscribe to resync. |
| Touch, per block | `bbo` | 5x finer than `l2` at the level where most fills happen; carries `n`. |
| Executions | `trades` | Exact FIFO consumption, per block. |
| Do not use | default `l2Book` | 12 s cadence. Serve it to clients (they expect the channel), but drive the engine from `l2`. |

Process frames in exchange-time order, not arrival order: for a block time T, apply `trades` at T first, then `bbo` at T, then any `l2` frame at T. `bbo` and `l2` describe the state **after** the block.

### 8.2 State per resting paper order

| Field | Meaning |
|---|---|
| `ahead` | Point estimate of size ahead of us at P. `None` while P has never been inside the visible range. |
| `ahead_lo`, `ahead_hi` | Optimistic and pessimistic bounds, updated with the same rules but `cancel_share` = 1 and 0. |
| `level_sz` | Last displayed size at P (from `bbo` if P is the touch, else `l2`). |
| `source` | Which rule last moved `ahead` (`placement`, `trade`, `cancel_model`, `clamp`, `level_emptied`, `trade_through`). Recorded on every fill, per ARCHITECTURE principle 4. |

### 8.3 Rules

1. **Placement** at modelled arrival block time T0. `ahead = level_sz` at P from the last book state with time <= T0 (0 if the level does not exist: we are first). If P is outside the visible 20 levels, `ahead = None`; when P first appears in an `l2` frame set `ahead = ahead_hi = displayed size`, `ahead_lo = 0`.
2. **Trades in a block.** Let `V_at` be the volume traded at P against our side and `V_through` the volume traded at prices strictly worse for the taker than P. `fill = min(remaining, max(0, V_at - ahead) + V_through)`, then `ahead = max(0, ahead - V_at)`. Volume through the price proves the level was consumed, so it fills the paper order regardless of the queue estimate; only volume at the price must first clear the queue. Emit one paper fill per real trade row that overflows, so paper fills inherit real block times and realistic slice sizes. Maker fee, `crossed:false`.
3. **Unexplained size change.** For each new sample of P: `d = level_sz_prev - V_at_since_prev - level_sz_new`.
   - `d > 0` (net cancels): `ahead -= d * cancel_share * (ahead / (level_sz_prev - V_at_since_prev))`. With `cancel_share = 1` this is the proportional model (cancels spread evenly over the queue). Default `cancel_share = 0.5`, configurable, to be replaced by a calibrated value.
   - `d < 0` (net adds): joined behind us, `ahead` unchanged.
4. **Clamp**, after every sample: `ahead = min(ahead, level_sz_new)`, same for both bounds. Exact information, always applied.
5. **Level emptied** (P inside the visible range and absent, or the best price on our side has moved past P): `ahead = 0`. Any later trade at P fills us first.
6. **Level leaves the visible range**: freeze `ahead`; widen `ahead_hi` to "unknown" until it returns, then clamp.
7. **Feed gap or resync**: backfill trades by `(time, coin, tid)` from the trades snapshot, apply rule 2, take the new snapshot as a sample for rules 3-4, and mark fills in the gap as `source = resync`.

### 8.4 Calibration without trading

Because any wallet's orders and fills are public, ground truth is free: pick maker wallets from `trades.users`, subscribe to their `orderUpdates` (placement time, price, size, `oid`) and `userFills`, run the estimator on each of their resting orders as if it were a paper order placed at that `timestamp`, and compare predicted fill times and sizes with their real fills. This tunes `cancel_share` per coin and publishes the error the architecture promises. Note the selection bias: wallets found through `trades` are wallets that got filled.

### 8.5 Expected failure modes

| # | Failure | Direction of error | Mitigation |
|---|---|---|---|
| 1 | Cancel attribution (rule 3) is a guess covering >95 % of queue movement. Real cancels cluster among recent, back-of-queue orders from re-quoting makers, so the proportional model probably moves us forward too fast. | Fills too early / too often | Lower `cancel_share`; report `ahead_lo`/`ahead_hi`; calibrate (8.4). |
| 2 | Adds and cancels netting inside a 0.54 s window are invisible (27-30 % of traded BTC windows show the level growing). | `ahead` too high (pessimistic) away from the touch | Use `bbo` whenever P is the touch; accept the bias elsewhere. |
| 3 | Placement snapshot is stale by up to one `l2` tick plus modelled latency. On BTC 31 of 40 levels change per tick. | Either | Use `bbo` at the touch; set `ahead_hi` from the max of the samples around T0. |
| 4 | No market impact. The paper order takes fills that real makers also took; a large paper order would have changed taker behaviour and other makers' quotes. | Fills too generous, grows with order size | Flag orders above a share of level size or of recent traded volume (already in ARCHITECTURE). |
| 5 | Sweeps: 10-17 % of BTC trade groups print at a price that was not the previous best. Levels behind the touch are sampled only at 0.54 s, so `ahead` there may be stale when the sweep reaches P. | Either | Rule 2 uses `V_through`, which is exact regardless of `ahead`; only the partial fill at P itself is uncertain. |
| 6 | Price outside the 20 visible levels (BTC: beyond ~3.4 bp). | Unknown until the level scrolls in; rule 1 then assumes everything visible is ahead | Document as pessimistic; widen bounds. |
| 7 | Intra-block order is unknown: an order placed and hit in the same block looks like a trade with no prior size. | Small | Process trades before the post-block book (8.1). |
| 8 | Feed lag ~0.3 s (section 3). To place a paper order "at the block it would have landed in", the engine must wait until the feed reaches that block time: paper responses arrive later than mainnet's by about the feed lag, or the engine decides on a book that is one lag old. | Latency fidelity | Choose explicitly; see open questions. |
| 9 | Several paper orders at one price, or the same account's paper orders against each other. | Internal | Keep paper-order time priority among themselves; each tracks `ahead` against the real queue independently. |
| 10 | TWAP slices (zero hash) and liquidations are ordinary takers in the feed. | None | Treat identically. |
| 11 | 12 s default `l2Book`, if ever used as engine input. | Severe | Do not use. |

### 8.6 What accuracy to expect

Not measured: there is no ground truth in these recordings. The structure of the data implies:

- At the touch on a liquid book, fill **occurrence** within a few seconds should be reliable, because trades are exact and levels turn over fast (the clamp in rule 4 fires constantly).
- Fill **timing** for an order that joins a long queue is dominated by `cancel_share` and can be wrong by the full lifetime of the level.
- Two levels or more behind the touch, expect systematic pessimism (failure 2) until the price becomes the touch.
- Thin books (ENA, HIP-3) reconcile better per event (75 % exact at the touch) but have few events, and one or two wallets are the whole queue; per-wallet order tracking (section 6) could make those nearly exact.

## 9. Open questions

1. Is the ~12 s default `l2Book` cadence permanent? If it reverts to 0.5 s, nothing here breaks, since `l2` is used regardless.
2. Does the 10-unique-user WebSocket limit get enforced under some condition? It decides whether per-wallet maker tracking and the calibration harness can run on one IP.
3. Should paper order responses be delayed by the feed lag (faithful book, slow reply) or answered on the stale book (fast reply, slightly wrong queue)? See failure 8.
4. What `cancel_share` does calibration give per coin, and is one scalar enough or does it need to depend on queue position or level age?
5. Are the two multi-taker hashes on BTC a batched action type that needs special handling?
6. Does modifying an order keep queue priority on Hyperliquid? Not answerable from public data; needs the docs or a node.
