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
| `sb-types` | Hyperliquid wire types: info requests and responses, exchange actions, websocket messages. Serde only, no logic. | none |
| `sb-signing` | msgpack action hash, EIP-712 typed data, signer recovery for L1 and user-signed actions. | `sb-types` |
| `sb-engine` | The deterministic simulator: accounts, order book view, queue model, matching, fees, funding, margin, liquidations. | `sb-types` |
| `sb-feed` | Mainnet websocket and REST client. Turns live data into engine events. Reconnects and resyncs. | `sb-types` |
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
- **Resting orders** join the back of the queue at their price level. The queue ahead shrinks when trades print at that price and, by a configurable share, when the level's size drops without a trade (cancels). The order fills, possibly partly, when the queue ahead reaches zero and further volume trades through.
- Orders larger than a set share of visible depth are flagged, because the simulation cannot model the market reacting to them.

## Accounts

A paper account is created the first time an address is seen and funded with a configurable starting balance. Nothing is ever sent to Hyperliquid on a user's behalf.
