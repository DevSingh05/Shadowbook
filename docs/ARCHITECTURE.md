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
| `sb-feed` | Mainnet websocket and REST client. Turns live data into `MarketEvent`s. Reconnects and resyncs. Can also replay a recording. | `sb-core` |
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
- **Exchange actions**: signature recovered to an address, address mapped to a paper account (agent wallets resolve to their master), action validated with Hyperliquid's own rules, then applied to the engine after the modelled delay.

## Fill model

- **Taker orders** walk the real book at arrival time and pay taker fees.
- **Resting orders** join the back of the queue at their price level. The queue ahead shrinks when trades print at that price and, by a configurable share, when the level's size drops without a trade (cancels). The order fills, possibly partly, when the queue ahead reaches zero and further volume trades through. Each order also tracks an optimistic and a pessimistic bound. The full rules are in `docs/spec/market-data-measurements.md` section 8.
- Orders larger than a set share of visible depth are flagged, because the simulation cannot model the market reacting to them.

## Accounts

A paper account is created the first time an address is seen and funded with a configurable starting balance. Nothing is ever sent to Hyperliquid on a user's behalf.

## What the measurements decided

These come from `docs/spec/market-data-measurements.md` and `docs/spec/client-compat.md`.

- **The engine is driven by the `l2` diff channel, `bbo` and `trades`.** The default `l2Book` channel only updates about every 12 seconds. `l2` gives 20 levels roughly every half second and `bbo` gives the top of book every block.
- **Cancels dominate the queue.** Trades explain under 5% of the size that leaves a price level; the rest is cancels and re-quotes, and public data cannot say where in the queue they sat. The cancel share is therefore the main accuracy setting, not a detail.
- **Calibration needs no trading.** Any wallet's orders and fills are public, so real makers' orders can be replayed through the estimator and compared with their real fills.
- **Orders wait for the feed.** The public feed runs about 0.3 seconds behind the chain. A paper order is applied to the first book state at or after its modelled arrival time, so replies come slightly later than mainnet's instead of being decided on a stale book.
- **Funding is mirrored, not recomputed.** Each hour the engine applies mainnet's own funding rate and oracle price.
- **Margin is recomputed on every read.** Only cash, position size, entry price, the leverage setting and isolated margin are stored.
- **Accounts are standard mode**, not unified or portfolio margin.

## Signer resolution

SDKs choose mainnet or testnet signing by comparing their base URL with the mainnet address, and the choice is not sent in the request. The server recovers the signer both ways and picks, in order: an address that is already a known account or registered agent; an address already seen in a user-scoped `/info` request; the configured default.

## Compatibility reality

"Change one URL" is literally true for the official Python SDK. ccxt and the nktkas TypeScript SDK need the HTTP and websocket URLs set. Hummingbot and nofx hardcode Hyperliquid's host and need a patch or a DNS redirect. The default listen address is `127.0.0.1:3001`, which the Python, Rust and Go SDKs already know as their local constant.
