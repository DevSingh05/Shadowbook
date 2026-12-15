# Queue model accuracy

## December holdout

On 2026-12-12 we recorded BTC, ETH and SOL concurrently twice, starting
at 17:45:18 and 17:49:18 UTC. Each run lasted four minutes, including
30 seconds to rank makers. We followed three per coin, reselecting on each
run. No feed gaps were reported. This tests another time window. The same
wallet may appear in both windows.

These are **wrong fill/no-fill predictions** over each order's lifetime.
The baseline always predicts no fill, so its error count equals the number
of actual filled orders. Default uses BTC 0.8, ETH 0 and SOL 0.5 cancel
shares. Priority applies the 400 ms jump to every order with BBO history.
The public data does not identify the actual fee-paying orders.

| Held out | Orders | Never fills | Default | Priority | Priority errors at/inside touch | Priority errors behind touch |
|---|---:|---:|---:|---:|---:|---:|
| BTC | 73 | 7 | 17 | 28 | 28/68 | 0/5 |
| ETH | 138 | 6 | 24 | 31 | 31/136 | 0/2 |
| SOL | 13 | 4 | 0 | 0 | 0/13 | no orders |

All errors were at or inside the touch. With priority on, all were false
fills. On ETH the model put too many orders at the front even with the
cancel share at zero. The first ETH study below also lost to the baseline
(5.39% vs 4.3% error). The short SOL result is too small to generalize.

With priority on and churn fixed at zero, we fit the cancel share separately
for each coin and distance on the first run. We minimized errors on the
0.0–1.0 grid in 0.1 steps, preferring the default in a tie. Only BTC at
the touch changed, from 0.8 to 1.0. Training errors fell from 29 to 28
on 93 touch orders. The held-out count stayed at 28. We kept all defaults.

To repeat the experiment, run `sb-calibrate record --coin BTC --out BTC.jsonl
--duration-secs 240 --warmup-secs 30 --max-users 3` alongside ETH and SOL
in two successive windows. For each window run `sb-calibrate evaluate
BTC.jsonl ETH.jsonl SOL.jsonl --json base.json` and repeat with
`SB_PRIORITY_JUMP=1 SB_JUMP_BBO=1` and a different output file. Sum
`false_fills` and `missed_fills` in the `all`, `touch` and `behind` grids.

## Order-level data

