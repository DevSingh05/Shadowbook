# ccxt on Shadowbook

Tested 2026-11-21 with ccxt **4.5.93** (Python, from PyPI) against Shadowbook `ee9f19a` in live mode (mirrored mainnet BTC book). Python 3.12.

## Result

ccxt's `hyperliquid` and `ccxt.pro` `hyperliquid` classes run a full paper session with no code change. You only override the URLs. 34 of 34 steps passed: 26 REST, 8 websocket. Every one of the 42 HTTP requests got a 200 with the shape ccxt expects.

| Step | ccxt call | Wire | Result |
|---|---|---|---|
| Startup | `load_markets` | `approveBuilderFee`, `setReferrer`, `userAbstraction`, `spotMeta`, `metaAndAssetCtxs`, `spotMetaAndAssetCtxs`, `perpDexs`, 10x `metaAndAssetCtxs`+`dex` | ok, 918 markets |
| Balance | `fetch_balance` | `clearinghouseState` | 10000 USDC (funded on first read) |
| Positions | `fetch_positions` | `clearinghouseState` | ok, empty, then long, then empty |
| Leverage | `set_leverage(5)` | `updateLeverage` | ok |
| Market buy | `create_order(market, buy, amt, price)` | IOC `order` with builder `f:10` | `filled` |
| Resting limit | `create_order(limit)` | GTC `order` | `resting` |
| Edit | `edit_order` | `batchModify` | `resting` with a new oid |
| Order status | `fetch_order` | `orderStatus` | `open`, then `canceled` |
| Open orders | `fetch_open_orders` | `frontendOpenOrders` | 1 row, then `[]` |
| Cancel | `cancel_order` | `cancel` | `success` |
| My trades | `fetch_my_trades` | `userFills` | ok |
| Stop-loss | `create_order(market, sell, ..., {stopLossPrice, reduceOnly})` | trigger `order` `tpsl:"sl"` | `resting`, listed as `Stop Market` |
| History | `fetch_orders` | `historicalOrders` | 4 rows |
| Close | `create_order(market, sell, ..., {reduceOnly})` | IOC reduce-only `order` | `filled`. The stop was then auto-cancelled (`fetch_order` returned `canceled`) |
| Fees, funding, ledger | `fetch_trading_fee`, `fetch_funding_history`, `fetch_ledger` | `userFees`, `userFunding`, `userNonFundingLedgerUpdates` | ok |
| WS book | `watch_order_book` (twice) | `l2Book` | snapshot, then update |
| WS trades | `watch_trades` | `trades` | 30 trades |
| WS orders | `watch_orders` | `orderUpdates` | `open`, then `canceled` |
| WS fills | `watch_my_trades` | `userFills` | snapshot, then the new fill |
| WS positions | `watch_positions` | `clearinghouseState` stream | 1 position |
| WS order post | `create_order_ws` (close) | `{"method":"post", ... "type":"action"}` | filled |

The same REST flow also passes against a server on the default `--default-source testnet`, with one side effect. See "Signing" below.

## Setup

```sh
cargo run --release -p shadowbook -- serve --default-source mainnet     # 127.0.0.1:3001
python3 -m venv .venv && .venv/bin/pip install ccxt eth-account
.venv/bin/python tools/compat/ccxt/ccxt_flow.py --base-url http://127.0.0.1:3001 --log ccxt_capture.jsonl
```

`tools/compat/ccxt/ccxt_flow.py` makes a throwaway key (or takes `--key`), runs the steps above, prints OK/FAIL per step, appends every HTTP request and response to `--log`, and exits non-zero on any failure. `--no-pro` skips the websocket part. It refuses any base URL containing `hyperliquid.xyz`.

### The configuration

ccxt needs three URLs changed, and nothing else:

```python
import ccxt            # or: import ccxt.pro as ccxt
ex = ccxt.hyperliquid({"walletAddress": addr, "privateKey": key})
ex.urls["api"]["public"] = "http://127.0.0.1:3001"
ex.urls["api"]["private"] = "http://127.0.0.1:3001"
ex.urls["api"]["ws"] = {"public": "ws://127.0.0.1:3001/ws"}   # ccxt.pro only
```

Do not use `set_sandbox_mode(True)`. It swaps in the testnet URLs and flips the signing chain. `hostname` cannot express `http://localhost:3001` either.

Two ccxt habits to know about. Neither is a Shadowbook issue:

- Market orders need a price argument. ccxt applies 5% slippage to it and sends an IOC limit. The script passes the book mid.
- `watch_my_trades` and `watch_orders` resolve only on frames that arrive after the call. The first `watch_my_trades` result is the `userFills` snapshot (old fills), exactly as on mainnet. The script arms each watch before the action it waits for.

