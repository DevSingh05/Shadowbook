# Freqtrade on Shadowbook

Tested 2026-12-17 with Freqtrade **2026.11** (from PyPI, ccxt 4.5.97, Python 3.12) against Shadowbook `fff4765` in live mode (mirrored mainnet books). Freqtrade ran in live mode (`"dry_run": false`), futures, isolated margin.

## Result

Freqtrade's `hyperliquid` exchange class runs a live session on Shadowbook with no code change and no Shadowbook change. The config overrides ccxt's URLs, nothing else. `tools/compat/freqtrade/ft_flow.py` passed every step in each run:

| Run | Server | Steps |
|---|---|---|
| Final, through `run.sh` (fresh venv, `--funding`) | `--default-source mainnet` | 18/18 |
| Same flow, 3 min strategy session | `--default-source mainnet --unified-accounts` | 16/16 |
| Earlier flow without the position-adjustment steps, with `--funding` | `--default-source mainnet` | 15/15 |

No Shadowbook answer differed from mainnet in a way Freqtrade tripped over, so nothing in Shadowbook was changed. Where Freqtrade logs errors (below), the same answers come from mainnet; each was checked against mainnet's public `/info` data or Freqtrade's own issue tracker.

| Step | Freqtrade | Wire | Result |
|---|---|---|---|
| Startup | `load_markets`, `additional_exchange_init`, time offset | `approveBuilderFee`, `setReferrer`, `userAbstraction`, `meta`/`spotMeta`, `metaAndAssetCtxs` per dex | ok; `userAbstraction` `"default"` (or `"unifiedAccount"` with `--unified-accounts`, logged as `Unified Hyperliquid account detected.`) |
| Balance | `fetch_balance` | `clearinghouseState` | 10000 USDC |
| Candles | `fetch_ohlcv`, then `watch_ohlcv` | `candleSnapshot`, websocket `candle` | Freqtrade reused the websocket candles every minute (`reuse watch result`, 114 times in the final run) |
| Leverage | `set_margin_mode(isolated, leverage=n)` before each entry | `updateLeverage` `isCross: false` | position shows `{"type":"isolated","value":n}` for 2, 3 and 5 |
| Market entry | `forceenter` market | IOC `order` with ccxt's builder | filled; `szi` equals Freqtrade's amount |
| Limit entry | strategy entries at the other side of the book | GTC `order` | filled |
| Stoploss on exchange | `create_stoploss` (`stoploss: limit`) | trigger `order` `tpsl:"sl"`, `r:true` | `Stop Limit` row in `frontendOpenOrders` at Freqtrade's stop price |
| Cancel entry | `DELETE /api/v1/trades/<id>/open-order` | `cancel`, then `orderStatus` | `canceled`; Freqtrade removes the unfilled trade |
| Stop fires | `fetch_stoploss_order`, `get_trades_for_order` | `orderStatus` (`Triggered`, `filled`), `userFillsByTime` | Freqtrade books `exit_reason: stoploss_on_exchange` at the fill price |
| Restart | `freqtrade trade` stopped and started with a trade open | `orderStatus` for the open stop | trade and stop picked up |
| Add to a position | second `forceenter` (`position_adjustment_enable`) | `order`, `cancel` old stop, new trigger | one stop, sized to the new position |
| Partial exit | `forceexit` with `amount` | reduce-only IOC | position halves; Freqtrade keeps the old stop, still sized for the whole position, as on mainnet |
| Oversized stop fires | `fetch_stoploss_order` | `orderStatus` `sz "0.0"`, `origSz` = old size | Shadowbook fills only the position. ccxt reports `filled = origSz - sz` (too much); Freqtrade 2026.11 corrects it from the fills ([freqtrade#13671](https://github.com/freqtrade/freqtrade/issues/13671)) and books the remaining amount |
| Forced exit | `forceexit` market | reduce-only IOC | position flat, no order left |
| Strategy session | `ShadowbookProbe` on SOL: a long or short each minute, closed by `custom_exit` 2 min later | as above | 5 round trips (2 long, 3 short) in 10 min |
| Funding | `get_funding_fees` on exit (funding-rate candles times price candles) | `fundingHistory`, `candleSnapshot` | XRP short held over 06:00 UTC: Freqtrade `0.011295`, Shadowbook `userFunding` `0.011299` USDC (rate `0.0000125`; an earlier run over 01:00 gave `0.011227` against `0.011232`). The small gap is Freqtrade using the candle open where the venue uses the oracle price |
| Reconcile | `/api/v1/trades` | `userFills`, `clearinghouseState` | every filled Freqtrade order matches the fills of its oid; sum of Freqtrade's `profit_abs` equals the change in account value (-8.244579 against -8.244571 USDC over 20 filled orders in the final run) |

The account-value check replaced a first version that summed the fills' `closedPnl`. After an added entry those differ by about 0.0015 USDC: Hyperliquid computes `closedPnl` from the displayed, truncated entry price (Shadowbook copies this, `rules::apply_fill`, from 6,308 of 6,382 live closing fills), while the cash that moves, and Freqtrade's profit, use exact prices.

## Setup

```sh
cargo run --release -p shadowbook -- serve --default-source mainnet     # 127.0.0.1:3001
tools/compat/freqtrade/run.sh [WORKDIR] [--base-url URL] [--strategy-minutes N] [--funding]
```

`run.sh` makes `WORKDIR/venv` (default `.research/freqtrade`) with `freqtrade==2026.11` and `eth-account`, then runs `ft_flow.py`. `ft_flow.py` makes a throwaway key, writes `config.json` from `config.template.json`, starts `freqtrade trade` itself (`freqtrade.log` in the run directory, with `log_responses` on), drives it through Freqtrade's REST API on 127.0.0.1:8089, checks each step against Shadowbook's `/info` and stops Freqtrade at the end. It refuses a base URL on `hyperliquid.xyz`. The stops are fired with `POST /shadowbook/mark`, so the stop's trigger is real but the fill comes from the real book, which has not moved: a long's stop fills near the market, not near its stop price. `--funding` holds an XRP short until 90 s past the next whole hour (up to 62 min) and compares funding.

The configuration, besides an ordinary futures config:

```json
"exchange": {
  "name": "hyperliquid",
  "walletAddress": "0x...",
  "privateKey": "0x...",
  "ccxt_config": {"urls": {"api": {
    "public": "http://127.0.0.1:3001",
    "private": "http://127.0.0.1:3001",
    "ws": {"public": "ws://127.0.0.1:3001/ws"}
  }}}
}
```

Freqtrade merges `ccxt_config` into its sync, async and websocket ccxt instances (`Exchange.__init__`), so one block covers REST and the candle websocket. ccxt then signs as mainnet; run Shadowbook with `--default-source mainnet` ([ccxt notes](ccxt.md#signing)).

## What Freqtrade logs, and why it is not a Shadowbook issue

### Stop cancel errors

After every exit with a stop on the exchange, Freqtrade logs:

```text
ERROR - Could not cancel stoploss order 3 for pair BTC/USDC:USDC
ccxt.base.errors.OrderNotFound: hyperliquid {"status":"ok","response":{"type":"cancel","data":{"statuses":[{"error":"Order was never placed, already canceled, or filled. asset=0"}]}}}
```

Freqtrade's Hyperliquid class sets `stoploss_blocks_assets: False`, so it sends the exit while the stop rests and cancels the stop after the exit fills. By then the venue has already canceled the stop: an untriggered reduce-only trigger order becomes `reduceOnlyCanceled` when the position closes. Shadowbook does this (`policy::REDUCE_ONLY_STALE_STATUS`), and so does mainnet: the public `historicalOrders` of 40 addresses seen in `recentTrades` on 2026-12-17 held 47 `isTrigger: true, reduceOnly: true` rows with status `reduceOnlyCanceled`, for example two BTC `Stop Market` buys (triggers 47871 and 47885) with the same `statusTimestamp`. [freqtrade#12360](https://github.com/freqtrade/freqtrade/issues/12360) reports the same cancel error from mainnet. Freqtrade carries on; the stop stays `open` in its database.

### A forced exit can make Freqtrade try to re-place the stop

When the exit comes from the REST API (`forceexit`), Freqtrade's next loop can look at the stop before it sees the exit fill. It finds the stop canceled, tries to place a new one, and the venue refuses a reduce-only order with no position:

```text
ERROR - Unable to place a stoploss order on exchange. ... {"error":"Reduce only order would increase position. asset=1"}
WARNING - Exiting the trade forcefully
WARNING - Unable to emergency exit trade ETH/USDC:USDC: ... Reduce only order would increase position. asset=1
WARNING - All Stoploss orders are cancelled, but unable to recreate one.
```

The trade then closes from the original exit's fill, with `exit_reason` empty. This happened on 2 of the 5 API exits of a trade with a stop in these runs. Mainnet answers both orders the same way (`reduceOnlyRejected` also appears on mainnet trigger rows), so this is Freqtrade's ordering, not a Shadowbook difference. Strategy exits did not hit it.

### `DELETE /api/v1/trades/<id>/open-order` answers 502

Canceling an entry that never filled returns `502 {"error":"... no active trade"}`. Freqtrade cancels the order and deletes the trade, then reads the deleted trade back for its reply (`api_trading.trade_cancel_open_order`). This is the same on every exchange; `ft_flow.py` accepts it and checks the order and the trade instead.

## Not tested

- Cross margin (`"margin_mode": "cross"`), HIP-3 dexes (`hip3_dexes`), spot trading mode.
- Liquidation. Freqtrade reads `liquidationPx` from `fetch_positions`; Shadowbook's values for a 3x isolated BTC long (29666.835443) and ETH long (923.945578) equal, to the sixth decimal, what Freqtrade's own isolated formula gives (`dry_run_liquidation_price`, which Freqtrade checked against 196 mainnet positions). Freqtrade then applies its 5% `liquidation_buffer`.
- `freqtrade download-data`: Freqtrade refuses it for Hyperliquid ("Hyperliquid does not support downloading trades or ohlcv data"). `test-pairlist` with `VolumePairList` ran and ranked 10 pairs from Shadowbook's proxied `metaAndAssetCtxs`.
- A resting maker entry that fills through Shadowbook's queue estimate over minutes. The strategy's limit entries crossed the spread.
- Freqtrade's Telegram, FreqUI and webhooks: not involved in exchange traffic.

## Raw data

Runs were made in a scratch directory and not committed. Each run directory has `config.json` (with the throwaway key), `trades.sqlite` and `freqtrade.log` with every ccxt response (`log_responses`).
