# nofx on Shadowbook

Tested 2026-11-21 with nofx `65e9037b` (branch `dev`, the commit `docs/spec/client-compat.md` describes) against Shadowbook `c134f29` plus the uncommitted `fund_on_read` work in the tree at the time, in live mode. The first run (Shadowbook `7affdf9`, before trigger orders) is summarised at the end. nofx is AGPL. Nothing from it is copied here: this page describes its behaviour and ships a patch file to apply to your own checkout.

## Result

nofx trades on Shadowbook end to end. It reads the auto-funded account, sets leverage, opens a BTC long with an IOC order (builder fee attached), places its stop-loss and take-profit as trigger orders, holds the position across cycles, and the position ends through each of the three exits:

| Exit | Trader | What happened |
|---|---|---|
| Take-profit fired | `sb-nofx` | Held 1h46m (35 AI cycles). BTC rallied through the TP at 58008. The TP filled, Shadowbook cancelled the SL, and nofx's fill sync recorded the full close (PnL +3.10) |
| Stop-loss fired | `sb-nofx-stop` | `POST /shadowbook/mark` pushed BTC's mark below the SL. The SL filled at the real book, the TP was cancelled, nofx synced the close and its next cycle showed `Positions: 0` |
| nofx closes | `sb-nofx-t3` | Held one cycle with SL/TP resting, then closed through nofx's `POST /api/traders/:id/close-position`. That is the same `CloseLong` call the AI path makes. The IOC filled, nofx's follow-up `openOrders` read came back `[]` and nofx synced both fills as a full close |

All 1275 requests nofx sent to Shadowbook got HTTP 200 with the shape nofx expects. No Shadowbook bug turned up.

**The scripted AI `close_long` never reached Shadowbook.** nofx's own trade throttle blocked it every cycle. The throttle (`trader/auto_trader_throttle.go`) refuses an AI close for the first 90 minutes unless price PnL is at or below -3% or at or above +8%. From 90 minutes to 3 hours it still refuses while PnL sits between -2% and +3%. The mock's SL (-2%) and TP (+3%) sit exactly on that band, so an AI close is only possible after 3 hours, and the TP fired at 1h46m first. This is nofx policy, not a wire problem: once allowed, the AI close calls the same `CloseLong` that the close-position endpoint exercised above.

Three changes outside Shadowbook are still needed:

1. A 3-line nofx patch that reads the Hyperliquid base URL from `NOFX_HYPERLIQUID_API_URL`. nofx hardcodes the host.
2. Setting nofx's local `hyperliquid_builder_approved` flag through its API. Without it, nofx's preflight refuses to start the trader.
3. Making sure the exchange entry has `hyperliquid_unified_account: false`. See "Unified account" below.

The old step "create the paper account through the admin API first" is gone. Shadowbook now funds the address on nofx's first balance read.

## Setup

You need Docker, a Shadowbook build, Python 3, and `eth_account` (only to generate a throwaway key; `uv run --with eth-account python3 ...` works if it is not installed). The helper files are in `tools/compat/nofx/`:

| File | What it does |
|---|---|
| `nofx-hyperliquid-url.patch` | Adds the `NOFX_HYPERLIQUID_API_URL` override to `trader/hyperliquid/trader.go` |
| `docker-compose.yml` | Patched nofx backend, stock nofx frontend, the capture proxy and the mock LLM |
| `capture_proxy.py` | Logging reverse proxy between nofx and Shadowbook. Writes `capture/hl_capture.jsonl` |
| `mock_llm.py` | OpenAI-compatible stand-in LLM that returns scripted nofx decisions (`SCRIPT`, default open then close, then wait). No real model and no key |
| `setup_nofx.py` | Configures nofx through its REST API: user, AI model, Hyperliquid exchange, a BTC-only strategy, the trader |
| `run.sh` | `build`, `up`, `setup`, `down` |