## Signing

With overridden URLs and sandbox off, ccxt signs as **mainnet**: `source:"a"`, `hyperliquidChain:"Mainnet"`, `signatureChainId:"0x66eee"`. Run Shadowbook with `--default-source mainnet` for ccxt. Then all of its first-use actions succeed:

```json
{"type":"approveBuilderFee","hyperliquidChain":"Mainnet","signatureChainId":"0x66eee","maxFeeRate":"0.01%",
 "builder":"0x6530512A6c89C7cfCEbC3BA7fcD9aDa5f30827a6","nonce":1795248508398}
-> {"status":"ok","response":{"type":"default"}}
{"type":"setReferrer","code":"CCXT1"} -> {"status":"ok","response":{"type":"default"}}
{"type":"userAbstraction","user":"0x890f…f14f"} -> "default"
```

From then on every order carries `"builder":{"b":"0x6530512a6c89c7cfcebc3ba7fcd9ada5f30827a6","f":10}`, and fills report a `builderFee`.

On the **default** `--default-source testnet`, the REST flow still passes, but:

- `approveBuilderFee` (user-signed, `Mainnet`) is refused with `{"status":"err","response":"Mainnet and testnet require different signature."}`. ccxt catches that, sets `builderFee=false` and sends orders without a builder. Harmless.
- **`setReferrer` created a phantom account** (fixed, issue #37). It is the first L1 action ccxt sends, before any user-scoped `/info` read. Shadowbook did not know the address yet, so it took the testnet-recovered signer, which is a random address: `GET /shadowbook/accounts` afterwards listed two accounts, `0x26f6…fee4` (10000 USDC, never used) and the real wallet `0xbdf2…21d9`. Now an action that needs no account from an unknown signer opens none; both candidates are kept pending until `fetch_balance` names the real one, and a first-ever *order* from an unknown signer is moved to the real address by its first read or second action (ARCHITECTURE, Signer resolution). `crates/sb-server/tests/signer_and_lifecycle.rs` replays this sequence. `--default-source mainnet` still avoids the provisional step entirely.

## Wire samples

```json
{"type":"order","orders":[{"a":0,"b":true,"p":"60672","s":"0.00026","r":false,"t":{"limit":{"tif":"Ioc"}}}],"grouping":"na",
 "builder":{"b":"0x6530512a6c89c7cfcebc3ba7fcd9ada5f30827a6","f":10}}
-> {"status":"ok","response":{"type":"order","data":{"statuses":[{"filled":{"totalSz":"0.00026","avgPx":"57783.0","oid":1}}]}}}

{"type":"batchModify","modifies":[{"oid":2,"order":{"a":0,"b":true,"p":"48537","s":"0.00026","r":false,"t":{"limit":{"tif":"Gtc"}}}}]}
-> {"status":"ok","response":{"type":"order","data":{"statuses":[{"resting":{"oid":3}}]}}}

{"type":"cancel","cancels":[{"a":0,"o":3}]}
-> {"status":"ok","response":{"type":"cancel","data":{"statuses":["success"]}}}

{"type":"order","orders":[{"a":0,"b":false,"p":"49404","s":"0.00026","r":true,
  "t":{"trigger":{"isMarket":true,"triggerPx":"52004","tpsl":"sl"}}}],"grouping":"na","builder":{...}}
-> {"status":"ok","response":{"type":"order","data":{"statuses":[{"resting":{"oid":4}}]}}}
```

`frontendOpenOrders` for the stop: `"orderType":"Stop Market","triggerCondition":"Price below 52004","isTrigger":true,"reduceOnly":true`. ccxt parsed `triggerPrice: 52004.0`.

## Not tested

- `fetch_ohlcv`, `fetch_funding_rate_history`, `transfer`, `withdraw`, `add_margin`, TWAP, `cancel_all_orders_after`, and `edit_order_ws` / `cancel_order_ws`.
- The JS and PHP builds of ccxt. Only Python was run. client-compat.md notes that `vaultAddress: undefined` may serialise differently there.
- Whether mainnet gives `batchModify` a new oid, as Shadowbook did (2 -> 3). Not compared live. ccxt handled it either way.
- ccxt reports `status: None` for an order that came back `filled` (REST and `create_order_ws`). That is ccxt's own parsing and not compared against mainnet.

## Raw data

Run captures are in `.research/compat3/` (gitignored): `ccxt_run3.jsonl` and `ccxt_run3.out` are the full passing run, and `ccxt_testnetdefault2.jsonl` is the default-source run with the phantom account.