The public feed shows the total size at each price, so the queue in front of a paper order is
an estimate. A Hyperliquid node's [`order_book_server`](https://github.com/hyperliquid-dex/order_book_server)
publishes every resting order instead (`l4Book`). With `--order-level-url ws://<node>` the feed
subscribes to that and the engine **counts** the orders ahead of each paper order: at placement
it takes every real order at its price, then drops each one that is cancelled or filled and
shrinks each partial fill. Book and top-of-book changes no longer move the queue. A trade at
the price fills the paper order only past what is still ahead, as before. A feed gap drops the
counted queues back to the estimate. Hyperliquid runs a block's cancels before any action that
sends a GTC or IOC order ([docs](https://hyperliquid.gitbook.io/hyperliquid-docs/hypercore/order-book)),
so the feed passes a block's cancels to the engine before its trades.

### Measured on twenty minutes of BTC (issue #48)

Running a node was not needed for the measurement. The public dataset *An Open Book* (Albers,
Cucuringu, Howison, Shestopaloff; [doi:10.5281/zenodo.18184441](https://doi.org/10.5281/zenodo.18184441),
CC BY 4.0) holds a Hyperliquid node's raw book diffs and order statuses for December 2025.
`tools/l4/convert_open_book.py` turns one hour of it into the frames `order_book_server` sends.
`sb-calibrate evaluate-l4` then places a paper twin beside every real order at the moment the
real order joined. It runs the estimator (which sees only what the public feed shows) and the
counted queue side by side, and scores both against what happened to the real order.

Capture: BTC, 2025-12-01 00:40-01:00 UTC, 1,527,767 order changes. 47,683 orders were scored.
Left out: 553,190 that lived under 1 s (mostly quotes cancelled at once), 147,327 placed outside
the 20 visible levels, and 3,729 still open at the end. 16,561 changes (1.1 %) named orders that
were resting before the capture began; the converter could not place those in a queue.

| Orders | Model | Really filled | Predicted | False fills | Missed fills | Wrong |
|---|---|---|---|---|---|---|
| All 47,683 | Always "no fill" | 8.5 % | 0 % | 0 | 4,034 | 8.5 % |
| | Estimator | | 8.1 % | 29 | 208 | 0.5 % |
| | Counted queue | | 8.3 % | 0 | 67 | 0.1 % |
| At the touch, 10,811 | Always "no fill" | 5.6 % | 0 % | 0 | 601 | 5.6 % |
| | Estimator | | 4.2 % | 12 | 163 | 1.6 % |
| | Counted queue | | 5.0 % | 0 | 62 | 0.6 % |
| Behind the touch, 36,872 | Always "no fill" | 9.3 % | 0 % | 0 | 3,433 | 9.3 % |
| | Estimator | | 9.2 % | 17 | 45 | 0.2 % |
| | Counted queue | | 9.3 % | 0 | 5 | 0.0 % |

Read it honestly:

- **Counting removes most of the estimator's error at the touch** (175 wrong to 62), which is
  where the estimate is weakest: it cannot see orders being cancelled and replaced at the same
  size.
- **The counted queue is checked against the same data it reads.** Its remaining 67 misses are
  places where the data disagrees with itself. In 30 of them the real order filled while
  already at the front of its queue; it had shrunk earlier through changes with no fill status,
  which the dataset does not explain. The rest filled with orders ahead of it that left in the
  same block. This test shows that the engine counts correctly and how far the estimate is from
  the count. It does not show how a node's live feed behaves, which has not been run.
- **This population is not the one in the studies above.** Here every order living at least
  1 s is scored, from every wallet; above, only the orders of a few market makers. That is why
  the estimator's error here (0.5 %) is lower than above (1.4 % for slower BTC makers).
- **Priority fees.** None of these orders carries `insertBefore`, the mark a fee-paying ALO
  order would leave, so the dataset cannot test queue jumping. The engine already skips its
  fee-jump heuristic for counted queues, since the real orders ahead are known.
- **Other coins and a second window** (same hour, same day; 2025-12-01). Wrong fill/no-fill
  calls, estimator → counted queue:

  | Capture | Orders | All | At the touch | Always "no fill" |
  |---|---|---|---|---|
  | BTC 00:40-01:00 | 47,683 | 237 → 67 | 175 → 62 | 4,034 |
  | BTC 00:20-00:40 | 44,659 | 256 → 124 | 188 → 123 | 4,244 |
  | ETH 00:40-01:00 | 93,148 | 165 → 30 | 99 → 27 | 2,182 |
  | SOL 00:40-01:00 | 70,084 | 190 → 43 | 85 → 34 | 1,120 |

  The 00:20 window starts after a shorter warm-up, so more changes name orders the snapshot
  lacked (23,844 against 16,561), which shows up as more counted-queue misses.
- **The node data does not retune the estimator.** `evaluate-l4 --sweep` runs the estimator
  over the whole `cancel_share` x `churn_share` grid. On these four captures `cancel_share` 1.0
  with `churn_share` 0.4 beats the shipped defaults on every one (848 → 738 errors). On the six
  market-maker recordings above it loses (5,893 → 6,321), most on the slower makers that look
  most like a bot resting orders (274 → 462). Queues differ by who is in them, and the
  defaults stay tuned on makers.
- **One day, one hour.** No other day or month was run.

To reproduce (about 250 MB of downloads: Zenodo serves byte ranges, so one file is read out of
the 50 GB diffs archive, and `tar -q` stops reading the 19 GB orders archive after its first
file):

```sh
mkdir -p .research/l4 && cd .research/l4
Z=https://zenodo.org/api/records/18184441/files
curl -L -r 463969792-642681282 $Z/book_diffs_202512.tar/content -o ex0.gz   # 20251201/ex0.gz
curl -L $Z/btc_orders_202512.tar.xz/content | xz -dc | tar -xqf - 20251201/btc_00.data.gz
cd ../..
python3 tools/l4/convert_open_book.py --diffs .research/l4/ex0.gz \
  --statuses .research/l4/20251201/btc_00.data.gz --coin BTC --start-min 40 --minutes 20 \
  --out .research/l4/BTC-0040-20m.l4.jsonl.gz
cargo run --release -p sb-calibrate -- evaluate-l4 .research/l4/BTC-0040-20m.l4.jsonl.gz --max-orders 0
```

The repository bundles one minute of the same capture (`fixtures/l4/BTC.l4.jsonl.gz`, 00:40-00:41)
for tests; `shadowbook serve --replay fixtures/l4/BTC.l4.jsonl.gz` runs a paper exchange on it.

## November study

First measurement on 2026-11-21 (issue #28), re-run the same day after the order-count churn rule (issue #39). Two 31-minute recordings, one coin each.

## Hidden churn (issue #39)

**What changed in the engine.** Rule 3b: every `bbo` and `l2` sample now carries the level's order count `n`. Between two samples of a price with counts `n0` and `n1`, mean order size `avg = prev / n0` and net shrinkage `d` (rule 3), the engine estimates the size cancelled as

`cancelled = max(0, d, (n0 − n1) × avg, (n1 − n0) × avg + d)`

Orders leaving while the size holds, or orders joining while the size does not grow, can only mean that orders were cancelled and replaced inside one sample. The part beyond `d` is the hidden turnover. It is spread over the queue in proportion to the size ahead, like rule 3:

- the point estimate takes it at a new per-coin `churn_share`,
- the optimistic bound `ahead_lo` takes all of it (it already assumed every cancel was ahead),
- the pessimistic bound `ahead_hi` takes none of it.

A cancel and re-add of the same number of orders is still invisible, so the turnover is a lower estimate. Fills moved by the rule carry `source: Churn`.

**Per-coin settings.** `EngineConfig::queue` maps a coin to `QueueParams { cancel_share, churn_share }`. A coin without an entry uses the global `cancel_share` (0.5) with `churn_share` 0. The shipped defaults are **BTC `cancel_share` 0.8, ETH 0.0, `churn_share` 0 for both**. Snapshots written before this change load with an empty map, so they keep the behaviour they were written with.

**Evaluation.** `evaluate` now sweeps the 11 x 11 grid of `cancel_share` x `churn_share` (0.0 to 1.0 in steps of 0.1). The twin is fed the order count the same way as the size: the real order's own order is taken out of `n` while it rests.

### Before / after, all orders

"Before" is the engine as of issue #28; "after" is this change. Same recordings, same scoring.

| Coin | Engine | cancel_share | churn_share | Error | False / missed fills | TTF p90 abs s | Cov (before lo / after hi) |
|---|---|---|---|---|---|---|---|
| BTC | before, old default | 0.5 | - | 0.1004 | 156 / 544 | 7.57 | 0.892 (586 / 166) |
| BTC | before, best | 0.8 | - | 0.0999 | 160 / 537 | 7.25 | 0.892 (586 / 166) |
| BTC | **after, new default** | **0.8** | **0** | **0.0999** | 160 / 537 | 7.25 | **0.937 (274 / 166)** |
| BTC | after, best of grid | 0.7 | 0.2 | 0.0991 | 186 / 505 | 6.40 | 0.937 (274 / 166) |
| ETH | before, old default | 0.5 | - | 0.0545 | 292 / 274 | 12.92 | 0.946 (272 / 287) |
| ETH | before, best | 0.0 | - | 0.0539 | 277 / 282 | 14.29 | 0.946 (272 / 287) |
| ETH | **after, new default** | **0.0** | **0** | **0.0539** | 277 / 282 | 14.29 | **0.964 (89 / 287)** |
| ETH | after, churn 0.1 | 0.0 | 0.1 | 0.0540 | 290 / 270 | 12.92 | 0.964 (89 / 287) |
| ETH | after, BTC's best point | 0.7 | 0.2 | 0.0594 | 379 / 238 | 10.96 | 0.964 (89 / 287) |

At or inside the touch the bounds coverage goes from 0.832 (560 before lo) to 0.905 (257) on BTC and from 0.920 (266) to 0.946 (85) on ETH. Error at the touch with the new defaults is unchanged (BTC 0.1565, ETH 0.0804); at BTC's best grid point it is 0.1546.

### What the re-run says

1. **The bounds are now much more honest.** The count signal explains about half of the real fills that came earlier than the optimistic bound: 586 → 274 on BTC, 272 → 89 on ETH. Coverage rises on both coins, with the same "after hi" counts.
2. **The point estimate does not get better on both coins, so `churn_share` ships at 0.** On BTC a small share helps a little (0.0999 → 0.0991 at 0.7 / 0.2, 32 fewer missed fills for 26 more false ones), which is under the 0.3-point noise level below. On ETH every non-zero `churn_share` is worse (0.0539 → 0.0540 at 0.1, 0.0565 at 0.2). ETH's errors are not a bias (false and missed fills are equal), so moving every order forward only trades one for the other. The rule stays available per coin for later, longer recordings.
3. **The per-coin `cancel_share` defaults do improve on the old engine default on both coins**, by the amounts already measured: BTC 0.1004 → 0.0999, ETH 0.0545 → 0.0539. Both are inside the noise.
4. **A time-based decay was also tried and dropped** (calibration harness only, never in the engine): multiplying the estimate at the touch by `exp(−dt / tau)` between samples. With tau 0.25 s, 1 s, 3 s and 10 s, ETH got worse at every tau (best 0.0540 at 10 s, 0.0955 at 0.25 s) and BTC gained at most 0.0007 (0.0992 at 3 s), so it does not separate the orders that fill either.
5. Still missing at the touch on BTC: 257 real fills earlier than even the optimistic bound. Those levels turned over with the same size *and* the same count. Public data cannot see that; the per-wallet order tracking of `market-data-measurements.md` section 6 could.

## Summary

- The estimator gets right whether a real maker order fills during its life on **90.0 % of BTC orders** and **94.6 % of ETH orders** (best `cancel_share` per coin).
- **`cancel_share` barely matters.** Over the whole sweep from 0 to 1, the error rate moves by 0.1 percentage points on BTC and 0.2 on ETH. The best value is 0.8 on BTC and 0.0 on ETH, but neither is clearly better than its neighbours.
- **The main error is pessimism at the touch, and no `cancel_share` can fix it.** On BTC, 586 of the 1263 orders that really filled (46 %) filled *before* the optimistic bound (`ahead_lo`, which assumes every cancel was ahead of us) allowed. The queue at the touch turns over faster than the visible net size change shows: levels are cancelled and re-quoted inside the same 0.5 s window, so the level size stays put while its contents change. This is failure mode 2 of `market-data-measurements.md` 8.5, now measured.
- On ETH the estimator is **worse than always predicting "no fill"** (error 5.4 % against a 4.3 % base rate). It predicts the right *number* of fills (4.3 % predicted, 4.3 % real), but often for the wrong orders.
- When paper and real both fill, the time to first fill error has a median of 0 s on BTC (1.2 s at the touch) and 1.7 s on ETH, with p90 of 7-14 s.

Recommended values: **BTC `cancel_share = 0.8`, ETH `cancel_share = 0.0`**. Because the metric is so flat, keeping the default 0.5 for both costs at most 0.06 points of error rate. The finding that matters more is the structural bias above, which needs a model change rather than a different scalar (see "What this suggests").

## Method

Code: `crates/sb-calibrate` (binary `sb-calibrate`).

### Recording (`sb-calibrate record`)

All of it comes from Hyperliquid's public websocket. Nothing is signed or sent for any wallet.

1. Subscribe to `l2` (snapshot plus diffs), `l2Book`, `bbo`, `trades` and `activeAssetCtx` for one coin.
2. For the first 60 s, count the **passive side** of every trade. `trades.users` is `[buyer, seller]` and the taker is the buyer when `side == "B"`, so the maker is the other address. Self-trades are skipped.
3. Subscribe to `orderUpdates` and `userFills` for the 5 most frequent makers. Hyperliquid documents a limit of 10 unique users per IP across user subscriptions (`websocket.md` section 7). Two recorders ran at once, so each got 5.
4. Write every frame with its local receive time in the `fixtures/ws/*.all.jsonl` format. User frames are cut down to the recorded coin, and `userFills` snapshots (fills from before the recording) are dropped. One `sbCalibrate` line lists the followed wallets.

### Evaluation (`sb-calibrate evaluate`)

- **The estimator is Shadowbook's own code.** Each order gets its own `sb_engine::QueueState`, fed the same way `Engine::sample_book`, `Engine::sample_bbo`, `Engine::on_trade` and the `Gap` handler feed it (size and order count). The book is kept by `sb_engine::Market`, and market events come from the recording via `sb_feed::replay`, the same path `shadowbook serve --replay` uses. Nothing was re-implemented.
- **Orders.** An order counts when its first `orderUpdates` row has `status: "open"` and `sz == origSz`. Excluded: orders with any `crossed: true` fill (they took liquidity), orders modified to another price, and orders placed before the first book. Rejected orders (`badAloPxRejected` and the like) never rest, so they are never counted. The real lifetime ends at the first non-`open` status, at the fill that completes the size, or at the end of the recording.
- **Paper twin.** At the real order's `timestamp` T0, a paper order of the same side, price and size is placed. It gets `ahead` from the book state before block T0 (rule 1). Trades of block T0 and later then apply rule 2. Paper orders are independent of one another (`paper_used = 0`), and fills are not rounded to lots.
- **Self-correction.** The real order sits in the public book at exactly the twin's queue position, but a paper order never does. So the real order's remaining size is subtracted from every sample of its price while it rests. Without this, the clamp (rule 4) could never take the estimate below the order's own size, and the model would look more pessimistic than it is.
- **Compared:**
  - *Filled or not*, inside the real lifetime. With 0/1 predictions the Brier score is the error rate.
  - *Filled size* inside the lifetime, divided by the original size (absolute error and signed bias).
  - *Time to first fill*, for orders that really filled. The paper twin is allowed up to 60 s after the real first fill, so a late paper fill still gives an error. "TTF never" counts real fills the twin did not match even late.
  - *Bounds coverage*: the real first fill falls between the first moment the optimistic bound (`ahead_lo`) and the pessimistic bound (`ahead_hi`) would have filled, where "never" counts as +infinity. An unfilled real order is covered when the pessimistic bound did not fill either. "Before lo" means the real order filled earlier than even the optimistic bound allows. "After hi" means it filled later than the pessimistic bound, or never filled although that bound did.
- **Sweep.** `cancel_share` from 0.0 to 1.0 in steps of 0.1. The best value has the lowest error rate, with ties broken by median |TTF error| and then size error.
- **Subsets.** Orders are split by the price at placement: *at or inside the touch*, or *behind* it.

### Selection bias and how it was handled

Wallets found through `trades` are wallets that get filled. To limit the bias:

- **Wallets were picked once, from the first 60 s.** Every order they placed after that is scored, whether or not it filled. Selection depends on the wallet, not on how any scored order turned out.
- **Cancelled-unfilled orders are kept.** They are 82 % of BTC orders and 96 % of ETH orders, and they are what produces the false-fill counts.

What remains: the sample is 5 high-frequency market makers per coin. They quote at or near the touch, cancel within about a second (median lifetime 0.7 s) and get maker rebates. Slow bots resting orders for minutes, the target users of Shadowbook, are not in it.

## Data

| | BTC | ETH |
|---|---|---|
| Recorded (UTC) | 2026-11-21 08:10:50 to 08:41:49 | same |
| Duration | 31.0 min | 31.0 min |
| Websocket reconnects / feed gaps | 0 / 0 | 0 / 0 |
| Trades | 12850 | 4338 |
| `l2` book states / `bbo` updates | 3437 / 18987 | 3437 / 17785 |
| Makers followed (distinct makers seen in warm-up) | 5 (62) | 5 (43) |
| Order updates / fill rows (coin only) | 82904 / 2088 | 46148 / 847 |
| Orders opened / excluded crossed / scored | 7019 / 44 / 6975 | 10449 / 70 / 10379 |
| Still open at end (censored) | 18 | 9 |
| Median / p90 order lifetime | 0.70 s / 3.68 s | 0.72 s / 3.49 s |
| Real orders filled | 1263 (18.1 %) | 449 (4.3 %) |
| Median / p90 real time to first fill | 0.53 s / 2.85 s | 0.60 s / 2.77 s |

The recordings are in `.research/calibrate/` (`BTC.calib.jsonl` 32 MB, `ETH.calib.jsonl` 20 MB), which git ignores. They are not committed.

## Results

Column key:

- Error = Brier with 0/1 predictions.
- Base = error of always predicting "no fill", which equals the real fill rate.
- Size err = mean |paper − real filled size| / order size.
- TTF = time to first fill: paper − real, in seconds. A positive signed value means paper is late.
- Cov = share of orders inside [lo, hi].

### All orders

| Coin | cancel_share | Error | Base | Pred / real fill rate | False / missed fills | Size err (bias) | TTF med abs / p90 abs / med signed | Cov (before lo / after hi) |
|---|---|---|---|---|---|---|---|---|
| BTC | 0.0 | 0.1005 | 0.181 | 0.123 / 0.181 | 149 / 552 | 0.0493 (−0.030) | 0.00 / 7.92 / 0.00 | 0.892 (586 / 166) |
| BTC | 0.5 (default) | 0.1004 | 0.181 | 0.125 / 0.181 | 156 / 544 | 0.0490 (−0.029) | 0.00 / 7.57 / 0.00 | 0.892 (586 / 166) |
| BTC | **0.8 (best)** | **0.0999** | 0.181 | 0.127 / 0.181 | 160 / 537 | 0.0490 (−0.028) | 0.00 / 7.25 / 0.00 | 0.892 (586 / 166) |
| BTC | 1.0 | 0.1006 | 0.181 | 0.129 / 0.181 | 168 / 534 | 0.0488 (−0.026) | 0.00 / 7.01 / 0.00 | 0.892 (586 / 166) |
| ETH | **0.0 (best)** | **0.0539** | 0.043 | 0.043 / 0.043 | 277 / 282 | 0.0188 (−0.007) | 1.70 / 14.29 / 1.41 | 0.946 (272 / 287) |
| ETH | 0.5 (default) | 0.0545 | 0.043 | 0.045 / 0.043 | 292 / 274 | 0.0190 (−0.005) | 1.54 / 12.92 / 1.29 | 0.946 (272 / 287) |
| ETH | 0.8 | 0.0553 | 0.043 | 0.048 / 0.043 | 312 / 262 | 0.0195 (−0.004) | 1.29 / 10.99 / 1.08 | 0.946 (272 / 287) |
| ETH | 1.0 | 0.0560 | 0.043 | 0.051 / 0.043 | 331 / 250 | 0.0199 (−0.003) | 1.14 / 10.99 / 0.79 | 0.946 (272 / 287) |

### At or inside the touch at placement (BTC 4173 orders, ETH 6765)

| Coin | cancel_share | Error | Base | Pred / real fill rate | False / missed fills | TTF med abs / p90 abs / med signed | Cov (before lo / after hi) |
|---|---|---|---|---|---|---|---|
| BTC | 0.0 | 0.1577 | 0.196 | 0.098 / 0.196 | 125 / 533 | 1.27 / 13.17 / 1.23 | 0.832 (560 / 139) |
| BTC | 0.8 | 0.1565 | 0.196 | 0.104 / 0.196 | 135 / 518 | 1.21 / 12.81 / 1.20 | 0.832 (560 / 139) |
| BTC | 1.0 | 0.1570 | 0.196 | 0.106 / 0.196 | 140 / 515 | 1.19 / 12.28 / 1.13 | 0.832 (560 / 139) |
| ETH | 0.0 | 0.0804 | 0.064 | 0.063 / 0.064 | 268 / 276 | 1.77 / 14.29 / 1.56 | 0.920 (266 / 278) |
| ETH | 1.0 | 0.0837 | 0.064 | 0.076 / 0.064 | 322 / 244 | 1.16 / 11.02 / 0.87 | 0.920 (266 / 278) |

### Behind the touch at placement (BTC 2802 orders, ETH 3614)

Error is 1.5-1.7 % on BTC and 0.4 % on ETH at every `cancel_share`, and bounds coverage is 98-99.6 %. When these orders fill, it is almost always through a sweep that prints at or through the price in one block. Rule 2's `V_through` is exact for those, so paper and real fill in the same block (median TTF error 0 s).

The full 11-row tables for each subset are printed by `evaluate` (see "Reproduce"). The tables in this section are from the first measurement; the point estimates at `churn_share` 0 are identical after issue #39, and only the coverage columns changed (see "Hidden churn").

## Reading the results

1. **`cancel_share` is not the main accuracy setting for these makers.** It only acts on net shrinkage of a level between samples. At the touch on BTC and ETH, the level usually *grows* or stays put while its contents churn, so rule 3 rarely fires. The clamp (rule 4) and trades do almost all the work, and neither depends on `cancel_share`.
2. **The estimator is pessimistic at the touch.** On BTC it predicts half the real fill rate (10 % against 20 %) and misses 515-533 real fills. Example from the recording: an ask joins a level showing 25.7 BTC. 0.2 s later a 0.0015 BTC buy fills it, while the level still shows 43-54 BTC. Under price-time priority, everything that was ahead must have been cancelled and replaced behind within a few hundred ms, with no visible net change.
3. **On ETH the model is roughly unbiased in count but noisy in which orders fill.** About 280 false fills and 280 missed fills in 10379 orders. Higher `cancel_share` trades missed fills for false fills one for one, which is why the error rate barely moves.
4. **Timing**, when both fill, is good at the median (0-1.8 s) and loose in the tail (p90 7-14 s). Higher `cancel_share` tightens the tail on both coins (ETH p90 14.3 s → 11.0 s).

## What this suggested (first measurement)

- Use the order count `n` carried by `bbo` and `l2` snapshots to detect churn. Done in issue #39 (see "Hidden churn"): it halves the "before lo" fills but does not improve the point estimate on both coins.
- Keep a scalar `cancel_share` for now. The data does not separate values inside 0.5-1.0 on BTC or 0.0-0.5 on ETH. The engine now ships the per-coin best values.
- Re-measure with makers that rest for minutes, which is closer to Shadowbook's users (see limitations).

## Latency (issue #14)

The calibration above places each twin at the real order's own block time, so it measures the queue model alone. A live paper order also carries a modelled delay, and that delay decides which book it meets and whether a cancel beats a fill.

- **Default.** A command lands at the engine's exchange time plus `latency_ms` (530 ms in the `default` profile) plus a jitter of 0-120 ms, a mean of about 590 ms. 450 ms of that is how far the engine's clock trails the wall clock: the public feed's lag (spec section 3: `bbo` p50 315 ms; re-measured here on 2026-11-21: p50 288, p90 371, p99 539 ms) plus the feed's 150 ms reorder hold. The other 80 ms is half the round trip to the API measured from this machine (websocket ping 155-158 ms in a quiet run, 167-300 ms in a noisy one; `/info` 166-171 ms on a kept-alive connection). The jitter covers the wait for the next block (60-80 ms) and network spread. `docs/configuration.md` has the samples and the other profiles.
- **What is estimated.** The one-way time is half a round trip, which assumes a symmetric path. Feed lag varies with load and with the number of subscriptions per connection (spec section 3 saw ~30 ms between runs) and is not tracked live: the delay is a constant plus jitter, not a measurement of the moment. A lag spike longer than the model means an order is decided on a book slightly older than its real arrival; a quiet feed means slightly newer.
- **What it costs.** Replies wait until the feed passes the arrival time, so a paper reply takes roughly 0.6 s plus the feed lag and hold, against mainnet's ~0.2-0.3 s. That is the price of never deciding on a stale book (ARCHITECTURE, "Orders wait for the feed").
- **Races.** Cancels and modifies use the same model as orders. A cancel sent while a fill is printing loses if the trade's block time is before the cancel's arrival, as on mainnet (`crates/sb-engine/tests/latency.rs`). Because the jitter comes from the request's hash, not a clock, the same recorded session gives the same race outcome every time.
- **Not calibrated.** No real order's end-to-end delay has been compared with the model; that would need signed orders on mainnet, which Shadowbook never sends.

## Priority fees: the calibration wallets jump the queue (2026-11-21)

A fresh 2-hour recording (5 makers per coin, BTC 35,098 orders, SOL 58,675) was scored without any tuning. The shipped settings give an error rate of 8.75% on BTC and 1.85% on SOL. SOL's predicted fill rate matches the real one (3.4% vs 3.4%). On BTC at the touch it does not: 6% predicted, 22% real, and 1,345 real first fills arrived earlier than even the optimistic bound.

The early fills are not a queue-model miss. For 1,281 of those 1,345 orders, nothing traded at or through the order's price between placement and its first fill. The median wait was 70 ms, about one block. Two typical cases:

- An ask joins 58190 behind 12.16 BTC across 35 orders. 330 ms later a 0.00021 BTC buy at 58190 fills it, and only it.
- Two asks placed at 58168 in the same block as a 0.49 BTC sweep fill first, ahead of 8.6 BTC that was already resting.

Strict price-time priority cannot produce either. Hyperliquid's ALO priority fee can ([docs](https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/priority-fees)): the tail of each level, meaning orders placed within the past 400 ms, is sorted by fee rate instead of arrival. BTC's top makers live about 0.4 s, so most of the touch is inside that tail, and a fee payer goes to its front. All five BTC wallets do this: 20%, 31%, 41%, 44% and 47% of their maker-filled orders were filled in a way FIFO rules out. The fee is not visible in any public feed, so these wallets cannot be filtered out up front.

What it means:

- **The calibration target is biased early at a busy touch.** It measures fee-paying makers. A paper order pays no fee, so on mainnet it would sit behind the whole tail, plus any fee payer arriving within 400 ms after it. The estimator's "pessimism" at BTC's touch is mostly the right answer for a fee-less bot. SOL, whose level turns over more slowly, shows no such gap.
- **Fee-paying bots are modelled since 2026-11-21.** See the next section.
- **In-block ordering, checked separately.** Hyperliquid runs a block's cancels before its GTC and IOC orders (order book docs). Replaying each block's cancels before its trades (`SB_CANCEL_FIRST=1 sb-calibrate evaluate`) moves 259 of the 1,345 early BTC fills into the bounds, but changes the point error by under 0.01 points, so it stays an evaluation option, not an engine change.
- **Churn setting.** On this session the best BTC cell is `churn_share` 0.6 (8.40% vs 8.75%) and the best SOL cell is 0 (1.84%). Given the bias above, the shipped values are left alone.

### Modelling the priority fee

An ALO sent with `"grouping": {"p": N}` (N > 0) now jumps the part of its level that joined within the last 400 ms. Shadowbook keeps the book snapshots and top-of-book updates of the past 400 ms. The fresh size is the level's growth since the last state at or before the window start, or the whole level if it did not exist then. It is a lower bound, since an order that joins while an older one leaves nets out. The optimistic bound and the point estimate drop the fresh size; the pessimistic bound keeps the full queue, because fee payers already in the tail may pay more and their rates are not public. IOC priority (latency ordering) is not modelled. The fee is not charged: Hyperliquid takes it from staked HYPE, which paper accounts do not hold. A grouping whose orders are not all IOC or all non-reduce-only ALO, or whose rate is over 100%, is rejected (Shadowbook's own wording).

Scored on the top five BTC makers, treating every order as fee-paying (`SB_PRIORITY_JUMP=1 SB_JUMP_BBO=1 sb-calibrate evaluate`), shipped settings:

| BTC top five, all orders | error rate | predicted fill rate (real 10.0 %) | real fills before the optimistic bound |
|---|---|---|---|
| No jump | 8.75 % | 3.5 % | 1,345 |
| Jump, snapshots only | 8.01 % | 16.2 % | 160 |
| Jump, snapshots and top-of-book | 7.32 % | 15.6 % | 143 |
| Same, point estimate jumps 90 % of the fresh size | 7.84 % | 4.8 % | 143 |

The jump explains nearly all fills that time priority rules out. Jumping the whole fresh size gives the lowest error, but overshoots the fill rate. A level created within the window leaves nothing ahead, while in reality some of it was placed by other fee payers. Treat paper fills of priority-fee orders as optimistic. Applying the jump to the fee-less makers ranked 6-10 raises their predicted touch fill rate from 6.5 % to 29.6 % against 5.4 % real, which is why it is applied only to orders that send the fee.

**Is the overshoot the model or the "every order pays" assumption?** The table above treats every top-five order as fee-paying, but only part of them can be (the wallets' FIFO-ruled-out shares run 20-47 %). `SB_JUMP_ORDERS=<share>` treats a share of orders as fee payers, picked by a hash of the oid, since the fee is not public. Same recording, `cancel_share` 0.1, churn 0:

| Orders treated as fee-paying | predicted fill rate (real 10.0 %) | at the touch (real 21.6 %) | error rate | false / missed fills | real fills before the optimistic bound |
|---|---|---|---|---|---|
| 100 % | 15.5 % | 33.7 % | 7.31 % | 2,246 / 319 | 143 |
| 75 % | 12.4 % | 26.6 % | 7.80 % | 1,788 / 950 | 472 |
| 50 % | 9.5 % | 20.0 % | 8.16 % | 1,342 / 1,523 | 748 |
| 25 % | 6.3 % | 12.8 % | 8.47 % | 848 / 2,126 | 1,074 |

Treating about half the orders as fee payers matches the real fill rate, overall and at the touch, which fits the observed jump shares. The error rate gets worse, though, because a hash cannot pick the orders that really paid: every wrongly chosen order trades a false fill for a missed one. So the data is consistent with "the jump is right per order and the overshoot comes from the all-orders assumption", but it cannot prove it without knowing which orders paid. In the engine the question does not arise: Shadowbook knows which paper orders send the fee and jumps only those. The practical reading is unchanged: paper fills of priority-fee orders lean optimistic by up to the 100 % row's margin; fee-less orders are covered by the next section.

### A fee-less target: makers ranked 6-10

`sb-calibrate record --skip-top 5` followed BTC's 6th to 10th busiest makers for 70 minutes (`evaluate` now prints each wallet's queue-jump share). They are slower (median order life 2.8 s, against 0.4 s for the top five) and mostly play by time priority: two wallets at 0 % queue jumps, the others at 4 %, 7 % and 13 %. With the shipped settings and nothing tuned:

| BTC, makers 6-10 | n | real fill rate | predicted | error rate | in [lo, hi] |
|---|---|---|---|---|---|
| All orders | 19,740 | 3.2 % | 3.4 % | 1.39 % | 99.1 % |
| At or inside the touch | 3,655 | 5.4 % | 6.5 % | 6.18 % | 95.8 % |

This is the closest the data gets to Shadowbook's users, and the fill rate is right to within 0.2 points (slightly optimistic at the touch). A second run with `--skip-top 15` drew wallets that do jump (5-36 %; one was a top-five wallet earlier in the day, since rankings drift), and its results inherit the same early bias as the top five.

## Limitations

- **Short and narrow.** One 31-minute window per coin on one Saturday morning (UTC), and 5 wallets per coin. All of them are high-frequency market makers with sub-second order lifetimes. The per-coin best values could move with a different session or different wallets. No confidence intervals were computed. Differences under about 0.3 points of error rate should be treated as noise.
- **Wallet mix not broken down.** `orderUpdates` frames do not name the wallet, so results are not split per maker. One wallet may dominate the order count.
- **Fills are not rounded to lots** and paper orders do not compete with one another. The engine does both. The effect on these metrics is small, but it is not zero.
- **Intra-block order is approximated.** The twin is placed before the trades of its own block (failure mode 7), so a real order placed and hit in the same block can be credited or missed wrongly. `SB_CANCEL_FIRST=1` applies the documented cancels-before-takers order.
- **Priority fees are invisible.** Wallets paying the ALO priority fee get filled earlier than any fee-less order could, which biases the real side of the comparison (see above).
- **Selection.** The wallets were chosen because they get filled. Their unfilled orders are kept, but the sample still says nothing about bots that rest orders far from the touch for minutes.
- **The bounds-coverage test is a timing test.** The real queue position is never observed. Coverage means the real first fill fell between the moments the two bounds would have filled. It is not a check of the size ahead.
- **Censoring.** 18 BTC and 9 ETH orders were still open at the end and are scored up to the last event. Paper fills after a real cancel are ignored for fill/no-fill, which is the right comparison, but it hides what a paper order would have done had it stayed.

## Reproduce

```sh
cargo build --release -p sb-calibrate
# both at once is fine: 5 + 5 user subscriptions stay inside the 10-user-per-IP limit
target/release/sb-calibrate record --coin BTC --out .research/calibrate/BTC.calib.jsonl --duration-secs 1860 --max-users 5 &
target/release/sb-calibrate record --coin ETH --out .research/calibrate/ETH.calib.jsonl --duration-secs 1860 --max-users 5 &
wait
target/release/sb-calibrate evaluate .research/calibrate/BTC.calib.jsonl .research/calibrate/ETH.calib.jsonl \
  --json .research/calibrate/results.json
cargo test -p sb-calibrate   # unit tests of the evaluation math and the replay driver
```

`evaluate` takes about a second for both files (121 grid points each). Per coin it prints the load statistics, the error rate over the whole `cancel_share` x `churn_share` grid, and for each subset (all, touch, behind) the `cancel_share` sweep at `churn_share` 0 and the `churn_share` sweep at the best `cancel_share`. `--json` writes every grid point. The first measurement's results are kept in `.research/calibrate/results.before-issue39.json`.
