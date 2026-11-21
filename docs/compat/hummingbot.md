# Hummingbot on Shadowbook

Tested 2026-11-21 with Hummingbot `3351ada` (the commit `docs/spec/client-compat.md` describes), connector `hyperliquid_perpetual`, against Shadowbook `ee9f19a` in live mode. Python 3.12, built from source without conda.

## Result

The connector runs end to end. It is driven through Hummingbot's own `Clock`, without the interactive CLI. 12 of 12 steps passed, in three runs:

| Step | What the connector did | Result |
|---|---|---|
| Start | `start_network` and wait for `ready`: `meta`, `metaAndAssetCtxs`, `allPerpMetas` and per-dex `metaAndAssetCtxs` (HIP-3 on, the default), `maxBuilderFee`, `l2Book`, two websockets | `ready`, every `status_dict` entry true |
| Balances | `clearinghouseState`, `userAbstraction` (`"default"`) | `{"USD": "10000.0"}`, funded on first read |
| Positions | `clearinghouseState`, plus one per HIP-3 dex with `dex` | `{}` |
| Leverage | `set_position_mode(ONEWAY)`, `set_leverage(5)` -> `updateLeverage` | ok |
| Place | GTC limit buy at 85% of mid, with cloid and builder `f:0` | `BuyOrderCreated`, exchange id assigned, state OPEN |
| Cancel | `cancelByCloid` | `OrderCancelled` |
| Fill | market buy, an IOC at +5% | `OrderFilled` at the real book price, `BuyOrderCompleted` |
| Position | status poll | `BTC-USD 0.00025 @ 57782.0, 5x` |
| Close | market sell, `PositionAction.CLOSE` | `OrderFilled`, `SellOrderCompleted`, positions `{}` |

Every one of the 74 HTTP requests got a 200. No connector warning or error was logged on a warm server. On a fresh server, the first `trades` frame can be empty. See "Shadowbook issues found" below.

Runs:
1. URL constants overridden in memory, `--default-source mainnet`.
2. The source patch below with environment variables, `--default-source mainnet`.
3. In-memory override against a server on the default `--default-source testnet`. Also 12/12 OK, with no phantom account. Hummingbot reads its balance before it signs anything, so Shadowbook already knows the address.

## Setup

```sh
tools/compat/hummingbot/setup_hb.sh .research/hummingbot     # clone @3351ada, venv, deps, Cython build, URL patch
cargo run --release -p shadowbook -- serve --default-source mainnet
.research/hummingbot/venv/bin/python tools/compat/hummingbot/hb_connector_flow.py \
    --hb-dir .research/hummingbot/hb --base-url http://127.0.0.1:3001 --log hb_capture.jsonl
```

| File | What it does |
|---|---|
| `setup_hb.sh` | Clones Hummingbot at `3351ada`, makes a `uv` venv (Python 3.12), installs the subset of dependencies the core and this connector import, runs `setup.py build_ext --inplace` (60 Cython modules), applies the URL patch |
| `hummingbot-hyperliquid-url.patch` | Makes `PERPETUAL_BASE_URL` / `PERPETUAL_WS_URL` read `HYPERLIQUID_PERPETUAL_BASE_URL` / `HYPERLIQUID_PERPETUAL_WS_URL` |
| `hb_connector_flow.py` | Builds `HyperliquidPerpetualDerivative` with a throwaway key (`arb_wallet` mode), runs it on a `Clock`, runs the steps above, logs every REST call to `--log` and prints connector warnings |

The commands in `setup_hb.sh` are the ones run for this test. They were typed by hand, and the script itself was not re-run from scratch. conda, TA-Lib, numba and other exchanges' SDKs (injective, xrpl, lighter, solders) are not needed for this connector, and the build went through without them. The full Hummingbot CLI (`bin/hummingbot.py`) was **not** started. Its imports pull in more of `setup.py`'s list. Running a strategy from the CLI needs the full dependency set plus the patch.

## The patch

The connector hardcodes the host (`hyperliquid_perpetual_constants.py`). There is no config key. The smallest change is to make the two mainnet constants overridable, and the patch file does exactly this:

```diff
+import os
+
 ...
-PERPETUAL_BASE_URL = "https://api.hyperliquid.xyz"
+PERPETUAL_BASE_URL = os.environ.get("HYPERLIQUID_PERPETUAL_BASE_URL", "https://api.hyperliquid.xyz").rstrip("/")
 ...
-PERPETUAL_WS_URL = "wss://api.hyperliquid.xyz/ws"
+PERPETUAL_WS_URL = os.environ.get("HYPERLIQUID_PERPETUAL_WS_URL", "wss://api.hyperliquid.xyz/ws")
```