```sh
cargo run --release -p shadowbook -- serve          # live mode, 127.0.0.1:3001
tools/compat/nofx/run.sh build                      # clone nofx @65e9037b, apply the patch, build the backend image
tools/compat/nofx/run.sh up                         # generate nofx secrets into .research/nofx/.env, start containers
tools/compat/nofx/run.sh setup                      # throwaway key + login, configure, start trader
# watch: docker logs -f sbnofx-backend ; UI at http://127.0.0.1:13000 ; API at http://127.0.0.1:18080/api
tools/compat/nofx/run.sh down
```

`MOCK_SCRIPT` (comma list, read by `run.sh up`) sets the mock's decisions. A long hold needs a long script: nofx calls the LLM once per cycle, and after the list runs out the mock answers `wait`. This run used `open_long` followed by 45 `close_long`.

`run.sh setup` saves the generated nofx login and the throwaway Hyperliquid key in `.research/nofx/credentials.json` (mode 600, gitignored). You can also log in to the web UI with those credentials. Either way, the steps after login are:

- **AI model:** provider `openai`, any API key, custom URL `http://198.18.0.10:8000/v1`, model `mock-trader`. To use a real model, point the custom URL at it instead.
- **Exchange:** type `hyperliquid`. The private key goes in `api_key`. Set `hyperliquid_wallet_addr` to **that key's own address**, set `hyperliquid_unified_account: false` and `hyperliquid_builder_approved: true`, then check that both stuck (see below).
- **Strategy:** the default config with `coin_source = {source_type: "static", static_coins: ["BTCUSDT"]}`. The built-in strategy reads the paid Claw402 signal board instead.
- **Trader:** that model, exchange and strategy, with `scan_interval_minutes: 3` (the minimum).

nofx at this commit allows one user only (`POST /api/register` answers `403 {"error":"System already initialized"}` after the first). For a second trader, add a second exchange entry and trader under the same user, and point a different AI provider (this run used `deepseek`) at a second mock LLM.

### How the traffic reaches Shadowbook

```
nofx backend ──http://hlproxy:3001──> capture proxy ──host.docker.internal:3001──> Shadowbook (host, 127.0.0.1:3001)
             ──http://198.18.0.10:8000/v1──> mock LLM
             ──https://api.hyperliquid.xyz, Binance, ...──> real public market data (unchanged, read-only)
```

The proxy only records traffic. To skip it, set `NOFX_HYPERLIQUID_API_URL=http://host.docker.internal:3001`. Docker Desktop reaches a host service bound to `127.0.0.1`, so Shadowbook keeps its localhost-only bind.

Without Docker, the same patch works on a native build (`go build` in the nofx tree) with `NOFX_HYPERLIQUID_API_URL=http://127.0.0.1:3001`.

### What was changed, exactly

**nofx source, one file** (`tools/compat/nofx/nofx-hyperliquid-url.patch`). After nofx picks the mainnet or testnet constant in `NewHyperliquidTrader`, it now uses `NOFX_HYPERLIQUID_API_URL` when that variable is set:

```go
if override := os.Getenv("NOFX_HYPERLIQUID_API_URL"); override != "" {
    apiURL = strings.TrimSuffix(override, "/")
}
```

That one value feeds the go-hyperliquid client, the agent-authorization check (`apiBaseURL()`) and nofx's direct account calls. It does not cover the HIP-3 `xyz` dex paths (`trader_orders.go`, `trader_sync.go`), which still hardcode mainnet. That is harmless as long as only core perps are traded. The market-data providers and the wallet-connect relay also stay on real mainnet. Nothing else in nofx was changed, and the frontend image is stock.

Because the URL is no longer the mainnet constant, go-hyperliquid signs L1 actions as **testnet** (`source: "b"`). This matches Shadowbook's default `--default-source testnet`, so no flag is needed.

**Configuration, not code:**

