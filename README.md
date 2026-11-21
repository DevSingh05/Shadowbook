<div align="center">

```
 ███████╗██╗  ██╗ █████╗ ██████╗  ██████╗ ██╗    ██╗██████╗  ██████╗  ██████╗ ██╗  ██╗
 ██╔════╝██║  ██║██╔══██╗██╔══██╗██╔═══██╗██║    ██║██╔══██╗██╔═══██╗██╔═══██╗██║ ██╔╝
 ███████╗███████║███████║██║  ██║██║   ██║██║ █╗ ██║██████╔╝██║   ██║██║   ██║█████╔╝
 ╚════██║██╔══██║██╔══██║██║  ██║██║   ██║██║███╗██║██╔══██╗██║   ██║██║   ██║██╔═██╗
 ███████║██║  ██║██║  ██║██████╔╝╚██████╔╝╚███╔███╔╝██████╔╝╚██████╔╝╚██████╔╝██║  ██╗
 ╚══════╝╚═╝  ╚═╝╚═╝  ╚═╝╚═════╝  ╚═════╝  ╚══╝╚══╝ ╚═════╝  ╚═════╝  ╚═════╝ ╚═╝  ╚═╝
```

**Real market. Fake money. One URL.**

A paper exchange that answers like Hyperliquid, so your bot can lose imaginary money first.

![status](https://img.shields.io/badge/status-early%20development-orange)
![license](https://img.shields.io/badge/license-MIT-blue)
![rust](https://img.shields.io/badge/built%20with-Rust-b7410e)
![CI](https://github.com/DevSingh05/Shadowbook/actions/workflows/ci.yml/badge.svg)

</div>

---

> [!WARNING]
> **Early and unfinished.** The official Python SDK can run a full paper session against it today. No liquidations, stop orders or isolated margin yet, the queue model is uncalibrated, and only one client has been tested. Follow the [status board](../../issues/27) for progress.

## The pitch

```diff
- BASE_URL = "https://api.hyperliquid.xyz"
+ BASE_URL = "http://localhost:3001"
```

For the official Python SDK that is the whole migration. Your bot keeps its code, its SDK and its signing key. It sees the live mainnet order book, trades and funding rates. Its orders never leave your machine.

Other clients need a little more: ccxt and the TypeScript SDK have a second URL for the websocket, and Hummingbot and nofx hardcode Hyperliquid's address and need a small patch. Details are in [docs/spec/client-compat.md](docs/spec/client-compat.md).

## Why this exists

There are three ways to test a Hyperliquid bot today, and each one is bad in its own way.

| | Market looks real | Fills are realistic | Costs nothing | Works with your existing bot |
|---|:---:|:---:|:---:|:---:|
| Backtest | past only | ✗ | ✓ | ✗ |
| Testnet | ✗ | ✗ | ✓ | ✓ |
| Mainnet with small size | ✓ | ✓ | ✗ | ✓ |
| **Shadowbook** | ✓ | estimated, with published error | ✓ | ✓ |

## How it works

```
                    ┌──────────────────────────────────────────┐
  your bot ────────▶│  Shadowbook                              │
  (unmodified)      │                                          │
   /info            │   ┌──────────┐      ┌────────────────┐   │       Hyperliquid
   /exchange  ◀────▶│   │  API     │◀────▶│  Simulation    │◀──┼────── mainnet
   /ws              │   │  mirror  │      │  engine        │   │  live book, trades,
                    │   └──────────┘      └───────┬────────┘   │  funding (read-only)
                    │                             │            │
                    │                     ┌───────▼────────┐   │
                    │                     │ Flight Recorder│   │
                    │                     └────────────────┘   │
                    └──────────────────────────────────────────┘
```

- **Taker orders** walk the real book at the moment they arrive and pay real taker fees.
- **Limit orders** join the back of the real queue at their price. They fill, sometimes only partly, as real trades eat through the orders ahead of them.
- **Funding** is charged every hour at the real rate.
- **Liquidations** follow Hyperliquid's margin rules against the real mark price.
- **Latency is modelled, not minimised.** Orders are held for a realistic delay, because a simulator that is faster than mainnet lies just as much as a slow one.

## Run it

```sh
cargo run -p shadowbook -- serve                 # live mainnet data on http://127.0.0.1:3001
cargo run -p shadowbook -- serve --replay fixtures/ws/BTC.all.jsonl --replay-pace fast   # offline
```

`127.0.0.1:3001` is the local URL the official SDKs already know (`constants.LOCAL_API_URL` in Python, `BaseUrl::Localhost` in Rust). An address that signs for the first time gets a paper account with 10000 USDC. `shadowbook serve --help` lists every setting, the TOML config keys and the admin API under `/shadowbook/` (health, accounts, agents, event stream), which answers only loopback callers unless `--admin-token` is set. `/info` and `/exchange` apply mainnet's IP rate limit (1200 weight a minute, `429` with a `null` body past it; `--no-rate-limit` turns it off).

`tools/e2e_python_sdk.py --base-url http://127.0.0.1:3001` drives a full session with the unmodified official Python SDK (leverage, market open, resting order, modify, cancel, fills, websocket, close) against a throwaway key.

## Flight Recorder

Every run is logged as a stream of events: what the market did, what the bot asked for, what filled. The simulation core is deterministic, so a recording replays to exactly the same result.

The plan is a terminal UI that scrubs through a session like race telemetry, so you can stop on the exact tick where a strategy went wrong and see the book, the position and the decision side by side.

## Honest limits

- **Built for bots that decide in seconds or minutes.** Sub-100ms market making and arbitrage cannot be simulated honestly from public data, so Shadowbook does not try.
- **Queue position is an estimate.** Hyperliquid's public feed shows total size per price level, not individual orders. Shadowbook infers the queue, and a calibration harness will publish how far its fills drift from real ones.
- **Your orders do not move the market.** Nobody reacts to a paper order. Orders that are large relative to visible depth get flagged.

## Roadmap

| Milestone | What lands |
|---|---|
| **M1** API mirror and fills | `/info`, `/exchange`, websocket, signature recovery, queue-based fills, fees, funding |
| **M2** Margin and calibration | Cross and isolated margin, liquidations, trigger orders, live-vs-simulated error report |
| **M3** Flight Recorder | Event log, deterministic replay, telemetry TUI |
| **M4** Launch | Install script, quickstarts for the python SDK, ccxt, Hummingbot and nofx |

Work is tracked in the [issues](../../issues). The design is in [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) and the API specification the mirror is built from lives in [docs/spec/](docs/spec/).

## Not affiliated

Shadowbook is an independent project. It is not affiliated with or endorsed by Hyperliquid. It only reads public market data and never places orders on your behalf.

## License

[MIT](LICENSE)
