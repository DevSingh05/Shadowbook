# Changelog

## 0.1.0 (unreleased)

- Support sub-accounts: `createSubAccount` (deterministic addresses, mainnet's 10 to 80 allowance, optional $100k volume rule), `subAccountModify`, `subAccountTransfer` (micro-USD), `subAccountSpotTransfer`, `usdClassTransfer` with ` subaccount:`, trading for a sub-account through `vaultAddress` by its master or the master's agents, and the `subAccounts` and `userRole` reads.
- Add prop-firm challenge rules per account (`POST`/`GET /shadowbook/accounts/<addr>/rules`): max daily loss and max drawdown in USDC close positions (what the book cannot absorb is sent again every second) and lock the account to reduce-only on a breach; a profit target marks the challenge passed.
- Step through books on the strategy clock. The bundled SDK backtest produces reproducible session files.
- Run a local Hyperliquid-compatible paper exchange against the public feed or a recording. Use real SDK signatures with throwaway keys.
- Simulate perpetuals, spot and HIP-3, including queue bounds, latency, fees, margin, liquidation and funding.
- Record sessions with annotations, replay every step and inspect results with `scope`, `report` or the dashboards.
- `report` adds realized PnL net of fees, round trips per coin (flips split them; win rate, average and largest win and loss, profit factor, holding time) and Sharpe and Sortino ratios of hourly equity returns (annualized, from two complete hours), in text and `--json`.
- Keep consumed depth across unchanged quotes and optionally stress large takers with `--impact-share`.
- Exclude deposits and transfers from session PnL. Show the range of estimated queue positions on both dashboards.
- Count the real queue from a node's `l4Book` feed (`--order-level-url`) instead of estimating it. `sb-calibrate evaluate-l4` scores both on the public "An Open Book" dataset, with an optional parameter sweep.
- Support TWAP orders (`twapOrder`, `twapCancel`, `twapHistory`, `userTwapSliceFills`): slices every 30 s (fewer for small orders, as Hyperliquid's examples show), 3× catch-up cap, 3% slippage cap, deterministic randomize.
- Trade HIP-4 outcome markets on the live feed: every side in `outcomeMeta` is a spot pair `#<10·outcome+side>` (asset `100000000 + enc`, whole shares, USDC-quoted) bought with spot USDC or a unified balance. Prices lie strictly between 0 and 1; opening is free. `userOutcome` splits, merges, negates and merges whole questions. When an outcome leaves `outcomeMeta` its `settledOutcome` fraction pays each share (side 0 the fraction, side 1 the rest) and cancels open orders.
- Stream the TWAP websocket channels `userTwapSliceFills`, `userTwapHistory` and `twapStates`.
- Let LLM agents place trailing stops and TWAPs over MCP (`place_trailing_stop`, `place_twap`, `cancel_twap`).
- MCP tool `leaderboard` (37 tools).
- `GET /shadowbook/leaderboard?window=&sort=`: every paper account in mainnet's leaderboard row shape (`pnl`, `roi`, `vlm` per window, `displayName` from `setDisplayName`), ranked.
- `portfolio` history: value and PnL sampled every 15 minutes of exchange time (thinned with age); deposits and transfers are not PnL; windows start at their last sample before the window start. `setDisplayName` is stored.
- `agentSetAbstraction` and `agentSendAsset` (agent-signed, acting for the master), `setDisplayName` and `registerReferrer`. Twenty mainnet actions Shadowbook does not model (staking, borrow/lend, dex abstraction, deployer and validator actions) now answer "not supported by Shadowbook yet" instead of 422.
- Live test `hip3_dexes_live`: every builder dex is funded in its own collateral token (stablecoins bought on spot first) and, where a market is listed, trades a round trip (nofx issue 1554).
- `webData2` (paper account state with upstream contexts, in mainnet's key order).
- 22 `/info` types that mainnet answers and Shadowbook refused with 422: market types are proxied; `activeAssetData`, `approvedBuilders`, `subAccounts2`, `userTwapSliceFillsByTime` and `preTransferCheck` answer from paper state, and the rest with mainnet's fresh-address answers.
- Chaos: `ws_error_frame_rate` sends a stray websocket `error` frame (no request id) ahead of websocket `post` answers, the case that makes ccxt report a placed order as rejected (ccxt issue 31549).
- `vaultTransfer` with `usd: 0` withdraws everything; vault and sub-account addresses are hashed lowercase as the node does, so a checksummed signature fails on paper as it does live.
- HIP-4 fees as measured on mainnet fills: closes scale with `deployerFeeScale` (2× on most markets); settlement pays out through taker `Settlement` fills and merges through `Merge Outcome` fills, both charged the taker rate.
- Paper vaults: `createVault`, `vaultTransfer` (1-day lockup, 10% leader profit share, 5% leader floor), `vaultModify`, `vaultDistribute`, trading through `vaultAddress` (validator perps only), and `vaultDetails` / `userVaultEquities` / `leadingVaults` / `userRole` reads. Real vaults are proxied read-only.
- Fix: outcome markets that settled while Shadowbook was down are paid out after a restart from a snapshot, and a failed `settledOutcome` lookup is retried instead of dropped.
- Trace nofx decisions into the Flight Recorder (`tools/compat/nofx/decision_trace.py`): each cycle's reasoning and each action, linked to the order it placed. Annotations take `oid` (link to a placed order) and `link: false` (link to none).
- Support multi-sig users: `convertToMultiSigUser`, `multiSig` with L1 and user-signed inner actions (threshold of authorized users, outer signer or its agent), `userToMultiSigSigners`; checked with the Python SDK's own signing helpers.
- Support trailing stops (`trailingStop`): a stop-market order whose trigger follows the best mark since activation and never moves back.
- Support unified accounts: `userSetAbstraction`, `userAbstraction`, one USDC balance for spot and perps reported in `spotClearinghouseState`, and `--unified-accounts` for bots (like nofx by default) that expect it.
- Let LLM agents trade HIP-4 prediction markets over MCP: `list_outcomes` shows each outcome as a plain question with its Yes/No coins and implied probability, the order tools take `#` coins (whole shares, prices inside 0 to 1 at 5 decimals), and `transfer_usdc` moves USDC to spot to pay for them. `challenge_status` shows the operator's challenge rules and the account's standing; no tool can set them.
- Let LLM agents paper-trade over MCP: `shadowbook mcp` has 36 tools (market data, fill estimates and order previews, brackets, triggers, modify, close, queue positions, performance, waiting, funding/reset, notes), operator risk limits the agent cannot change, and a kill switch. It signs with a throwaway key.
- Treat host sleep (a closed laptop lid) as a feed gap: reconnect and resync instead of carrying on with a stream that missed the sleep.
- Keep a warm standby upstream connection. Losing one connection produces no feed gap; `--single-connection` turns it off.
- Answer `candleSnapshot` and `fundingHistory` from the recording in a replay, on the replay clock: candles from the replayed trades, funding from recorded settlements (premium `0.0`).
- Let unrelated accounts sign up concurrently. Check book synchronization and the order lifecycle with TLA+ and randomized Rust tests.