- Mock LLM on `198.18.0.10`. nofx's SSRF guard rejects AI URLs that resolve to loopback or RFC1918 addresses: it checks when the URL is saved and again when it connects. The compose network uses `198.18.0.0/24` (the benchmarking range), which is not on that list. This let the mock run without patching nofx's security code. A real deployment would use a public HTTPS model endpoint and never hit this.
- `hyperliquid_builder_approved: true` is a local database flag. Normally nofx sets it after its wallet-connect flow sends `approveBuilderFee` to real mainnet. Shadowbook accepts nofx's builder (`f: 50`) without approval by default, so the flag is all that is needed.

### Unified account

`POST /api/exchanges` with `"hyperliquid_unified_account": false` stored `hyperliquidUnifiedAccount: true` in this run (`GET /api/exchanges` showed it). In unified mode nofx counts only Spot USDC as equity. Shadowbook models a standard account, so `spotClearinghouseState` is `{"balances": []}` even though perps hold 10000 USDC. nofx then logs `Perpetuals equity: 10000.00` next to `Total equity: 0.00` and refuses to start:

```
preflight exchange_funds: failed, "holds 0.00 USDC but needs at least 12 USDC to place the first trade"
start: 400 "failed to create trader: initial balance must be greater than 0 ..."
```

A follow-up `PUT /api/exchanges` with `hyperliquid_unified_account: false` fixes it. `setup_nofx.py` now sends that PUT whenever either flag is wrong. The first run only worked because its builder-flag PUT happened to set this too. This is nofx-side. Since 2026-12-16 Shadowbook has a unified-account mode: start it with `--unified-accounts` and nofx's default (`hyperliquid_unified_account: true`) reads its equity from `spotClearinghouseState` as it would on mainnet, so this step is no longer needed.

Re-run on 2026-12-16 with `shadowbook serve --unified-accounts` and `NOFX_UNIFIED=1 tools/compat/nofx/run.sh setup` (same nofx commit). Preflight passed with `exchange_funds` at 10000 USDC, and nofx logged `Unified Account mode enabled`. It opened a 0.0023 BTC long with a stop-loss and a take-profit. Its next balance read was `Found Spot balance: 10000.12 USDC (hold 50.22)` and `Total equity: 10000.12 | Available: 9949.90`: the hold is the position's margin and the total moves with unrealized PnL, as nofx's client expects. One read before the unified flag was set logged `Total equity: 20000.00`: a client in standard mode adds spot to perps, and an account that is really unified then counts its USDC twice. Mainnet would show the same, so keep nofx's flag and the account's mode in step.

### Decision trace

`tools/compat/nofx/decision_trace.py` copies nofx's decision log into the Flight Recorder, so `scope`, `report` and the dashboards show why each order was placed:

```sh
python3 tools/compat/nofx/decision_trace.py            # follows new cycles; --backfill copies the existing ones too
```

- **Polling.** It logs in to nofx with the credentials `setup_nofx.py` wrote and polls `GET /api/decisions/latest`.
- **One `response` note per cycle.** It carries the chain of thought; the decision JSON, execution log and account snapshot go in `data`.
- **One `decision` note per action.** For example `open_long BTCUSDT: <reasoning>`, or `... (not executed: <nofx's guard>)`.
- **Linking to orders.** nofx saves its record after acting and leaves `order_id` at 0. So an action is matched to the wallet's first unclaimed order on the same coin between the action's start and the record's save (±1 s), and that note is linked by `oid`. Waits and blocked actions are linked to no order.
- **Grouping.** All notes of a cycle share the `decisionId` `nofx-<trader>-<cycle>`.
- **Tests.** The matching was tested on this run's own records with synthetic orders, and the posting was tested against a live Shadowbook (8 notes for 4 cycles). A full run beside a live nofx container has not been made.

## What nofx sent and how Shadowbook answered

Three traders over about two hours, 1275 HTTP requests to Shadowbook through the proxy, all HTTP 200, `application/json`:

| Request | Count | Result |
|---|---|---|
| `info clearinghouseState` (and the same with `dex:"xyz"`) | 447 + 447 | ok. The first read of each new address funded it with 10000 USDC |
| `info userFills` | 229 | ok. nofx's sync imported every fill, including trigger fills, and deduplicated by `tid` |
| `info spotClearinghouseState` | 58 | ok, `{"balances": []}` (standard-mode account) |
| `info meta` / `spotMeta` | 48 / 24 | ok |
| `info allMids` | 4 | ok |
| `info openOrders` | 4 | ok. Lists resting trigger orders. `[]` after a close |
| `info frontendOpenOrders` | 1 | ok, see below |
| `exchange updateLeverage` | 3 | ok |
| `exchange order` IOC (builder) | 4 | `filled` |
| `exchange order` trigger `sl` | 3 | `resting` |
| `exchange order` trigger `tp` | 3 | `resting` |

nofx sent no `cancel`. Shadowbook cancels a reduce-only trigger order once the position it reduces is flat, so by the time nofx looked, nothing was left to cancel.

### Auto-funding

The first request naming the fresh address was nofx's preflight. Shadowbook logged `funded paper account on first read account=0x4cd9…1fdc`, and the read returned:

```json
{"type":"clearinghouseState","user":"0x4CD9684a6ee980e7Eb31709EEE7Ec06DeB9F1fDC"}
-> {"marginSummary":{"accountValue":"10000.0","totalNtlPos":"0.0","totalRawUsd":"10000.0","totalMarginUsed":"0.0"},
    "crossMarginSummary":{...same...},"crossMaintenanceMarginUsed":"0.0","withdrawable":"10000.0","assetPositions":[],"time":1795237912635}
```

After the unified flag was fixed, preflight reported `exchange_account: ok, "10000 USDC"` and the trader started. No admin call was made for any of the three wallets.

### Open, stop-loss, take-profit

```json
{"type":"order","orders":[{"a":0,"b":true,"p":"56882","s":"0.00178","r":false,"t":{"limit":{"tif":"Ioc"}}}],
 "grouping":"na","builder":{"b":"0x891dc6f05ad47a3c1a05da55e7a7517971faaf0d","f":50}}
-> {"status":"ok","response":{"type":"order","data":{"statuses":[{"filled":{"totalSz":"0.00178","avgPx":"56338.0","oid":1}}]}}}

{"type":"order","orders":[{"a":0,"b":false,"p":"55192","s":"0.00178","r":true,
  "t":{"trigger":{"isMarket":true,"triggerPx":"55192","tpsl":"sl"}}}],"grouping":"na","builder":{...}}
-> {"status":"ok","response":{"type":"order","data":{"statuses":[{"resting":{"oid":2}}]}}}

{"type":"order","orders":[{"a":0,"b":false,"p":"58008","s":"0.00178","r":true,
  "t":{"trigger":{"isMarket":true,"triggerPx":"58008","tpsl":"tp"}}}],"grouping":"na","builder":{...}}
-> {"status":"ok","response":{"type":"order","data":{"statuses":[{"resting":{"oid":3}}]}}}
```

nofx logged `Stop loss price set: 55192.0000` and `Take profit price set: 58008.0000` and kept the position. Its next cycles showed `Positions: 1`. It did not re-place or touch the orders.

### frontendOpenOrders

nofx reads this for its open-orders view (`GET /api/open-orders`). go-hyperliquid decodes it into `FrontendOpenOrder` (numbers as strings), and nofx classifies by `orderType`:

