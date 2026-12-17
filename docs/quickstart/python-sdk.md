# Quickstart: official Python SDK

The [hyperliquid-python-sdk](https://github.com/hyperliquid-dex/hyperliquid-python-sdk) needs no patch and no flag. Point it at `http://localhost:3001` and it trades on Shadowbook.

Verified 2026-11-21 with `hyperliquid-python-sdk` 0.24.0, Python 3.12, against a local replay server (`fixtures/ws/BTC.all.jsonl`): `paper.py` below was run as written, and its session opened in `scope`.

## 1. Install and start Shadowbook

```sh
pip install shadowbook        # or: cargo install shadowbook, or a release binary (see the README)
shadowbook serve              # live mainnet data on http://127.0.0.1:3001
```

No network, or just trying it out? Run against the BTC recording that ships in the pip package instead:

```sh
shadowbook serve --replay "$(python3 -c 'import shadowbook; print(shadowbook.recording())')" --record data/recordings
```

Leave it running and open a second terminal.

To build from source or use the repository's tools and recordings, clone it: `git clone https://github.com/DevSingh05/Shadowbook && cd Shadowbook && tools/install.sh`. The same recording is `fixtures/ws/BTC.all.jsonl` there. For tests, the pip package starts and stops a server per test; see the [pytest quickstart](pytest.md).

## 2. Install the SDK

```sh
python3 -m venv .venv
.venv/bin/pip install hyperliquid-python-sdk
```

`eth-account` comes with it. (`pip install "shadowbook[hyperliquid]"` in step 1 installs the SDK too.)

## 3. Trade

Save as `paper.py`:

```python
import time

from eth_account import Account
from hyperliquid.exchange import Exchange
from hyperliquid.info import Info
from hyperliquid.utils import constants

URL = constants.LOCAL_API_URL  # "http://localhost:3001"

wallet = Account.create()  # throwaway key; Shadowbook funds it with 10000 USDC on first use
info = Info(URL)           # also opens ws://localhost:3001/ws
exchange = Exchange(wallet, URL)

info.subscribe({"type": "userFills", "user": wallet.address}, lambda m: print("ws fill:", m["data"].get("fills")))

print(exchange.update_leverage(5, "BTC"))
print(exchange.market_open("BTC", True, 0.001))                  # taker: walks the mirrored book

mid = float(info.all_mids()["BTC"])
bid = exchange.order("BTC", True, 0.001, round(mid * 0.95), {"limit": {"tif": "Gtc"}})
oid = bid["response"]["data"]["statuses"][0]["resting"]["oid"]
print("open orders:", info.open_orders(wallet.address))
print(exchange.cancel("BTC", oid))

print(exchange.market_close("BTC"))
time.sleep(2)
state = info.user_state(wallet.address)
print("account value:", state["marginSummary"]["accountValue"])
info.disconnect_websocket()
```

```sh
.venv/bin/python paper.py
```

What it printed on the replay run (trimmed):

```text
ws fill: []
{'status': 'ok', 'response': {'type': 'default'}}
ws fill: [{'coin': 'BTC', 'px': '59170.0', 'sz': '0.001', 'side': 'B', ..., 'dir': 'Open Long', ...}]
{'status': 'ok', 'response': {'type': 'order', 'data': {'statuses': [{'filled': {'totalSz': '0.001', 'avgPx': '59170.0', 'oid': 2}}]}}}
open orders: [{'coin': 'BTC', 'side': 'B', 'limitPx': '56211.0', 'sz': '0.001', 'oid': 3, ...}]
{'status': 'ok', 'response': {'type': 'cancel', 'data': {'statuses': ['success']}}}
{'status': 'ok', 'response': {'type': 'order', 'data': {'statuses': [{'filled': {'totalSz': '0.001', 'avgPx': '59159.0', 'oid': 4}}]}}}
ws fill: [{'coin': 'BTC', 'px': '59159.0', 'sz': '0.001', 'side': 'A', ..., 'dir': 'Close Long', 'closedPnl': '-0.011', ...}]
account value: 9999.935753
```

The first `ws fill: []` is the `userFills` snapshot, as on mainnet. Prices depend on the book at the moment you run.

## 4. Watch it

```sh
shadowbook scope latest        # the newest session under ./data/recordings
shadowbook scope --live        # or follow the running server as it records
```

Live runs record to `./data/recordings` by default; a replay records only with `--record`, as above. Run `scope` from the directory you started `serve` in, or pass `--dir`.

## Your own bot

Change the base URL and nothing else:

```diff
- exchange = Exchange(wallet, constants.MAINNET_API_URL)
+ exchange = Exchange(wallet, constants.LOCAL_API_URL)
```

Use a throwaway key (`eth_account.Account.create().key.hex()` makes one). Shadowbook only recovers the address from the signature and nothing reaches Hyperliquid, but a key that never holds funds can't leak anything. A new address gets 10000 USDC (`--starting-balance` changes that).

## HIP-3 markets, spot and HIP-4 outcomes

The SDK only knows the coins it loaded at start-up, and `Info.subscribe` and `Exchange.order`
raise `KeyError` for any other name.

- **HIP-3 (builder dex) perps** such as `xyz:XYZ100`: name the dexes when you build both
  objects, then move USDC onto that dex first.

  ```python
  info = Info(URL, perp_dexs=["", "xyz"])
  exchange = Exchange(wallet, URL, perp_dexs=["", "xyz"])
  exchange.send_asset(wallet.address, "", "xyz", "USDC", 100.0)  # first dex -> xyz
  exchange.market_open("xyz:XYZ100", True, 0.001)
  ```

- **Spot** pairs (`@107`, `PURR/USDC`) are loaded by default. Buy with spot USDC:
  `exchange.usd_class_transfer(100, False)` moves it from perp to spot.

- **HIP-4 outcome sides** (`#<10 × outcome + side>`, listed by `{"type": "outcomeMeta"}`) are not
  in `spotMeta`, so register each one before trading it. The order asset is
  `100000000 + enc`, sizes are whole shares, prices lie strictly between 0 and 1, and an order
  must be worth at least 10 USDC. Shares are bought with spot USDC.

  ```python
  coin = "#114920"
  asset = 100_000_000 + int(coin[1:])
  exchange.info.name_to_coin[coin] = coin
  exchange.info.coin_to_asset[coin] = asset
  exchange.info.asset_to_sz_decimals[asset] = 0
  exchange.usd_class_transfer(50, False)            # perp -> spot
  exchange.market_open(coin, True, 150, None, 0.05)  # 150 Yes shares
  exchange.market_open(coin, False, 150, None, 0.05) # sell them back
  ```

  Register the coin in the `Info` you subscribe with as well (`info.name_to_coin[coin] = coin`)
  before `info.subscribe({"type": "l2Book", "coin": coin}, ...)`. `market_close` is for perps
  only and returns `None` for a spot or outcome coin; sell instead.

Notes:

- On a custom URL the SDK signs as **testnet** (`source: "b"`). That is Shadowbook's default `--default-source testnet`, so no flag is needed.
- Agent (API) wallets: register the agent through `approve_agent` as on mainnet, or with `POST /shadowbook/agents`. Read balances, positions and orders with the master's address (`Exchange(agent, ..., account_address=master)`, then `info.user_state(master)`): the agent's own address holds nothing here, as on mainnet, and the server logs a warning when a read names it.
- A larger end-to-end check (modify, trigger orders, TP/SL brackets, isolated margin, websocket order updates) is `tools/e2e_python_sdk.py --base-url http://127.0.0.1:3001`.
- Pin your bot's reasoning to the recording with `POST /shadowbook/annotate`; see "Flight Recorder" in the [README](../../README.md#flight-recorder) and `tools/annotate_order.py`.
