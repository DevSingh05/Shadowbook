# nofx on Shadowbook

Tested 2026-11-21 with nofx `65e9037b` (branch `dev`, the commit `docs/spec/client-compat.md` describes) and Shadowbook `7affdf9`, in live mode. nofx is AGPL. Nothing from it is copied here: this page describes its behaviour and ships a patch file to apply to your own checkout.

## Result

nofx runs a full AI cycle against Shadowbook: it reads the account, sets leverage, opens a BTC long with an IOC order (builder fee attached), syncs the fills and closes the position. Every request it sent got HTTP 200 with the shape nofx expects. **The one failure is the mandatory stop-loss.** Shadowbook does not support trigger orders yet. nofx treats a rejected stop-loss as fatal, so it closes every position it opens straight away. Until trigger orders land, a nofx trader on Shadowbook cannot hold a position.

Getting there takes three changes outside Shadowbook. Each is explained below.

1. A 3-line nofx patch that reads the Hyperliquid base URL from `NOFX_HYPERLIQUID_API_URL`. nofx hardcodes the host.
2. Creating the paper account through the admin API before starting the trader. nofx reads its balance before it signs anything, so Shadowbook's auto-create never runs, and nofx refuses to start with 0 USDC.
3. Setting nofx's local `hyperliquid_builder_approved` flag through its API. Without it, nofx's preflight refuses to start the trader.

## Setup

You need Docker, a Shadowbook build, Python 3, and `eth_account` (only to generate a throwaway key). The helper files are in `tools/compat/nofx/`:

| File | What it does |
|---|---|
| `nofx-hyperliquid-url.patch` | Adds the `NOFX_HYPERLIQUID_API_URL` override to `trader/hyperliquid/trader.go` |
| `docker-compose.yml` | Patched nofx backend, stock nofx frontend, the capture proxy and the mock LLM |
| `capture_proxy.py` | Logging reverse proxy between nofx and Shadowbook. Writes `capture/hl_capture.jsonl` |
| `mock_llm.py` | OpenAI-compatible stand-in LLM that returns scripted nofx decisions (open, then close, then wait). No real model and no key |
| `setup_nofx.py` | Configures nofx through its REST API: user, AI model, Hyperliquid exchange, a BTC-only strategy, the trader |
| `run.sh` | `build`, `up`, `setup`, `down` |

```sh
cargo run --release -p shadowbook -- serve          # live mode, 127.0.0.1:3001
tools/compat/nofx/run.sh build                      # clone nofx @65e9037b, apply the patch, build the backend image
tools/compat/nofx/run.sh up                         # generate nofx secrets into .research/nofx/.env, start containers
tools/compat/nofx/run.sh setup                      # throwaway key + login, fund paper account, configure, start trader
# watch: docker logs -f sbnofx-backend ; UI at http://127.0.0.1:13000 ; API at http://127.0.0.1:18080/api
tools/compat/nofx/run.sh down
```

`run.sh setup` saves the generated nofx login and the throwaway Hyperliquid key in `.research/nofx/credentials.json` (mode 600, gitignored). You can also log in to the web UI with those credentials. Either way, the steps after login are:

- **AI model:** provider `openai`, any API key, custom URL `http://198.18.0.10:8000/v1`, model `mock-trader`. To use a real model, point the custom URL at it instead.
- **Exchange:** type `hyperliquid`. The private key goes in `api_key`. Set `hyperliquid_wallet_addr` to **that key's own address**, set `hyperliquid_unified_account: false` and `hyperliquid_builder_approved: true`.
- **Strategy:** the default config with `coin_source = {source_type: "static", static_coins: ["BTCUSDT"]}`. The built-in strategy reads the paid Claw402 signal board instead.
- **Trader:** that model, exchange and strategy, with `scan_interval_minutes: 3` (the minimum).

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
- Paper account: `POST /shadowbook/accounts {"address": "<wallet>"}` creates it with 10000 USDC.

## What nofx sent and how Shadowbook answered

Two AI cycles, 77 HTTP requests to Shadowbook. All were HTTP 200, `application/json`. Counts:

| Request | Count | Result |
|---|---|---|
| `info meta` | 18 | ok. go-hyperliquid's strict `marginTables` parse passed |
| `info spotMeta` | 9 | ok |
| `info clearinghouseState` (incl. `dex:"xyz"`) | 50 | ok. The `dex:"xyz"` variant returns a valid empty state |
| `info spotClearinghouseState` | 11 | ok, `{"balances": []}` (standard-mode account) |
| `info allMids` | 3 | ok |
| `info openOrders` | 3 | ok, `[]` |
| `info frontendOpenOrders` | 1 | ok, `[]` |
| `info userFills` | 7 | ok. nofx's order sync imported both fills ("2 new trades synced") and deduplicated them on later polls by `tid` |
| `exchange updateLeverage` | 1 | ok, `{"status":"ok","response":{"type":"default"}}` |
| `exchange order` (IOC, builder) | 2 | ok, `filled` |
| `exchange order` (trigger SL) | 1 | **rejected**, see below |

Body shape: nofx (go-hyperliquid) sends only `action`, `nonce` and `signature`. It leaves out `vaultAddress` and `expiresAfter` entirely and uses `v: 27`.

### Works

Open:

```json
{"action":{"type":"order","orders":[{"a":0,"b":true,"p":"56678","s":"0.00178","r":false,"t":{"limit":{"tif":"Ioc"}}}],
 "grouping":"na","builder":{"b":"0x891dc6f05ad47a3c1a05da55e7a7517971faaf0d","f":50}}, "nonce":..., "signature":{...}}
-> {"status":"ok","response":{"type":"order","data":{"statuses":[{"filled":{"totalSz":"0.00178","avgPx":"56120.0","oid":1}}]}}}
```

nofx priced the IOC at mid x 1.01, rounded to 5 significant figures, and got a fill at the real book (`56120.0`). The emergency close (`b:false, r:true`, IOC at mid x 0.99) filled the same way at `56115.0`. A fill row from `userFills` has every field go-hyperliquid decodes, including `tid`, `feeToken`, `builderFee`, `startPosition` and `dir`:

```json
{"coin":"BTC","px":"56120.0","sz":"0.00178","side":"B","time":1795235767111,"startPosition":"0.0","dir":"Open Long",
 "closedPnl":"0.0","hash":"0x5a68…","oid":1,"crossed":true,"fee":"0.044952","tid":1,"builderFee":"0.049946",
 "feeToken":"USDC","twapId":null}
```

The builder fee is 0.05% of notional, which matches `f: 50` (tenths of a basis point). Taker fee and closed PnL are consistent (`closedPnl -0.0089` = (56115 - 56120) x 0.00178). After the round trip nofx's equity read back as 9999.80.

Not exercised in this run, but checked directly against Shadowbook:

- **Agent-wallet mode.** After `POST /shadowbook/agents {master, agent}`, `info extraAgents` returns `[{"name","address","validUntil"}]` with `validUntil` in milliseconds about six months ahead. That is what nofx's `CheckTradingAuthorization` needs (it compares addresses case-insensitively). An agent address that has never signed reads `accountValue "0.0"`, so nofx's "agent holds more than 100 USDC" check passes.
- `info userFees` answers with `dailyUserVlm` etc. nofx's newer execution path reads `userCrossRate`/`userAddRate` from it. That path was not reached in this run.

### Fails

**1. Stop-loss trigger order.** Right after the open, nofx places its mandatory stop-loss:

```json
{"action":{"type":"order","orders":[{"a":0,"b":false,"p":"54995","s":"0.00178","r":true,
  "t":{"trigger":{"isMarket":true,"triggerPx":"54995","tpsl":"sl"}}}],
  "grouping":"na","builder":{"b":"0x891dc6f05ad47a3c1a05da55e7a7517971faaf0d","f":50}},
 "nonce":1795235768059,"signature":{"r":"0x…","s":"0x…","v":27}}
-> 200 {"status":"ok","response":{"type":"order","data":{"statuses":[{"error":"Trigger orders are not supported by Shadowbook yet."}]}}}
```

The response shape is correct: a per-order `error` status, which go-hyperliquid turns into a Go error. nofx then logs `failed to set mandatory stop loss ... emergency-closing BTCUSDT long`, sends a reduce-only IOC to close, and marks the decision failed. The take-profit order (same shape with `tpsl: "tp"`) is never sent, because the stop-loss fails first. This is expected until trigger orders land in `sb-engine`. Once they do, the follow-up checks are:

- the `resting` status for an untriggered trigger order, since nofx requires `resting` or `filled`, not a bare string such as `"waitingForTrigger"`;
- the `frontendOpenOrders` rows nofx uses to classify existing SL/TP: `isTrigger`, `triggerPx`, and an `orderType` containing `Stop` or `Take Profit`.

**2. nofx will not start on a fresh address.** This is not a wire error, but it blocks the obvious setup. nofx's preflight and trader constructor read `spotClearinghouseState` and `clearinghouseState` for the wallet before sending any signed action. Shadowbook answers with zeros for an address that has never signed (`{"balances":[]}`, `accountValue "0.0"`), so nofx stops with:

```
Exchange account "Hyperliquid (shadowbook-paper)" holds 0.00 USDC but needs at least 12 USDC to place the first trade.
failed to create trader: initial balance must be greater than 0, please set InitialBalance in config or ensure exchange account has balance
```

`?force=true` on start skips the first error but not the second. The workaround is to create the account first with `POST /shadowbook/accounts`, which `run.sh setup` does. Shadowbook's "an address that signs for the first time gets a paper account" does not help any client that reads its balance before signing. nofx is one; most bots check the balance first.

### nofx-side quirks (not Shadowbook)

- nofx reports `order ID: 0` after every open or close and skips its own order record ("Order ID is empty, skipping record"). It hardcodes `orderId = 0` instead of reading the `oid` that came back. Its fill sync still records the trades from `userFills`.
- The scripted `close_long` in cycle 2 was blocked by nofx's own trade throttle (minimum holding time), even though no position was open. No request was sent.
- nofx still calls real mainnet for candles, open interest and other market data, and Binance/OKX public APIs. That traffic is read-only and does not touch Shadowbook.

## Raw data

`run.sh` writes captures to `.research/nofx/capture/` (gitignored): `hl_capture.jsonl` has one line per request with the request body, status, content type and response; `mock_llm.jsonl` has every prompt nofx sent and the reply it got.