```json
{"type":"frontendOpenOrders","user":"0x4CD9…1fDC"}
-> [{"coin":"BTC","side":"A","limitPx":"58008.0","sz":"0.00178","oid":3,"timestamp":1795237959219,
     "triggerCondition":"Price above 58008","isTrigger":true,"triggerPx":"58008.0","children":[],
     "isPositionTpsl":false,"reduceOnly":true,"orderType":"Take Profit Market","origSz":"0.00178","tif":null,"cloid":null},
    {"coin":"BTC","side":"A","limitPx":"55192.0","sz":"0.00178","oid":2,"timestamp":1795237959015,
     "triggerCondition":"Price below 55192","isTrigger":true,"triggerPx":"55192.0","children":[],
     "isPositionTpsl":false,"reduceOnly":true,"orderType":"Stop Market","origSz":"0.00178","tif":null,"cloid":null}]
```

nofx's own API turned that into:

```json
[{"order_id":"3","symbol":"BTC","side":"SELL","position_side":"LONG","type":"TAKE_PROFIT","price":58008,"stop_price":58008,"quantity":0.00178,"status":"NEW"},
 {"order_id":"2","symbol":"BTC","side":"SELL","position_side":"LONG","type":"STOP","price":55192,"stop_price":55192,"quantity":0.00178,"status":"NEW"}]
```

### Take-profit fills (`sb-nofx`)

nofx's AI close was throttled every cycle (see Result). At 06:58:50 UTC the live price crossed 58008:

```json
{"coin":"BTC","px":"58078.0","sz":"0.00178","side":"A","time":1795244330513,"startPosition":"0.00178","dir":"Close Long",
 "closedPnl":"3.0972","hash":"0x000…000c","oid":3,"crossed":true,"fee":"0.04652","tid":4,"builderFee":"0.051689","feeToken":"USDC","twapId":null}
```

The SL (oid 2) was cancelled with it, leaving 0 open orders. nofx's fill sync logged `Full close: BTCUSDT LONG 0.001780 @ 58078.00 (entry: 56338.00, PnL: 3.10)`.

### Stop-loss via `/shadowbook/mark` (`sb-nofx-stop`)

Second wallet, opened at 57245, SL 56079 (oid 5), TP 58940 (oid 6). Live BTC was about 57190.

```sh
curl -XPOST 127.0.0.1:3001/shadowbook/mark -H 'content-type: application/json' -d '{"coin":"BTC","markPx":"55900"}'
-> {"coin":"BTC","markPx":"55900"}
```

Straight after, the account was flat (`assetPositions: []`, `accountValue "9999.711755"`), `frontendOpenOrders` was `[]`, and `userFills` had the stop fill:

```json
{"coin":"BTC","px":"57189.0","sz":"0.00175","side":"A","time":1795243502514,"startPosition":"0.00175","dir":"Close Long",
 "closedPnl":"-0.098","hash":"0x000…000b","oid":5,"crossed":true,"fee":"0.045036","tid":3,"builderFee":"0.05004","feeToken":"USDC","twapId":null}
```

The stop triggered on the overridden mark and filled as a market order against the real book (57189), as it would on Hyperliquid. The first trader's position (SL 55192, below the pushed mark) was untouched. Within 5 seconds nofx's 30-second order sync picked it up: `Synced trade: 3 BTCUSDT SELL ... action=close_long`, `Full close: BTCUSDT LONG 0.001750 @ 57189.00 ... PnL: -0.10`. Its next cycle logged `Positions: 0` and `Found 1 recent closed trades`. The prompt it sent the LLM said `Current Positions: None`.

### nofx closes (`sb-nofx-t3`)

Third wallet, opened at 57973, SL oid 8 and TP oid 9 resting, held through one cycle (`Positions: 1`). Then:

```sh
POST /api/traders/<id>/close-position {"symbol":"BTCUSDT","side":"LONG"}
-> {"message":"Position closed successfully","result":{"orderId":0,"status":"FILLED","symbol":"BTCUSDT"},"side":"LONG","symbol":"BTCUSDT"}
```

On the wire:

