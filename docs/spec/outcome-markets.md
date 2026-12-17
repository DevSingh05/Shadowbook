# HIP-4 outcome markets: research notes (2026-12-16)

Planning notes for paper trading Hyperliquid's prediction markets. Nothing here is built yet.
Tags: **[LIVE]** means an unauthenticated call to `api.hyperliquid.xyz` on 2026-12-16. **[DOCS]**
means the official gitbook. **[2ND]** means a secondary source that the official docs don't
confirm.

## Status

- **Live on mainnet [LIVE].** `{"type":"outcomeMeta"}` listed 321 outcomes in 25 questions.
- **Market mix [LIVE]:**
  - Templated price binaries (`template:binaryPrice`, `priceTouch`, `scalarPrice`)
  - NBA and NFL winners
  - FOMC rate decisions
  - Recurring daily BTC/ETH/HYPE binaries
- **Underlyings** include HIP-3 perps such as `xyz:SP500` and `xyz:CL` [LIVE].
- **Third-party venues:** `out`, `skew`, `fox`, `port`, `txyz` [LIVE].
- **Launch:** the first market was a recurring BTC binary that settles daily at 06:00 UTC to the BTC
  mark [DOCS]. Chainstack gives the launch date as 2026-05-02 [2ND].

## Built in Shadowbook (phase 1)

- **Assets.** The live feed asks for `outcomeMeta` with every meta refresh. Each side of each
  USDC-quoted outcome becomes a spot pair: coin `#enc`, base token `+enc`, order asset
  `100000000 + enc`, size decimals 0. Outcomes quoted in another token (USDH) are skipped.
- **Trading.** Orders go through the spot path: buys need spot USDC (or a unified account), sells
  need the shares. A live round trip of 59 shares is in `crates/sb-server/tests/outcomes_live.rs`
  (`cargo test -p shadowbook-server --test outcomes_live -- --ignored`).
- **Settlement.** An outcome that disappears from `outcomeMeta` is looked up with
  `settledOutcome`; its `settleFraction` becomes a `MarketEvent::OutcomeSettled`, recorded and
  replayed like any event. Side 0 pays the fraction per share, side 1 pays the rest, open orders
  are canceled and both coins stop trading.
- **Restarts.** A server started from a snapshot hands the feed every outcome it still lists or
  anyone holds shares of. One missing from the first `outcomeMeta` settled while the server was
  down and is paid out then. An outcome that is gone but has no published `settleFraction` yet
  (or whose lookup failed) is asked for again on every meta refresh until it has one.
- **Price bound.** Outcome prices must be strictly between 0 and 1 ("Order has invalid price."
  otherwise). Some guides give 0.001 to 0.999, but on 2026-12-16 mainnet books held resting orders
  at 0.0002 and 0.9998, so only the open interval is enforced.
