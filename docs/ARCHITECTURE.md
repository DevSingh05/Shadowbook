# Architecture

Shadowbook is a paper exchange that answers like Hyperliquid's API. A bot changes its base URL and trades fake money against the live mainnet order book.

## Principles

1. **Wire fidelity first.** Responses must be byte-shape compatible with Hyperliquid: same field names, same string-vs-number types, same error strings. `docs/spec/` is the source of truth and `fixtures/` holds real captured responses that tests compare against.
2. **Deterministic core.** The engine is a pure state machine: `(state, event) -> (state, effects)`. Events are market data, order commands and clock ticks, each with a timestamp. No wall clock, no I/O and no randomness inside the engine. This makes every run replayable, which is what the Flight Recorder depends on.
3. **Faithful, not fast.** Order latency is modelled, not minimised. Being quicker than mainnet is as wrong as being slower.
4. **Honest about what is estimated.** Queue position is inferred from aggregated public data. Every fill carries how it was derived, and the calibration harness publishes the error against real fills.

## Scope

For bots that decide in seconds or minutes (LLM agents, grid and swing bots). Not for sub-100ms market making or arbitrage.

## Workspace layout

| Crate | Job | Depends on |
|---|---|---|
| `sb-core` | Internal domain types and the `MarketEvent` contract between feed and engine. No logic, no I/O. | none |
| `sb-types` | Hyperliquid wire types: info requests and responses, exchange actions, websocket messages. Serde only. | `sb-core` |
| `sb-signing` | msgpack action hash, EIP-712 typed data, signer recovery for L1 and user-signed actions. Works on raw JSON so the hash matches the key order the client signed. | none |
| `sb-engine` | The deterministic simulator: accounts, order book view, queue model, matching, fees, funding, margin, liquidations. Uses its own domain types, not wire types. | `sb-core` |
| `sb-feed` | Mainnet websocket and REST client. Turns live data into `MarketEvent`s. Reconnects and resyncs, with a warm standby connection so losing one costs no gap. Can also replay a recording, and record the public feed into hourly files for `shadowbook record` (`archive`). | `sb-core` |
| `sb-server` | HTTP `/info`, `/exchange` and `/ws`. Verifies signatures, maps signer to paper account, calls the engine, proxies pure market-data requests upstream. | all above |
| `sb-recorder` | Flight Recorder: append-only event log and replay. | `sb-engine` |
| `sb-tui` | Telemetry scrubber terminal UI. | `sb-recorder` |
| `shadowbook` | The CLI binary. | all |

## Data flow

```
bot ──HTTP/WS──> sb-server ──commands──> sb-engine <──events── sb-feed <──WS── Hyperliquid mainnet
                     │                       │
                     └──── responses <───────┤
                                             └──> sb-recorder (event log) ──> sb-tui
```

## Request routing