```sh
export HYPERLIQUID_PERPETUAL_BASE_URL=http://127.0.0.1:3001
export HYPERLIQUID_PERPETUAL_WS_URL=ws://127.0.0.1:3001/ws
```

Keep the mainnet connector (`hyperliquid_perpetual`), not the testnet one. Every module reads the constant at call time: `web_utils` builds URLs from it, and `auth` decides `source` by `PERPETUAL_BASE_URL in url`. Overriding it therefore points REST and websocket at Shadowbook, and Hummingbot signs as **mainnet** (`"a"`). That is why `--default-source mainnet` is the cleaner setting, although run 3 shows the default also works for Hummingbot. Without the patch, `hb_connector_flow.py` sets the same two attributes on the imported constants module before building the connector, so no source file changes.

A DNS/hosts redirect was not needed and was not tried. It would also need TLS interception, because the URLs are `https`/`wss`.

## Wire samples

```json
{"type":"maxBuilderFee","user":"0x820e…485A","builder":"0x10ba451e6439efc6a17dc20d21121aa838100705"} -> 0

{"type":"order","orders":[{"a":0,"b":true,"p":"49078","s":"0.00025","r":false,"t":{"limit":{"tif":"Gtc"}},
  "c":"0xbec9461f550be4843fc69cd8f1f1d036"}],"grouping":"na","builder":{"b":"0x10ba451e6439efc6a17dc20d21121aa838100705","f":0}}
-> {"status":"ok","response":{"type":"order","data":{"statuses":[{"resting":{"oid":23,"cloid":"0xbec9461f550be4843fc69cd8f1f1d036"}}]}}}

{"type":"cancelByCloid","cancels":[{"asset":0,"cloid":"0xbec9461f550be4843fc69cd8f1f1d036"}]}
-> {"status":"ok","response":{"type":"cancel","data":{"statuses":["success"]}}}

{"type":"order","orders":[{"a":0,"b":true,"p":"60625","s":"0.00025","r":false,"t":{"limit":{"tif":"Ioc"}},
  "c":"0x90f6bfdc75d16dc2046bd84e10a15473"}],"grouping":"na","builder":{...,"f":0}}
-> {"status":"ok","response":{"type":"order","data":{"statuses":[{"filled":{"totalSz":"0.00025","avgPx":"57748.0","oid":24,"cloid":"0x90f6bfdc75d16dc2046bd84e10a15473"}}]}}}
```

The builder fee resolves to 0, because `maxBuilderFee` answers `0`, so orders carry `f:0`. Shadowbook accepts the unapproved builder because `--strict-builder` is off. Fill events reached the connector within a second of each order. The run does not show whether they came over the websocket (`user` / `orderUpdates`) or through the two REST `userFills` polls.

## Shadowbook issues found

- **Empty first `trades` frame.** On a server that has not yet seen a trade in the coin, the snapshot after the `trades` ack is `{"channel":"trades","data":[]}`. Mainnet sends the 30 most recent trades (docs/spec/websocket.md section 5.4). Hummingbot's `parse_symbol` reads `data[0].coin` only when the list is non-empty, and otherwise does `data["coin"]`. The result is one logged error, after which the connector carries on:

  ```
  ERROR ...HyperliquidPerpetualAPIOrderBookDataSource: Unexpected error when processing public trade updates from exchange
    File ".../hyperliquid_perpetual_api_order_book_data_source.py", line 225, in parse_symbol
      exchange_symbol = raw_message["data"]["coin"]
  TypeError: list indices must be integers or slices, not str
  ```

  Reproduced with a raw websocket against a freshly started server. On a server that had already been streaming BTC, the snapshot was not empty and no error appeared.

## Not tested

- The interactive CLI, a strategy script under `scripts/`, and `api_wallet` mode (`extraAgents` check, see `POST /shadowbook/agents`).
- A resting maker order filling through the queue. The fill above came from an IOC.
- REST order-status polling (`orderStatus` by oid/cloid, including the `unknownOid` path). The connector sent no `orderStatus` request in these runs.
- Funding payments over the 120 s `userFunding` loop. The run was shorter than a funding hour.

## Raw data

In `.research/compat3/` (gitignored): `hb_run1.jsonl`/`.out` (in-memory override), `hb_run2.jsonl`/`.out` (patch and env vars), `hb_testnetdefault.jsonl` and `hb_fresh.out` (default source, empty-trades error).