```json
{"type":"order","orders":[{"a":0,"b":false,"p":"57248","s":"0.00173","r":true,"t":{"limit":{"tif":"Ioc"}}}],"grouping":"na","builder":{...}}
-> {"status":"ok","response":{"type":"order","data":{"statuses":[{"filled":{"totalSz":"0.00173","avgPx":"57800.10404624","oid":10}}]}}}
{"type":"openOrders","user":"0xa408…EEEE"} -> []
```

nofx logged `Long position closed successfully` and `Cancelled all pending orders for BTCUSDT`. The IOC walked two levels (0.00018 @ 57801, then 0.00155 @ 57800). `startPosition` is right on both fills. nofx's sync recorded both and ended at `Full close ... avg exit: 57800.11`.

### nofx-side quirks (not Shadowbook)

- The AI-close throttle described in Result. Expect a scripted close to be blocked for 90 minutes to 3 hours, and re-entry on the same symbol to be blocked for 4 hours after a close.
- The unified-account flag described above.
- nofx reports `order ID: 0` after every open or close and skips its own order record. Its fill sync still records the trades from `userFills`.
- With two fills sharing a timestamp, nofx applied the later `tid` first ("Partial close ... 0.001730 → 0.000180" then "Full close"). The end state is right.
- nofx still calls real mainnet for candles, open interest and other market data, and Binance/OKX public APIs. That traffic is read-only and does not touch Shadowbook.

### Observations, not confirmed as bugs

- A triggered order's fill carries a counter-style `hash` (`0x000…000b`) instead of a transaction-like hash. Not compared against a mainnet trigger fill. nofx ignores the field.
- `avgPx` for a multi-level fill is unrounded (`"57800.10404624"`). go-hyperliquid parses it. Mainnet's formatting for this case was not checked.
- The agent-wallet path (`POST /shadowbook/agents`, `info extraAgents`) was checked directly in the first run but not exercised by nofx. A registered agent is not funded on read.

## Builder dexes beyond `xyz` (nofx issue 1554)

nofx's Frontier executes on the first dex and `xyz` only, and marks `para`, `io` and `mkts`
markets "Chart only". Shadowbook executes on every builder dex. `crates/sb-server/tests/hip3_dexes_live.rs`
(opt-in, live mainnet data) funds each dex in its own collateral token and trades its most active
market. Results on 2026-12-16:

| Dex | Collateral | Result |
|---|---|---|
| `xyz`, `para`, `mkts`, `io` | USDC (token 0) | Position opened by asset id `100000 + 10000 × dex + index`, held on that dex only, closed |
| `flx`, `vntl`, `km` | token 360, bought on its spot pair | Funded; every market delisted on mainnet that day |
| `hyna` | token 235, bought on spot | Funded; every market delisted |
| `cash` | token 268, bought on spot | Funded; every market delisted |
| `abcd` | USDC | Funded; its one market delisted |

The issue also found `FormatCoinForAPI("para:AVGO")` returning `PARA:AVGO`. Mainnet answers
`l2Book` for `PARA:UNITREE` with `null` and 500; Shadowbook does the same.

## First run (Shadowbook `7affdf9`)

Before trigger orders, Shadowbook answered nofx's mandatory stop-loss with a per-order `{"error":"Trigger orders are not supported by Shadowbook yet."}`. nofx then emergency-closed every position straight away. nofx also would not start on a fresh address until the account was created with `POST /shadowbook/accounts`, because it reads its balance before it signs anything. Trigger orders and `fund_on_read` fixed both. That run's captures are in `.research/nofx/run1-2026-11-21/`.

## Raw data

`run.sh` writes captures to `.research/nofx/capture/` (gitignored): `hl_capture.jsonl` has one line per request with the request body, status, content type and response; `mock_llm.jsonl` has every prompt nofx sent and the reply it got. The second mock's log is in `capture/stop/`. The `/shadowbook/mark` call went straight to Shadowbook, so it is not in the proxy capture.