- **Fees.** Measured on mainnet `userFills` of 8 outcome traders (2026-12-16, 8,459 outcome
  fills, each fee divided by notional and by that user's own `userFees` spot rates):
  - Buys pay nothing (5,619 of 5,619).
  - Sells pay the user's spot taker or maker rate, times the market's fee multiple.
  - Settlement is a taker fill with `dir` `"Settlement"`, `px` the payout per share and
    `crossed: true`. It pays the taker rate times the multiple; a side that pays 0 has a zero fee.
  - A merge is two taker fills with `dir` `"Merge Outcome"` at `px` `0.5` each, charged the same
    way.
  - The multiple is the builder-dex one (`hip3_fee_scale`): markets with `deployerFeeScale`
    `"1.0"` pay 2×, the recurring `priceBinary` series (no scale) pays 1×.
  Shadowbook charges all of these and records settlement and merge fills the same way (hash 0,
  a fresh order id). No fee was seen on splits, negations or question merges in the sample, so
  none is charged.
- **Recordings.** `MarketEvent::OutcomeSettled` is recorded and replays to the same payout
  (`crates/sb-recorder/tests/session.rs`).
- **Conversions (`userOutcome`).** One of four fields, as signed by
  `chainstacklabs/hyperliquid-hip-4` (`hl4/outcome_actions.py`):
  - `splitOutcome {outcome, amount}`: `amount` USDC becomes `amount` Yes and `amount` No. Splitting
    a question's fallback is refused with `Cannot split fallback outcome`.
  - `mergeOutcome {outcome, amount|null}`: Yes and No pairs back into USDC (`null`: all of them).
  - `negateOutcome {question, outcome, amount}`: No of a named outcome becomes Yes of every other
    leg (the other unsettled named outcomes and the fallback).
  - `mergeQuestion {question, amount|null}`: one Yes of every leg becomes 1 USDC.
  Amounts are whole shares; shares held by resting sells cannot be converted. Questions come from
  mainnet's `outcomeMeta` when the action arrives and the legs go into the recorded command, so a
  replay converts identically. Live test: `split_negate_and_merge_on_a_live_question` in
  `crates/sb-server/tests/outcomes_live.rs`.
- **One book.** Each side matches against its mirrored mainnet book, and a paper taker's fill
  also uses up the twin side's mirrored depth (Yes asks at p are No bids at 1 - p).
  `outcomeMeta` itself (questions included) is answered from mainnet.

## Mechanics [DOCS]

- **Collateral:** fully collateralized in USDC. No leverage, no liquidation.
- **Tokens:** each outcome has a Yes and a No token. At settlement Yes pays `settleFraction` and No
  pays `1 - settleFraction`.
- **One book:** Yes and No share a merged book, so buying Yes at p is selling No at 1-p.
  Priority is price, then side, then time.
- **Questions:** a question groups outcomes where exactly one settles Yes. You can split, merge and
  negate between them, and No holders can redeem early.

## API surface

- **Encoding:** `enc = 10*outcome + side` [DOCS, asset-ids].
  - Coin name: `#<enc>` in `l2Book`, orders and websocket.
  - Balance token: `+<enc>`.
  - Order asset id: `100_000_000 + enc`.
- **Info requests [LIVE]:**
  - `outcomeMeta` returns `{outcomes, questions, deployers, feeScale}`. Third-party outcomes also
    carry `venue` and `deployerFeeScale`.
  - `{"type":"settledOutcome","outcome":N}` returns `{spec, settleFraction, details}`.
  - `l2Book`, `recentTrades` and `candleSnapshot` accept `#` coins. `allMids` has the `#` keys.
- **Books [LIVE]:** the No book is the exact mirror of the Yes book. With Yes at bid 0.43289 /
  ask 0.4612, No was at bid 0.5388 / ask 0.56711. Prices go to 5 decimals; sizes are whole shares.
- **Websocket [LIVE]:**
  - `l2Book`, `trades` and `bbo` work with `#` coins.
  - Subscribing to `activeAssetCtx` for a `#` coin answers on `activeSpotAssetCtx`.
  - There is an `outcomeMetaUpdates` channel. On 2026-12-16 mainnet acknowledged a subscription
    and sent nothing for 90 s. Shadowbook acknowledges it live and stays quiet; a replay refuses
    it (`crates/sb-server/tests/channels.rs`).
- **Fees [2ND]:** charged only on closing, burning or settling. The spot tier applies, with no
  maker rebates. `deployerFeeScale` 1.0 doubles the fee.
- **Settlement [2ND]:** linear interpolation of the mark around expiry. Settled outcomes leave
  `outcomeMeta`.
- **Client support:** ccxt has a prediction API for Hyperliquid (`BTC_ABOVE_78213_20260503:YES`,
  `fetchEvents`), which makes it a ready-made client to test against.

## Plan (ranked)

1. **Binary outcomes (L).**
   - Mirror live: `outcomeMeta`, `#` books, trades, candles, `allMids`. Poll `settledOutcome` for
     settlement rather than modelling the interpolation.
   - Model locally:
     - Merged Yes/No matching against the mirrored book.
     - Full-collateral USDC locks.
     - The fee-on-close rule.
     - `+enc` balances in `spotClearinghouseState`.
     - The `100_000_000 + enc` asset id.
     - Payout at settlement.
   - Validate with the Python SDK and ccxt.
2. **Questions (M).**
   - Split, merge, negate and early No redemption.
   - The `outcomeMetaUpdates` channel.
   - New-outcome and settled-outcome events in the recorder.
3. **MCP outcome tools (S).** Turn the `description` templates
   (`class:priceBinary|underlying:BTC|targetPrice…`) into plain questions with implied
   probabilities, so agents can trade events.
4. **HIP-3 fidelity (S–M).** Mirror halts and delistings (settle at mark), and the trade.xyz
   off-hours discovery bounds.

Polymarket and Kalshi shims are low priority. Their wire formats are unrelated, Kalshi runs an
official demo, and several paper tools exist for both. My searches found no paper venue that speaks
HIP-4's wire protocol.

**To confirm before building:**
- The settlement price formula (only [2ND] so far); the fees are measured (see Fees above).
- Whether ccxt's prediction calls go through `/info` types other than the ones above.

## Sources

- https://hyperliquid.gitbook.io/hyperliquid-docs/hyperliquid-improvement-proposals-hips/hip-4-outcome-markets
- https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/asset-ids
- https://docs.chainstack.com/docs/hyperliquid-hip4-outcome-markets-trading
- https://docs.ccxt.com/docs/prediction/hyperliquid
