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

For trading bots and AI agents built on Hyperliquid: point them at `localhost` and they trade the live mainnet order book through the same API and SDKs. No real order is ever sent.

![status](https://img.shields.io/badge/status-beta-yellow)
[![ci](https://github.com/DevSingh05/Shadowbook/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/DevSingh05/Shadowbook/actions/workflows/ci.yml)
[![crates.io](https://img.shields.io/crates/v/shadowbook)](https://crates.io/crates/shadowbook)
[![PyPI](https://img.shields.io/pypi/v/shadowbook)](https://pypi.org/project/shadowbook/)
[![Shadowbook MCP server](https://glama.ai/mcp/servers/DevSingh05/Shadowbook/badges/score.svg)](https://glama.ai/mcp/servers/DevSingh05/Shadowbook)
![license](https://img.shields.io/badge/license-MIT-blue)
![rust](https://img.shields.io/badge/built%20with-Rust-b7410e)

</div>

## Quickstart

```sh
pip install "shadowbook[hyperliquid]"   # the binary and the official Python SDK; or: cargo install shadowbook
shadowbook serve                        # live mainnet data on :3001
```

In another terminal, with the same Python:

```python
from eth_account import Account
from hyperliquid.exchange import Exchange
print(Exchange(Account.create(), "http://localhost:3001").market_open("BTC", True, 0.001))
```

```text
{'status': 'ok', 'response': {'type': 'order', 'data': {'statuses': [{'filled': {'totalSz': '0.001', 'avgPx': '59240.0', 'oid': 1}}]}}}
```

A throwaway key, a paper account with 10000 USDC, and a market buy filled against Hyperliquid's real BTC book. The order never left your machine.

![The terminal dashboard on top, the three lines above run below; the fill lands: position 0.001 BTC, fills 1, equity 9,999.97](docs/img/demo.gif)

<sub>Recorded offline on the bundled BTC recording (`shadowbook serve --replay fixtures/ws/BTC.all.jsonl`); `tools/demo/gif.sh` makes it again.</sub>

---

> [!NOTE]
> **It works, and it is still pre-1.0.** The official Python and Rust SDKs, the TypeScript SDK, ccxt, Hummingbot and nofx have each run full paper sessions against it. Trigger orders, cross and isolated margin and liquidations are in. Expect rough edges, wire details that differ from mainnet in places nobody has hit yet, and a queue model checked against about five hours of real maker orders on BTC and SOL, not every market ([accuracy](#accuracy)). Progress is on the [status board](../../issues/27).

## The pitch

```diff
- BASE_URL = "https://api.hyperliquid.xyz"
+ BASE_URL = "http://localhost:3001"
```

For the official Python SDK that is the whole migration. Your bot keeps its code, its SDK and its signing key. It sees the live mainnet order book, trades and funding rates. Its orders never leave your machine.

Other clients need a little more. See [Works with](#works-with).

## Install and run

Every way to get the `shadowbook` binary, all the same program:

- `pip install shadowbook` puts it in a Python environment, with a pytest fixture (Python 3.9+, no Rust). See [Python](#python), below.
- `cargo install shadowbook` builds it from [crates.io](https://crates.io/crates/shadowbook) (Rust 1.90+, [rustup](https://rustup.rs)).
- A prebuilt binary from the [releases](https://github.com/DevSingh05/Shadowbook/releases), for macOS or Linux (glibc 2.28 or newer: Ubuntu 20.04, Debian 10, RHEL 8 and later; release 0.1.0 needs glibc 2.39) on Intel/AMD x86-64 or ARM64. Check it against `SHA256SUMS` from the same release:

  ```sh
  base=https://github.com/DevSingh05/Shadowbook/releases/latest/download
  curl -fsSLO $base/shadowbook-aarch64-apple-darwin -O $base/SHA256SUMS   # or x86_64-apple-darwin, x86_64-unknown-linux-gnu, aarch64-unknown-linux-gnu
  shasum -a 256 -c SHA256SUMS --ignore-missing                            # Linux: sha256sum -c SHA256SUMS --ignore-missing
  chmod +x shadowbook-aarch64-apple-darwin && ./shadowbook-aarch64-apple-darwin --version
  ```
- `tools/install.sh` from a checkout builds with Cargo when it is there. Without Cargo it downloads the release binary for the checkout's version and checks its SHA-256 digest before installing.
- [Docker](#docker), below.

The dashboard, the demo, the compat scripts and the `fixtures/` recordings used in the examples live in the repository, so clone it for those:

```sh
git clone https://github.com/DevSingh05/Shadowbook && cd Shadowbook
tools/install.sh               # skip if `shadowbook` is already installed; add --root DIR to install into DIR/bin
shadowbook serve               # live mainnet data on http://127.0.0.1:3001
```

The [Quickstart](#quickstart) snippet is the whole client side for the official Python SDK; `constants.LOCAL_API_URL` is the same `http://localhost:3001`.

Then watch it live in the terminal dashboard (Node 24+):

```sh
cd tools/json-render-tui && npm ci --ignore-scripts && npm start
```

It shows the mirrored book, your orders with their estimated place in the queue, and every fill with where its liquidity came from. See [Dashboard](#dashboard). Or run the whole thing, bot included, with one command: `tools/demo/demo.sh start`.

To scrub back through a session afterwards:

```sh
shadowbook scope               # the newest session; or: shadowbook scope --live
```

Run it from the directory you started `serve` in: live runs record to `./data/recordings` there. Scope opens at the end of the session, so every fill is on screen; space replays from the start, shift+←/→ jump between fills and notes, `q` quits. For the numbers without the UI (PnL, drawdown, fees, PnL net of fees, round trips with win rate, profit factor and holding time, Sharpe and Sortino ratios of hourly returns, how much volume came from estimated queue fills), run `shadowbook report`, or `shadowbook report --json` in scripts and CI.

A new address gets a paper account with 10000 USDC the first time it signs or reads its balance. No network? `shadowbook serve --replay fixtures/ws/BTC.all.jsonl --record data/recordings` runs against a recording in the checkout. The pip package carries the same one: `shadowbook serve --replay "$(python3 -c 'import shadowbook; print(shadowbook.recording())')"`. Step-by-step guides per client are in [docs/quickstart/](docs/quickstart/).

## Python

```sh
pip install "shadowbook[hyperliquid]"      # the binary, a pytest fixture, and the official SDK
shadowbook serve
```

No Rust needed: the wheel carries the binary for macOS (Apple silicon and Intel) and for Linux on x86-64 and ARM64 with glibc 2.28 or newer. It needs Python 3.9 or newer and pip 20.3 or newer; with an older Python (the one Ubuntu 20.04, Debian 10 and RHEL 8 ship) pip answers `No matching distribution found`, and the release binary is the way in there. Plain `pip install shadowbook` has no dependencies.

The package also starts an exchange for your tests. Each test below gets its own server on a free port, replaying a BTC recording that ships in the wheel: offline, the same prices on every run, stopped when the test ends.

```python
def test_market_buy_fills(shadowbook_clients):
    info, exchange, wallet, address = shadowbook_clients
    order = exchange.market_open("BTC", True, 0.001)
    assert "filled" in order["response"]["data"]["statuses"][0]
    assert info.user_fills(address)[0]["coin"] == "BTC"
```

`shadowbook_url` is the bare URL for any other client, and `with shadowbook.serve() as sb:` does the same outside pytest. Guide: [docs/quickstart/pytest.md](docs/quickstart/pytest.md).

## Docker

```sh
docker build -t shadowbook .
docker run --rm -p 127.0.0.1:3001:3001 -v shadowbook-data:/data shadowbook
```

The server listens on port 3001 (0.0.0.0 inside the container), so SDKs on the host keep using `http://127.0.0.1:3001`. Accounts, orders and Flight Recorder sessions go to `/data`. Keep it on a volume and they survive restarts. Recordings grow while the feed is live. The admin API (`/shadowbook/*`) answers only loopback callers, and requests from the host are not loopback inside the container. Pass `-e SHADOWBOOK_ADMIN_TOKEN=...` to reach it, and send that token as `Authorization: Bearer`.

[`compose.yaml`](compose.yaml) runs Shadowbook next to a bot container. The example bot is the Python SDK end-to-end script; replace it with your own and point it at `http://shadowbook:3001`:

```sh
docker compose up --build --abort-on-container-exit --exit-code-from bot
# offline, on the bundled BTC recording:
docker compose -f compose.yaml -f docker/compose.replay.yaml up --build --abort-on-container-exit --exit-code-from bot
```

## Works with

| Client | Change needed | Server flag | Guide | Tested |
|---|---|---|---|---|
| [Python SDK](https://github.com/hyperliquid-dex/hyperliquid-python-sdk) | Base URL `constants.LOCAL_API_URL` | none | [quickstart](docs/quickstart/python-sdk.md) | 0.24.0, `tools/e2e_python_sdk.py` 37/37 steps (orders, modify, triggers, TP/SL, isolated margin, websocket); 76/76 with `--hip3-coin xyz:XYZ100 --spot-coin @107` against the live feed (2026-12-17, SDK 0.24.1). HIP-3 and HIP-4 coins need a line of setup, see the [quickstart](docs/quickstart/python-sdk.md#hip-3-markets-spot-and-hip-4-outcomes) |
| [Rust SDK](https://github.com/hyperliquid-dex/hyperliquid-rust-sdk) | `BaseUrl::Localhost`; `market_open`/`market_close` refuse non-production URLs, send an IOC limit instead | none | [quickstart](docs/quickstart/rust-sdk.md) | 0.6.0, `tools/compat/rust-sdk` 20/20 steps against the live feed |
| [TypeScript SDK](https://github.com/nktkas/hyperliquid) (nktkas) | `apiUrl` / `url` on the transports, `isTestnet: true` | none | [quickstart](docs/quickstart/ts-sdk.md) | 0.33.3, `tools/compat/ts-sdk` 31/31 steps (HTTP and websocket transports), 27/28 subscriptions |
| [ccxt](https://github.com/ccxt/ccxt) (Python) | Set `urls.api.public`, `urls.api.private` and, for ccxt.pro, `urls.api.ws`; no sandbox mode | `--default-source mainnet` | [quickstart](docs/quickstart/ccxt.md), [compat](docs/compat/ccxt.md) | 4.5.93, 34/34 REST and websocket steps |
| [Freqtrade](https://github.com/freqtrade/freqtrade) | Set `urls.api.public`, `.private` and `.ws` under `exchange.ccxt_config`; run live (`"dry_run": false`), since dry-run never sends orders | `--default-source mainnet` | [quickstart](docs/quickstart/freqtrade.md), [compat](docs/compat/freqtrade.md) | 2026.11 (ccxt 4.5.97), `tools/compat/freqtrade` 18/18 steps live: futures, isolated, leverage 2/3/5, stoploss on exchange (fired), added entry, partial exit, restart, strategy session, funding over an hour |
| [Hummingbot](https://github.com/hummingbot/hummingbot) | 4-line patch so the connector reads `HYPERLIQUID_PERPETUAL_BASE_URL` / `_WS_URL` (or set the two constants in code) | `--default-source mainnet` | [quickstart](docs/quickstart/hummingbot.md), [compat](docs/compat/hummingbot.md) | `3351ada`, connector 12/12 steps; CLI not tested |
| [nofx](https://github.com/NoFxAiOS/nofx) | 3-line patch to read `NOFX_HYPERLIQUID_API_URL`, plus two nofx database flags | none | [quickstart](docs/quickstart/nofx.md), [compat](docs/compat/nofx.md) | `65e9037b`, about 2 h, TP, SL and manual close |
| LLM agents over [MCP](https://modelcontextprotocol.io) (Claude Code, Claude Desktop, any MCP client) | None: run `shadowbook mcp` as the server command, or `shadowbook mcp --http` for clients that connect by URL | none | [quickstart](docs/quickstart/mcp.md), [frameworks](docs/quickstart/mcp-frameworks.md) | 54 tools plus subscribable resources (pushed fill and order updates) and prompts, compact replies, with operator risk limits, perps, spot, builder dexes and HIP-4 prediction markets, batch orders, sub-accounts, vaults, order flow, indicators, an equity curve, a trade journal, read-only challenge status and a leaderboard; `crates/sb-mcp/tests`, `tools/demo/agent_eval.py` scenarios in CI, and ETH and SOL round trips against the live feed |

The signing flag matters because a client pointed at a custom URL decides by itself whether to sign as mainnet or testnet, and Shadowbook has to know which to expect from a new address. Client internals: [docs/spec/client-compat.md](docs/spec/client-compat.md).

### An LLM agent over MCP

Add `shadowbook mcp` to Claude Code, Claude Desktop or any MCP client ([quickstart](docs/quickstart/mcp.md)) and ask in plain words. These are the tool calls behind one request and the server's real replies (the market read trimmed), on the bundled ETH recording:

```text
> buy $100 of ETH with a 2% stop

→ get_market {"coin": "ETH"}
← {"coin": "ETH", "markPx": "1622.7", "bestBid": "1626.3", "bestAsk": "1626.4", "szDecimals": 4, "...": "funding, open interest, 5 levels a side"}

→ place_order {"coin": "ETH", "side": "buy", "size_usd": 100, "stop_loss": "1593.9"}
← {"response": {"status": "ok", "response": {"type": "order", "data": {"statuses": [{"filled": {"totalSz": "0.0614", "avgPx": "1626.4", "oid": 1}}, {"resting": {"oid": 2}}]}}}, "sentPx": "1707.7", "paper": true}

→ get_open_orders {}
← {"orders": [{"oid": 2, "coin": "ETH", "side": "sell", "type": "Stop Market", "px": "1593.9", "sz": "0.0614", "triggerPx": "1593.9", "trigger": "Price below 1593.9", "reduceOnly": true, "time": 1795215810048}], "paper": true}
```

The buy filled at 1626.4 for 0.0614 ETH ($99.86: `size_usd` rounds down to the coin's size step), and the stop-loss leg waits 2% lower as a reduce-only stop market order. The agent can only do what the operator's limits allow (`--max-order-notional`, `--coins`, `--max-leverage` and more). `python3 tools/demo/mcp_transcript.py` prints this transcript against any running server.

## Why this exists

A backtest can tell you how a strategy behaved on yesterday's prices. A testnet can exercise the API. To test what a running bot does with today's liquidity, a delayed cancel, or a lost reply, point the bot at Shadowbook. It recovers the signer from the SDK request, estimates the queue with bounds, and records the run so you can replay the sequence that led to a fill.

### Related projects

| Project | What to try it for |
|---|---|
| [HyPaper](https://github.com/GigabrainGG/HyPaper) | A paper backend that [takes the wallet in the request](https://github.com/GigabrainGG/HyPaper/blob/b054fdd2cea7e1a9f5c5ba03f85a56d74f67f972/src/api/routes/exchange.ts) and [checks limit prices against the mid](https://github.com/GigabrainGG/HyPaper/blob/b054fdd2cea7e1a9f5c5ba03f85a56d74f67f972/src/engine/order.ts). Useful when you control the client and want to skip signing. |
| slick-sim (SlickQuant; the repository is no longer public as of December 2026) | A local exchange simulator with a FIFO matching engine that matched against the front of a price queue. Shadowbook infers the volume ahead from public depth changes and trade prints, then [scores that estimate](docs/accuracy.md) against actual maker fills. |
| [hftbacktest](https://github.com/nkaz001/hftbacktest) | Historical simulations with a choice of [conservative and probability-based queue models](https://github.com/nkaz001/hftbacktest/blob/5f3ec40b2afb764e0fea112f941ed85523ef4e88/hftbacktest/src/backtest/models/queue.rs). Shadowbook's focus is testing a running Hyperliquid client through its HTTP and websocket interfaces. |

For a hosted strategy workflow, [Keel](https://usekeel.io/paper-trading) runs saved rules on a candle schedule and [Senpi HyperSim](https://senpi.ai/resources/learn/ai-trading-simulations-on-hyperliquid) runs agent-built strategies. Those links describe the products' own workflows.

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

## Configuration

Defaults, then a TOML file (`--config`), then flags. The ones you are most likely to touch:

| Flag | TOML key | Default | What it does |
|---|---|---|---|
| `--listen` | `listen` | `127.0.0.1:3001` | The local URL the official SDKs already know (`LOCAL_API_URL` in Python, `BaseUrl::Localhost` in Rust) |
| `--default-source` | `default_source` | `testnet` | Chain a new signer is assumed to sign for. `mainnet` for ccxt and Hummingbot |
| `--starting-balance` | `starting_balance` | `10000` | USDC in a new paper account |
| `--latency-profile` | `latency_profile` | `default` | Latency preset: `colocated`, `default`, `home-wifi` (base 450/530/570 ms after the feed's exchange time, jitter 70/120/220 ms) |
| `--latency-ms` | `latency_ms` | profile's | Override the base modelled latency |
| `--latency-jitter-ms` | `latency_jitter_ms` | profile's | Override the jitter (deterministic, seeded by the request) |
| `--replay` | `[replay] recording` | none | Run offline against a recording instead of mainnet |
| `--data-dir` | `data_dir` | `./data` (live) | Engine snapshots; recordings go to `<data_dir>/recordings` |
| `--record` / `--no-record` | `record_dir` / `record` | on for live runs | Flight Recorder |
| `--no-liquidations` | `liquidations` | on | Liquidate below maintenance margin |
| `--strict-builder` | `strict_builder` | off | Refuse unapproved builder fees, as mainnet does |
| `--no-rate-limit` | `ip_rate_limit` | on | Mainnet's 1200 weight/min IP limit (`429` + `null` past it) |
| `--no-address-rate-limit` | `address_rate_limit` | on | Mainnet's per-address action limit (10000 + 1 per USDC traded, `Too many cumulative requests sent ...` past it) |
| `--admin-token` | `admin_token` | none | Lets non-loopback callers use the admin API |

```toml
# shadowbook.toml: every key optional, unknown keys are an error
listen = "127.0.0.1:3001"
default_source = "mainnet"
starting_balance = "50000"
```

The admin API under `/shadowbook/` (health, accounts, funding, prop-firm challenge rules, agents, mark override, event stream, recordings) answers loopback callers only unless a token is set. Every key and flag with its default: [docs/configuration.md](docs/configuration.md), or `shadowbook serve --help`.

For a prop-firm style challenge, `curl localhost:3001/shadowbook/accounts/<addr>/rules -H 'content-type: application/json' -d '{"maxDailyLoss":"500","maxDrawdown":"1000","profitTarget":"800"}'` sets the limits; a breach closes the account's positions and locks it to reduce-only orders, and a `GET` on the same path shows equity, peak, the breach and whether the target was reached.

## Break it on purpose

**Your bot tried to buy BTC and got a 502. Should it retry?** Run the same order against two local failure modes. One server refuses it. The other fills it and loses the reply. The [example](packaging/pypi/src/shadowbook/demo.py) checks the order by client ID before deciding whether to retry.

Run the offline example with the Python package and its SDK extra. Both paper exchanges start locally and stop automatically.

```sh
python3 -m pip install -U "shadowbook[hyperliquid]>=0.1.2"
python3 -m shadowbook.demo
```

```text
Fault       HTTP  Lookup    Decision     Result
refuse      502   missing   retry once   1 fill   0.001 BTC
lostReply   502   filled    skip retry   1 fill   0.001 BTC
```

The local clock is paused after the simulated failure. On a live connection a request might still be in flight when you check.


Mainnet drops websockets and answers `429` or `502` now and then. Testnet cannot do that on demand; Shadowbook can, so a bot's retry and reconnect code gets exercised before it matters:

```sh
shadowbook serve --chaos-ws-drop-secs 120 --chaos-http-error-rate 0.02 --chaos-lost-reply-rate 0.01
curl -X POST localhost:3001/shadowbook/chaos/drop-websockets      # drop every websocket now
curl -X POST localhost:3001/shadowbook/chaos -d '{"httpErrorRate":0.1}' -H 'content-type: application/json'
```

- `--chaos-http-error-rate`: that share of `/info` and `/exchange` requests gets `429` (body `null`, as mainnet) or `502`, unprocessed.
- `--chaos-lost-reply-rate`: that share of `/exchange` requests is carried out but answered `502`, the case where a bot cannot tell if its order went in. Bots that simply resend place duplicates.
- `--chaos-ws-drop-secs`: each websocket is cut without a close frame after a random 0.5x to 1.5x of this many seconds.

For example, the official Python SDK (0.24) does not reconnect: after one drop its websocket thread exits and subscriptions go quiet with only an `ERROR:websocket: Connection to remote host was lost` log line. Faults never reach the engine, so recordings and replays are unaffected. `GET /shadowbook/chaos` shows the settings and counts.

## Flight Recorder

**Why did order 3 fill?** From a repository checkout, trace a 0.1 BTC order on the sample session. With a pip install, [record and explain your own order](docs/quickstart/pytest.md#explain-a-paper-order) in a few lines.

```sh
shadowbook explain fixtures/sessions/demo --oid 3
```

The order reached the book after 200 ms. Its first fill came 51.785 seconds after submission. Ten pieces added up to 0.1 BTC with 0.888925 USDC in fees. Add `--json` for each queue change, its bounds and the underlying session step. [How to read the trace](docs/configuration.md#explaining-an-order).

On this session’s first account, 11 of 12 closing fills had positive gross realized PnL. Those fills belonged to two round trips. Only one round trip made money after fees, and total PnL was −12.41159 USDC.


Every run is logged: what the market did, what the bot asked for, what filled. The engine is deterministic, so a recording replays to exactly the same state.

```sh
shadowbook serve --record rec/       # live runs record to ./data/recordings by default
shadowbook sessions --dir rec/
shadowbook replay latest --dir rec/  # re-runs the log; exits 1 at the first divergence
```

That log is of one run. To collect market data to test on later, `shadowbook record BTC ETH --out data/markets` records the public feed for hours or days into one compressed file per coin per hour, and `shadowbook serve --replay data/markets --from 2026-12-17T14:00:00Z --to 2026-12-17T16:00:00Z` replays any window of it, gaps included ([recording quickstart](docs/quickstart/recording.md)).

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

## Dashboard

![Shadowbook terminal showing a BTC replay, trade markers, the depth ladder, and two resting orders with queue bounds](docs/img/dashboard.png)


`tools/json-render-tui` is a terminal dashboard for a running server, built with [`@json-render/tui`](https://github.com/vercel-labs/json-render). It reads the same API a bot does, once a second, and redraws.

```sh
cd tools/json-render-tui && npm ci --ignore-scripts && npm start      # SB_URL=http://host:port for another server
```

| Tab | Shows |
|---|---|
| Overview | Mid price, equity, PnL and fills as large numbers; a liquidity heat strip; the price with your fills and orders on it; the book ladder; open orders with a queue bar |
| Order book | 20 levels a side, a depth chart, imbalance, spread history |
| Fills | Queue fills against book-walk fills, the trade tape, every fill |
| Accounts | Every paper account; pick one and the dashboard follows it |
| Leaderboard | Every account ranked by PnL, ROI, volume or value over a day, week, month or all time, with a profit and loss bar each; pick one and Account detail shows it |
| Account detail | One account's equity and PnL curves from `portfolio`, its rank, positions, open orders and fills on every coin, and its [challenge rules](#configuration) with how much of each limit is used |
| Health & chaos | Feed status and both upstream connections, gaps, the recording, every fault injection setting with its count, and the [fault injection](#break-it-on-purpose) buttons |
| Customize | Which metrics the Overview shows |

`←` `→` switch tabs; `Tab` then `←` `→` switches coin (BTC, ETH, SOL by default), or the window and sort on Leaderboard and Account detail. In a table, `↑` `↓` then `Enter` picks an account.

![Leaderboard tab: 24 paper accounts ranked by all-time PnL beside a bar per account, profit right and loss left](docs/img/dashboard-leaderboard.png)

![Account detail tab: equity and PnL curves, a challenge locked after breaking its max daily loss, and positions, orders and fills on two coins](docs/img/dashboard-account.png)

Both are drawn from the dashboard's test fixtures, not a live session: `FIXTURE_BOTS=20 node --import ./test/market.mjs app.ts --headless leaderboard --html` writes the frame as HTML for a browser to screenshot.

Each resting order shows `ahead~ 2.555 of 16.4 BTC`: of the size at its price, how much the engine estimates is in front of it. That is the queue model on screen, and it is an estimate (see [Accuracy](#accuracy)). The shaded band spans the queue bounds and the vertical line marks the estimate. The numbers come from `GET /shadowbook/accounts/<addr>/queue`. Both dashboards, `scope` and `report` exclude net deposits from session PnL.

`tools/demo/demo.sh` wraps the rest: `start` (server, a demo bot on three coins, this dashboard and a web one), `replay`, `backtest` (a repeatable run on the [strategy clock](tools/demo/README.md#drive-another-python-strategy)) and `recorded` (that recording at a speed you can watch). Details in [tools/demo](tools/demo/) and [tools/json-render-tui](tools/json-render-tui/).

## Scope

`shadowbook scope` scrubs through a session like race telemetry: the equity trace with fills marked on it, positions, open orders, fills with where their liquidity came from, the mirrored book at the cursor, and the agent's notes up to it. The timeline along the bottom marks decisions, fills and liquidations like laps over the density of the tape.

```sh
shadowbook scope fixtures/sessions/demo   # the demo session in this repository
shadowbook scope latest --dir rec/
shadowbook scope --live                   # follow what a local server is recording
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

- **One server, thousands of bots.** On a laptop, one server handled 2000 bots trading and subscribed at once: about 8000 requests a second, 1.5 cores and 0.7 GB, with no errors. Up to 1000 bots, `/info` stayed under 15 ms at p99. See [docs/performance.md](docs/performance.md) and `tools/bench`.
- **Built for bots that decide in seconds or minutes.** Sub-100ms market making and arbitrage cannot be simulated honestly from public data, so Shadowbook does not try.
- **Queue position is an estimate on the public feed.** Hyperliquid's public feed shows total size per price level, not individual orders. Shadowbook infers the queue; see [Accuracy](#accuracy) for how far off it is. With `--order-level-url` pointed at a node's `order_book_server`, it counts the real orders ahead instead. That mode was measured on a public node dataset, not yet against a live node.
- **Your orders do not move the market.** Paper takers share the remaining depth at each price. An unchanged book or best quote cannot refill it. Growth adds new size, and shrinkage (including trade prints) retires simulated consumption first. A price leaving the visible book or a feed gap clears that memory. Nobody reacts to a paper order. Large orders still raise a warning.
- **A replay knows only its recording.** `candleSnapshot` and `fundingHistory` are built from what has been replayed so far, on the replay clock, so history starts where the recording does. Websocket recordings have no funding settlements: the engine computes hourly funding from the replayed book instead (`replay_funding`, trading-rules 8.5a), and no recording keeps the funding premium (it reads `0.0`). See [configuration](docs/configuration.md#replay-table).
- **Optional depth stress test.** With `--impact-share 0.25`, an order larger than 25% of visible opposite depth can take only 75% of each remaining level, rounded down to whole lots and still subject to its limit. The haircut lasts one walk. Recordings tag those fills `modelled`, and scope shows `IMPACT~`. This is an uncalibrated scenario, off by default. The SDK wire format stays unchanged.

## Accuracy

By default a market order walks the mirrored book as it stands when the order lands. What is estimated is **when a resting limit order fills**, because the public feed shows only the total size at each price, not the orders in it. Shadowbook keeps a queue position for each paper order and moves it with trades and level changes. Fills that come from this model are marked `QUEUE~` in `scope`.

To measure it, `sb-calibrate` follows the real orders of market-making wallets, places a paper twin beside each one, and compares the two ([docs/accuracy.md](docs/accuracy.md)). **The strongest evidence is for slower BTC makers.** In a short [December holdout](docs/accuracy.md#december-holdout), BTC and ETH both lost to always predicting no fill. ETH had 24 errors in 138 orders versus 6 for that baseline. Treat ETH touch fills as especially uncertain. The public feed hides queue order and which makers paid for priority. Assuming every ETH order paid produced 31 false fills. SOL had only 13 holdout orders, too few for a conclusion.

The longer BTC study from 2026-11-21, with no tuning on those orders, gives more context.

| | Slower makers (ranked 6-10) | Fastest makers (top 5) |
|---|---|---|
| Orders scored | 19,740 | 35,098 |
| Median order life | 2.8 s | 0.4 s |
| Real fill rate / Shadowbook's | 3.2 % / 3.4 % | 10.0 % / 3.5 % |
| Fill or no fill wrong | 1.4 % | 8.8 % |
| Real fill inside the model's optimistic-to-pessimistic bounds | 99.1 % | 95.0 % |
| Fills that time priority can't explain (priority fee) | 0-13 % per wallet | 17-45 % per wallet |

Read it honestly:

- **Slower BTC makers had similar aggregate fill rates.** Against slower makers, the closest thing in the data to a bot resting orders for seconds or minutes, the model's fill rate is within 0.2 points of reality. At the best price it is slightly optimistic (6.5 % vs 5.4 %).
- **Some fast makers can jump the queue.** They can pay Hyperliquid's priority fee, which lets an order placed in the last 400 ms jump the queue at its price. A paper order pays no fee, so it waits behind them, as it would on mainnet. Send the fee yourself (`"grouping": {"p": N}` on ALO orders) and Shadowbook moves your order ahead of what joined its level in the last 400 ms, without charging it, since mainnet takes the fee from staked HYPE.
- **Narrow sample.** About an hour or two per run, a handful of wallets, BTC, ETH and SOL only. Differences under about 0.3 points are noise.

The per-coin settings from the first run (BTC `cancel_share` 0.8, ETH 0.0) ship as the defaults; later runs did not justify moving them.

**Order-level data.** If you run a Hyperliquid node, `--order-level-url ws://<node>` takes market data from its [`order_book_server`](https://github.com/hyperliquid-dex/order_book_server) and counts the real orders ahead of each paper order. On twenty minutes of BTC from a public node dataset, counting cut the wrong fill/no-fill calls at the touch from 175 to 62 of 10,811 orders (all orders: 237 to 67 of 47,683). See [order-level data](docs/accuracy.md#order-level-data) for what that test does and does not show.

## Roadmap

Shipped, as of 0.1.2:

| Milestone | What landed |
|---|---|
| **M1** API mirror and fills | `/info`, `/exchange`, websocket, signature recovery, queue-based fills, fees, funding |
| **M2** Margin and calibration | Cross and isolated margin, liquidations, trigger orders, live-vs-simulated error report |
| **M3** Flight Recorder | Event log, deterministic replay, telemetry TUI |
| **M4** Launch | Releases on GitHub, crates.io and PyPI, the MCP server, quickstarts for each client in [Works with](#works-with) |

Next:

- Binaries for Alpine and other musl systems. Today those need Docker or a build from source.
- The exact rejection strings mainnet returns, captured with signed testnet requests ([#29](../../issues/29)).
- A 24-hour run of `shadowbook record`, to measure it over a full day ([#50](../../issues/50)).

Work is tracked in the [issues](../../issues). The design is in [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) and the API specification the mirror is built from lives in [docs/spec/](docs/spec/).

## Links

- MCP server: `shadowbook mcp` ([quickstart](docs/quickstart/mcp.md))
- MCP Registry name: `mcp-name: io.github.DevSingh05/shadowbook`
- Releases and checksums: [GitHub releases](https://github.com/DevSingh05/Shadowbook/releases); how they are made: [docs/release.md](docs/release.md)

## Contributing

The most useful report is a request Shadowbook answers differently from mainnet: open a [Differs from mainnet](https://github.com/DevSingh05/Shadowbook/issues/new?template=differs_from_mainnet.yml) issue with the public `/info` read that shows it. Code is welcome too. [CONTRIBUTING.md](CONTRIBUTING.md) covers setup, `tools/check.sh`, the test, spec and changelog rule, and how to prove mainnet behaviour without signing anything there. Questions go to [Discussions](https://github.com/DevSingh05/Shadowbook/discussions), vulnerabilities to a private report ([SECURITY.md](SECURITY.md)). Everyone follows the [Code of Conduct](CODE_OF_CONDUCT.md).

## Not affiliated

Shadowbook is an independent project. It is not affiliated with or endorsed by Hyperliquid. It only reads public market data and never places orders on your behalf.

## License

[MIT](LICENSE)