- **Market data** (`meta`, `l2Book`, `allMids`, candles, funding history): served from the feed's cache or proxied upstream unchanged.
- **Account data** (`clearinghouseState`, `openOrders`, `userFills`, `orderStatus`): served from the engine's paper state.
- **IP rate limit**: `/info` and `/exchange` draw on a token bucket per client IP, 1200 weight refilled at 20 per second, with mainnet's weights (`trading-rules.md` 13.1; per-item surcharges are charged after the answer). Past it the answer is mainnet's `429` with the JSON body `null`. Websocket `post` requests and the admin API are not counted.
- **Address rate limit**: actions also draw on mainnet's per-address allowance (`trading-rules.md` 13.2), enforced by the engine so replays agree: `10000 + floor(cumVlm)` requests, a batch of n counting n, cancels up to `min(cap + 100000, 2 × cap)`, and one request per 10 s of exchange time once exhausted. Past it the answer is the whole-request `err` `Too many cumulative requests sent (<used> > <cap>) for cumulative volume traded $<vlm>. ...` (a ccxt capture). Refused requests still count, as mainnet's counter does.
- **Admin API** (`/shadowbook/`): loopback callers only (`403` otherwise) unless `admin_token` is set, in which case every caller needs `Authorization: Bearer <token>` (`401` otherwise).
- **Exchange actions**: the body is parsed into typed actions (any wire-type error, an unknown action type included, is Hyperliquid's plain-text 422), the signature is recovered over the action's canonical re-serialisation, the address is mapped to a paper account (agent wallets resolve to their master), the action is validated with Hyperliquid's own rules, then applied to the engine after the modelled delay. Check order and error strings follow the testnet captures in `docs/compat/testnet-rejections.md`.

## Fill model

- **Taker orders** walk the real book at arrival time and pay taker fees.
- **Resting orders** join the back of the queue at their price level. The queue ahead shrinks when trades print at that price and, by a configurable share, when the level's size drops without a trade (cancels). The order fills, possibly partly, when the queue ahead reaches zero and further volume trades through. Each order also tracks an optimistic and a pessimistic bound. The full rules are in `docs/spec/market-data-measurements.md` section 8.
- **Hidden churn** (rule 3b, issue #39): `bbo` and `l2` levels carry an order count. Orders leaving while the size holds, or joining while it does not grow, mean orders were cancelled and replaced inside one sample. That turnover always moves the optimistic bound and moves the point estimate by a per-coin `churn_share`.
- **Per-coin settings**: `EngineConfig::queue` holds `cancel_share` and `churn_share` per coin; other coins use the global `cancel_share`. Defaults come from `docs/accuracy.md`: BTC 0.8, ETH 0.0, `churn_share` 0 (it did not improve the point estimate on both coins).
- Orders larger than a set share of visible depth are flagged, because the simulation cannot model the market reacting to them.

## Accounts

A paper account is created and funded with a configurable starting balance the first time an address signs an action (`auto_create`) or is named by a user-scoped `/info` request or user websocket subscription (`fund_on_read`, `--no-fund-on-read` to turn it off). Bots such as nofx read their balance before they sign anything, so an address that is only queried must already look funded. A registered agent is never funded: it signs for its master. The server creates the account with an explicit `CreateAccount` command that the engine applies at its own exchange time, so the engine stays clock-free and the command log replays it. Nothing is ever sent to Hyperliquid on a user's behalf.

**Balances: perp dexes and spot** (issue #21). The starting balance goes to the first perp dex. Each builder (HIP-3) dex is its own clearinghouse, as on mainnet (`info.md` 5.1): an account has a separate cross balance per builder dex (`Account::dex_cash`, in that dex's `meta.collateralToken`: USDC on `xyz`, USDH on `flx`), and that dex's positions, margin, liquidations and funding use it alone; `clearinghouseState` with `dex` shows only that dex. Spot is a set of token balances (`Account::spot`) with `entryNtl`; what open spot orders hold (a sell its size of the base token, a buy size × limit price of the quote) is recomputed on every read, never stored. Money moves between them only by `usdClassTransfer` (or the Rust SDK's legacy `spotUser`; USDC between the first dex and spot) and `sendAsset` to the signer's own address (a dex's collateral token between spot and any perp dex), each limited by the source's transfer requirement or free balance. Spot orders use asset id `10000 + pair index` and the `@N` / `PURR/USDC` names; they are checked against the base token's `szDecimals`, 8 price decimals and a 10-quote-token minimum, fill against the mirrored spot book, pay the spot rate in the token received (`feeToken`) and carry `dir` `Buy` / `Sell`. Builder-dex fills scale the rate by `deployerFeeScale` and growth mode (trading-rules 7.4, `policy::market_fee_rate`). Spot metadata comes from `spotMeta` next to `allPerpMetas`, so the feed subscribes a spot book on demand like a perp's.

**Memory is bounded per account** (`EngineConfig::retention`, issue #32). Open orders, positions, balances and leverage settings are kept forever. Closed history is capped: 2000 `historicalOrders` rows, 10000 fills, 10000 funding payments and 30 days of daily volume, which covers what Hyperliquid itself serves (2000 historical orders, the 10000 most recent fills, 15 days in `userFees`). The oldest rows go first, trimmed after each event or command once a list is an eighth over its cap, and reads only ever see the newest `cap` rows. A closed order whose last history row is dropped is forgotten with its cloid, so `orderStatus` then answers `unknownOid`. Pruning depends only on engine state, so replays and restored snapshots prune the same rows; snapshots written before the caps load with the defaults.

**Snapshots.** With `data_dir` set, the engine, the server registry and the portfolio state (the session capital ledger with its per-account volume, and the `portfolio` samples behind `portfolio` and the leaderboard) are written to `snapshot.json` periodically and on shutdown, all read in one engine-task step so they describe the same instant. The portfolio state lives outside the engine, so recordings, checkpoints and byte-exact replay never see it; a snapshot written before it existed loads with the ledger starting again from the restored accounts. The snapshot also saves the next request id: ids never repeat across a restart, so a command still queued at shutdown keeps its id and its result cannot answer a request made after the restart (older snapshots start above the highest id still queued in the engine or the ledger). Writes go to a temporary file that is flushed to disk and then renamed over the old one, so a crash leaves the previous snapshot or the new one, never a torn file. On load the engine applies a feed `Gap` event: the market moved while the server was down, so every resting order's queue estimate is marked as crossing a gap and its fills are tagged `Resync` until the next book sample at its price.

## Flight Recorder

The offline `explain` reader advances from the opening checkpoint in log order.
It joins submissions and command results by request ID, selects order updates
and fills by order ID and reconstructs the queue between updates. Equal exchange
timestamps retain their distinct step numbers. The compact view folds runs of
queue changes, while JSON preserves them. Linked annotations are identified by
ID so the trace can be shared without printing prompt bodies.

Scope groups partial fills for display. Report counts winning and closing fills
before that grouping. It splits the round-trip calculation at each account’s
reset by fill offset, so a reset and a new order can share a timestamp.

`sb-recorder` logs every run (issue #22) and stores bot annotations (issue #24).

**What is recorded.** The runtime task is the only code that touches the engine, and every way into it is a typed `Input`: a market event (feed data or the synthetic clock), a queued command (`submit`), an immediate command (`execute`), and the admin changes `ResetAccount`, `SetMark` and `MoveAccount`. Views get read-only access, so nothing changes the engine without being logged. A session starts with a checkpoint of the whole engine as the run began (after a snapshot load and its restart gap), then one `step` line per input in applied order, carrying the effects it returned (command results, order updates, fills, liquidations, funding, warnings) so a reader can show what happened without replaying. A clean shutdown appends the final state and writes `session.json`. Sessions are listed (and `latest` picks) by the start time in their first header, not by directory name.

**Format.** JSON lines in segment files (`<dir>/<session>/000000.jsonl`, ...); the record kinds are tabled in `crates/sb-recorder/src/format.rs`. JSON lines because a crash can only tear the last line, which the reader drops with a warning; because a recording is readable with `grep` and `jq`; and because the engine already serializes deterministically (ordered maps, decimals as strings), so a checkpoint's text is exactly what the determinism check compares. Lines are handed to the OS after every batch of engine work (they survive a process crash) and synced to disk at checkpoints, rotations and close (they survive a power cut up to the last checkpoint). Segments rotate at `record_segment_mb` (256); the server gzips each closed segment on a background thread (`000000.jsonl.gz`, written to a temporary file, synced and renamed before the plain file goes), while the segment being written stays plain so a live session can be tailed. The reader takes either form and the lines are the same. Idle ticks of the synthetic clock (every 50 ms once a replay has run out) are not written one by one: `Recorder::clock` holds back a tick that caused nothing and writes only the newest one, before the next record of any kind, after a one-second heartbeat of exchange time, or at close. An idle tick only moves time forward, so that one tick replays to the same state (the determinism check compares every checkpoint), and an idle hour is about 3600 lines instead of 72000.

**Sessions.** One per server run, named by its UTC start (`20261121T030800Z`). Recording is on by default whenever a directory is known: `record_dir`, else `<data_dir>/recordings`. A live run therefore records to `./data/recordings`; a replay run (no data dir) records only with `--record <dir>`; `--no-record` turns it off. `GET /shadowbook/recordings` lists sessions and names the one being written; `shadowbook sessions` does the same offline.

**Checkpoints and seeking.** A checkpoint (the whole engine) is written every `record_checkpoint_secs` (60) of exchange time or 20000 steps, and at the start of every segment, so each segment stands alone. `Session::open` indexes checkpoints by byte offset; `Session::engine_at(t)` loads the last checkpoint at or before `t` and applies the steps up to it, so seeking costs at most one checkpoint interval. "The state at `t`" is the state after every step whose resulting engine time is `<= t`. `Session::state_at(t)` wraps it with what a telemetry view needs: per-account equity, cash, withdrawable, margin, positions and open orders, recent fills, the mirrored book of a coin, and the annotations up to `t`.

**Replay.** `Session::replay` (`shadowbook replay <session>`) applies every step to the starting state and compares each step's effects, every later checkpoint and the final state, byte for byte, with the recording. It stops at the first divergence and reports the step, the line and the first differing JSON path.

**Annotations.** `POST /shadowbook/annotate {user, kind, text?, time?, data?, tags?, cloid?, decisionId?, oid?, link?}`, or a websocket `post` of type `annotate`, stores a note in the log at the engine's current position (a note with neither `text` nor `data` is refused with 400). It needs no signature (it is a note on paper trading) and is not behind the admin guard. `time` defaults to engine time. The note is linked to the order that carries its `cloid` (case-insensitive, at once when that order is already placed) or, without one, to the first order of the next order request the account sends after the note (a request already in flight when the note arrives does not count); links are separate `link` records, folded into `Annotation::linked_oids` by the reader. A note from an address the engine did not know when it was taken (an agent approved afterwards) is resolved again when an order comes, and its `link` record carries the master account. A `time` outside the session (before its start, or after the engine's current time) is clamped into it and the asked time kept as `requested_time_ms` in the stored note. `oid` links the note to that order of the account, for bots that log a decision after acting on it (a note naming an order the account does not have stays unlinked). `link: false` stores a note about no order (a decision to wait). `decisionId` is the bot's own key for grouping the notes of one decision. The answer is sent only after the note's line has been handed to the operating system. Without a recording the endpoint answers `409`.

**Scope.** `sb-tui` (`shadowbook scope <session>`, issue #23) opens a session in two passes. `Model::build` replays the log once to collect what the timeline needs: each account's equity, sampled about 2000 times per session and at every fill, liquidation, funding payment and admin change; the fills, merged per order and moment and tagged with their liquidity source (`TAKER`, `LIQ`, or the estimated `QUEUE~` / `CHURN~` of a resting order); liquidations; and the time of every step. The panels at the cursor come from `Session::state_at`; the state remembers its place in the log, so when the cursor moves forward (playback, arrow keys) `Session::advance` applies only the steps in between, and only a move back or far ahead rebuilds from a checkpoint (one checkpoint interval). The server and session reader both use `SessionCapital`. PnL is the change in default perp equity since the opening checkpoint, account creation or last reset, less successful net deposits. Transfers to spot count as outflows, and transfers back count as inflows. Funding payments remain in PnL. Drawdown uses equity less cumulative net deposits. Drawing writes straight into a ratatui buffer through helpers that clip to it, so any terminal size draws (below 80x24 the side panels fold away, below 40x12 it only says so); rendering and key handling are tested with `TestBackend` against `fixtures/sessions/demo`, which `crates/sb-server/tests/demo_session.rs` records through the real server. Scope opens at the end of the session (`App::open`, issue #45): at T+0 a fresh session shows only empty panels, while the end shows every fill and the whole equity trace, and space at the end replays from the start. Bare `shadowbook scope` opens `latest`. `--live` asks `GET /shadowbook/recordings` (whose `dir` is canonicalized, so this works from any directory) for the session being written and reads only what was added whenever its segments grow: `Session::refresh` continues the index where it stopped (a torn last line is simply read again once complete) and `Model::refresh` walks only the new steps, keeping the state at the cursor valid.

## What the measurements decided

These come from `docs/spec/market-data-measurements.md` and `docs/spec/client-compat.md`.

- **The engine is driven by the `l2` diff channel, `bbo` and `trades`.** The default `l2Book` channel only updates about every 12 seconds. `l2` gives 20 levels roughly every half second and `bbo` gives the top of book every block.
- **Cancels dominate the queue.** Trades explain under 5% of the size that leaves a price level; the rest is cancels and re-quotes, and public data cannot say where in the queue they sat. The cancel share is therefore the main accuracy setting, not a detail.
- **Calibration needs no trading.** Any wallet's orders and fills are public, so real makers' orders can be replayed through the estimator and compared with their real fills.
- **Orders wait for the feed.** The public feed runs about 0.3 seconds behind the chain. A paper order is applied to the first book state at or after its modelled arrival time, so replies come slightly later than mainnet's instead of being decided on a stale book. The arrival time is the engine's exchange time plus `latency_ms` (the feed lag and reorder hold, about 450 ms, plus the bot's one-way trip) plus a jitter drawn from the request's hash, the same model for orders, cancels and modifies (`docs/configuration.md`, Latency model).
- **Funding is mirrored, not recomputed.** Each hour the engine applies mainnet's own funding rate and oracle price.
- **Margin is recomputed on every read.** Only cash, position size, entry price, the leverage setting and isolated margin are stored.
- **Accounts are standard mode unless switched.** `userSetAbstraction` (or `--unified-accounts` for every new account) makes an account unified: free spot USDC is swept into the first dex's cross balance after every command and event, and that balance tops up spot USDC before a spot bid, so both sides spend one balance. `spotClearinghouseState` then reports it: USDC `total` adds the account value of every USDC perp dex (mark to market) and `hold` what each keeps back from a transfer. Its cross liquidation check is one pool over the first dex, every USDC builder dex and the spot USDC its orders hold (trading-rules 11.2a). Portfolio margin (borrowing against HYPE, BTC, USDT) is refused, and the 50k actions-per-day cap of unified accounts is not enforced.

## Signer resolution

SDKs choose mainnet or testnet signing by comparing their base URL with the mainnet address, and the choice is not sent in the request. The server recovers the signer both ways. One candidate is the real signer; the other is an address nobody controls, and it is a different random address for every signature. The server picks, in order:

1. a candidate that is a live registered agent (it acts for its master) or already an account (with `fund_on_read` on, every address named by a user-scoped read is one);
2. a candidate that is an agent which expired or was deregistered: the action is refused with `User or API Wallet <address> does not exist.` instead of opening a fresh account for it;
3. a candidate a user-scoped `/info` request or user subscription named (what still matters with `fund_on_read` off);
4. a candidate an earlier action from a still-unknown signer also recovered to. Because the wrong candidate never repeats, an address two signatures share is the signer;
5. otherwise both candidates are unknown, and what happens depends on the action:
   - an action that needs no account (`setReferrer`, `noop`) opens nothing. Both candidates are kept as a *pending* signer with what it asked for (the referral code), and the nonce is recorded for both;
   - anything else (an order, `updateLeverage`, a cancel...) opens the account on the configured `default_source` candidate, because the reply cannot wait. The other candidate is recorded with it, which makes the account *provisional*.

A pending signer or provisional account is settled by the first thing that names one of its candidates: a user-scoped read (`note_user`) or a later action (rule 4). A pending signer is bound to the named address: its account is funded there (by `fund_on_read`, or by the action) and its referral code applied. A provisional account confirmed by a read of its own address, or by a second signature recovering to it, stays where it is. One whose *other* candidate is named is moved there whole: positions, orders, fills, agents, nonces, referral code and builder approvals (`AppState::move_account`; refused if that address already has an account). So ccxt's startup, which signs as mainnet and sends `setReferrer` before any read on the default testnet source, funds no phantom account, and a mainnet-signing bot whose first action is an order trades on a provisional account that its first balance read or second action moves to its own address (issue #37, `crates/sb-server/tests/signer_and_lifecycle.rs`). Only an unknown signer's very first account-changing action can sit on the wrong address, and only until then.

User-signed actions name their chain, so they recover to one address and need none of this; they bind a pending signer of the same address.

Agents follow Hyperliquid's lifecycle (`exchange.md` 7.3). The server's registry, not the engine's agent map, decides who an agent signs for: approving an unnamed agent deregisters the master's previous unnamed one, a named agent replaces the one of the same name, approving the zero address deregisters the agent of that name (the exact mainnet semantics of this are unverified), an agent stops resolving after its `valid_until`, and `DELETE /shadowbook/agents/<address>` deregisters one. Expired and deregistered agents leave `extraAgents` and answer `userRole` as `missing`. The cap of one unnamed and three named agents per account is not enforced.

Like Hyperliquid, the L1 hash covers the action as the server parsed it, not the received text: defaults filled in (`grouping: "na"`), keys in canonical order, unset optional keys dropped, prices and sizes printed canonically (`"50000.0"` -> `"50000"`) and hex in lower case (`L1Action::canonical`). A client that signed non-canonical input therefore recovers to a different address. User-signed actions name their chain; `default_source` is also the network the mirror presents as, and a `hyperliquidChain` naming the other one is refused with Hyperliquid's text.

## Compatibility reality

"Change one URL" is literally true for the official Python SDK. ccxt and the nktkas TypeScript SDK need the HTTP and websocket URLs set. Hummingbot and nofx hardcode Hyperliquid's host and need a patch or a DNS redirect. The default listen address is `127.0.0.1:3001`, which the Python, Rust and Go SDKs already know as their local constant.
