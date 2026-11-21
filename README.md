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

Every run is logged: what the market did, what the bot asked for, what filled. The engine is deterministic, so a recording replays to exactly the same state.

```sh
cargo run -p shadowbook -- serve --record rec/      # live runs record to ./data/recordings by default
cargo run -p shadowbook -- sessions --dir rec/
cargo run -p shadowbook -- replay latest --dir rec/ # re-runs the log; exits 1 at the first divergence
```

Bots can pin their reasoning to the tape. A note with a `cloid` is linked to the order carrying it (at once if that order is already placed); without one, to the next order request the address sends after the note:

```sh
curl -s localhost:3001/shadowbook/annotate -H 'content-type: application/json' -d '{
  "user": "0xYourAddress", "kind": "decision", "text": "bid 0.001 BTC at 95000",
  "data": {"rsi": 28}, "tags": ["llm"], "cloid": "0x000000000000000000000000000000ab"}'
```

```python
requests.post(f"{base_url}/shadowbook/annotate", json={
    "user": wallet.address, "kind": "prompt", "text": prompt, "decisionId": "d-17"})
```

`kind` is `observation`, `prompt`, `response`, `decision` or `note`; `time` defaults to engine time. Over the websocket, send a `post` request of type `annotate` with the same payload. `tools/annotate_order.py` places an order with the Python SDK and annotates it.

## Scope

`shadowbook scope` scrubs through a session like race telemetry: the equity trace with fills marked on it, positions, open orders, fills with where their liquidity came from, the mirrored book at the cursor, and the agent's notes up to it. The timeline along the bottom marks decisions, fills and liquidations like laps over the density of the tape.

```sh
cargo run -p shadowbook -- scope fixtures/sessions/demo   # the demo session in this repository
cargo run -p shadowbook -- scope latest --dir rec/
cargo run -p shadowbook -- scope --live                   # follow what a local server is recording
```

```text
 ◣ SHADOWBOOK SCOPE │ BTC │ T+2:20.0 / 3:10.1 │ ❚❚ 1× │ 23:05:47.2Z │ demo           EQUITY 9,976.26  PnL -23.74 -0.24%
▌ EQUITY  0x4d9b…2366 ─────────────────── high 10,000.34  low 9,974.26 ─  POSITIONS ──────────────────────────────── 1 ─
 10,002.43┤                                            │                  COIN       SIZE     ENTRY      uPnL       LIQ
 10,000.00┤▲┄┄┄┄┄┄┄┄┄┄┄┄⢀⣀⣀⡀▼▼⢦⣀⣀⣶⡀┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄│┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄   BTC    -0.20000  59,175.0     +1.90 107,700.6
          ┤             ⢸  ⢹⡇     ⢧⣰⣆                  │
          ┤            ⢀⡞  ⠈⠁       ⠘⠒⡆                │                  ORDERS ─────────────────────────────────── 1 ─
          ┤⢀⡼⠉⠉⢳⢀⣀  ⢀⣀⣸⠉              ⠓⠒⢲              │                  SIDE TYPE         PRICE     SIZE    AHEAD~
          ┤    ⠸⠼⠸⡄ ⡼ ⠉                 ⠸⠤⠤⠤⠤⡄         │                  BUY  LIMIT     59,100.0  0.20000         ? RO
          ┤       ⠉⠉⠁                        ⠳⢤        │       ⢀▲⣀⣀⣀⣀⣀⣀
          ┤                                   ⢸        │       ⣸
          ┤                                   ⢸        │      ⡏⠁          BOOK  BTC ──────────────────── mark 59,165.5 ─
          ┤                                   ⢸        │     ⢀⡇              59,168.0   0.33802 █▋
          ┤                                   ▼⠒⠒⠒▼⡆   │    ⢸⠉               59,167.0   0.28907 █▍
          ┤                                        ⡇ ⡞⠉⡇  9,976.26           59,166.0   1.83801 ████████▊
          ┤                                        ⠉⠉⠁ ⠉⠉⠹⣄⡏             ┈┈ 59,165.50  spread 1.0 · 0.17 bp ┈┈┈┈┈┈┈┈┈┈┈┈
  9,972.18┤                                            │                     59,165.0   4.80852 ███████████████████████
 FILLS ───────────────────────────────── 7/8  ~ = estimated queue fill ─     59,164.0   0.59166 ██▉
        T+ SIDE     PRICE     SIZE SOURCE      PnL    FEE DIR                59,163.0   1.26805 ██████▏
▸   2:06.5 SELL  59,175.0  0.20000 TAKER         —   5.33 Open Short
    1:53.4 SELL  59,191.0  0.20000 TAKER     -8.80   5.33 Close Long      AGENT ────────────────────────────────── 9/9 ─
    0:58.7 SELL  59,262.0  0.03949 QUEUE~    +1.07   0.35 Close Long     ▌◆ DECISION T+2:06.3 d-3                → oid 6
    0:55.4 SELL  59,262.0  0.01533 QUEUE~    +0.41   0.14 Close Long     ▌ SELL 0.2 BTC IOC; resting bid 0.2 at 59,100
    0:55.2 SELL  59,262.0  0.00017 QUEUE~     0.00   0.00 Close Long     ▌ to cover.
    0:54.5 SELL  59,262.0  0.04501 QUEUE~    +1.22   0.40 Close Long     ▌ cover 59100 · side sell · size 0.2
    0:02.3 BUY   59,235.0  0.30000 TAKER         —   8.00 Open Long
                                                                         ▌‹ RESPONSE T+2:06.3 d-3                → oid 6
                                                                         ▌ Short 0.2 into the breakdown; cover
                                                                         ▌ passively at 59,100.
                                                                         ▌ confidence 0.64 · model demo-llm

 TIMELINE ───────────────────────────────────────────────────────────────── ◆ decision  ‹› llm  ▲▼ fill  ✕ liquidation ─
 AGENT  ◆                                ·                        ◆              ◆       │
 FILLS ─▲──────────────────────────────▼─▼───────────────────────────────▼───────▼───────│────────────────▲────────────
 TAPE  ▆▅▆▆▅▄▅▄▆▆▆▅▆▆▅▅▅█▆▇▆▅▅▆██▅▆▅▅▇▇▇▅▆▆▇▄▅▇▄▆▆▆▆▆▆▆▇▅▆▆▆▄▅▇▆▆▅▆▅▅▆▆▇▅▆▆▆▆▆▅▅▅▅▆▆▅▆▆▅▅▇▅▅▅▆▇▆▆▆▄█▆▆▇▆█▆▇▆▅▅▅█▆▇▆▆▇▆▆
       ╵0:00            ╵0:30             ╵1:00             ╵1:30            ╵2:00       ▲ 2:20.0                ╵3:00
 acct 0x4d9b…2366 (1/2) · 8 fills · 9 notes    ␣ play  ←→ step  ⇧←→ jump  [ ] speed  tab panel  a acct  ? help  q quit
```

The demo above: the bot asks a model, buys 0.3 BTC as taker, rests a stop below and a take-profit offer above. The offer fills from the estimated queue (`QUEUE~`: modelled from the mirrored book, not observed), the stop fires on the way down, and the bot shorts the breakdown. PnL is coloured like timing sectors: purple for the best so far, green when up, yellow when down. Keys: space plays, arrows step, shift+arrows jump between fills and notes, `[` `]` set the speed, `/` jumps to a time, `?` lists the rest. Below 80x24 the side panels fold away.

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
