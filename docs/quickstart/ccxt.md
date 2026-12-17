# Quickstart: ccxt

ccxt's `hyperliquid` class (and `ccxt.pro` for websockets) runs on Shadowbook with no code change. You override its URLs and start Shadowbook with `--default-source mainnet`, because ccxt signs as mainnet.

Verified 2026-11-21 with ccxt 4.5.93 (Python), Python 3.12, against a local replay server: the script below was run as written, with `REPLAY = True`. The live-mode run of a longer flow (34 REST and websocket steps) is in [docs/compat/ccxt.md](../compat/ccxt.md).

## 1. Install and start Shadowbook

```sh
pip install shadowbook                              # or: cargo install shadowbook, or a release binary (see the README)
shadowbook serve --default-source mainnet           # live mainnet data on http://127.0.0.1:3001
```

Offline, against the BTC recording that ships in the pip package:

```sh
shadowbook serve --default-source mainnet --record data/recordings \
  --replay "$(python3 -c 'import shadowbook; print(shadowbook.recording())')"
```

In a checkout of the repository (`git clone https://github.com/DevSingh05/Shadowbook`, then `tools/install.sh` to build from source) the same recording is `fixtures/ws/BTC.all.jsonl`.

## 2. Install ccxt

```sh
python3 -m venv .venv
.venv/bin/pip install ccxt eth-account
```

## 3. Trade

Save as `paper_ccxt.py`:

```python
import ccxt
from eth_account import Account

URL = "http://127.0.0.1:3001"
REPLAY = False  # set True when the server runs with --replay (see the note below)

acct = Account.create()  # throwaway key; Shadowbook funds it with 10000 USDC on first read
ex = ccxt.hyperliquid({"walletAddress": acct.address, "privateKey": acct.key.hex()})
ex.urls["api"]["public"] = URL
ex.urls["api"]["private"] = URL
if REPLAY:
    ex.options["fetchMarkets"]["types"] = ["spot", "swap"]

ex.load_markets()
print("balance:", ex.fetch_balance()["USDC"])
ex.set_leverage(5, "BTC/USDC:USDC")

mid = float(ex.fetch_ticker("BTC/USDC:USDC")["last"])
buy = ex.create_order("BTC/USDC:USDC", "market", "buy", 0.001, mid)  # ccxt needs a price for market orders
print("market buy:", buy["info"])

bid = ex.create_order("BTC/USDC:USDC", "limit", "buy", 0.001, round(mid * 0.95))
print("resting:", bid["id"], [o["id"] for o in ex.fetch_open_orders("BTC/USDC:USDC")])
ex.cancel_order(bid["id"], "BTC/USDC:USDC")

close = ex.create_order("BTC/USDC:USDC", "market", "sell", 0.001, mid, {"reduceOnly": True})
print("close:", close["info"])
print("positions:", ex.fetch_positions(["BTC/USDC:USDC"]))
print("balance:", ex.fetch_balance()["USDC"])
```

```sh
.venv/bin/python paper_ccxt.py
```

Output of the replay run:

```text
balance: {'total': 10000.0, 'used': 0.0, 'free': 10000.0}
market buy: {'filled': {'totalSz': '0.001', 'avgPx': '59240.0', 'oid': 1}}
resting: 2 ['2']
close: {'filled': {'totalSz': '0.001', 'avgPx': '59239.0', 'oid': 3}}
positions: []
balance: {'total': 9999.933838, 'used': 0.0, 'free': 9999.933838}
```

**Replay note.** By default `load_markets` also asks for every HIP-3 dex's markets. `fixtures/info` now holds a `metaAndAssetCtxs` capture for every dex `perpDexs` and `allPerpMetas` list (issue #42), so the default call works on a replay server (checked with ccxt 4.5.93: 20 markets, 4 spot and 16 swap, from the trimmed captures). `REPLAY = True` is no longer needed; it only limits ccxt to core perps and spot.

## 4. Watch it

```sh
shadowbook scope latest      # newest session under ./data/recordings
shadowbook scope --live      # follow the running server
```

## Your own bot

The whole change:

```python
ex.urls["api"]["public"] = "http://127.0.0.1:3001"
ex.urls["api"]["private"] = "http://127.0.0.1:3001"
ex.urls["api"]["ws"] = {"public": "ws://127.0.0.1:3001/ws"}   # ccxt.pro only
```

- **Do not** call `set_sandbox_mode(True)`. It switches to testnet URLs and testnet signing.
- **Run the server with `--default-source mainnet`.** On the default `testnet`, the REST flow still works but ccxt's first `approveBuilderFee` is refused and, on the very first order, a phantom account can be created for the wrong signer until `fetch_balance` resolves it. Details in [compat/ccxt.md, "Signing"](../compat/ccxt.md#signing).
- Market orders need a price argument; ccxt sends an IOC limit 5% through it.
- `watch_orders` and `watch_my_trades` resolve only on frames that arrive after the call, as on mainnet.
- `watch_order_book` subscribes to the default `l2Book`, which mainnet (and so Shadowbook) pushes about every 12 s: in a 90 s run it resolved 7 times while `watch_ticker` resolved 94. Post-only quotes priced from it are often refused ("Post only order would have immediately matched"). For the 0.5 s stream (5 levels), pass the subscription yourself: `ex.watch_order_book("BTC/USDC:USDC", None, {"subscription": {"type": "l2Book", "coin": "BTC", "fast": True}})` (29 updates in 15 s against 1), or read `fetch_order_book` before quoting.
- Shadowbook keeps mainnet's IP limit, 1200 weight a minute shared by every client on the machine. `load_markets` alone is 14 requests of weight 20 (280): three bots starting at once on one machine got `429` (body `null`, as on mainnet) during startup. Start them a minute apart, or run the server with `--no-rate-limit`.
- ccxt attaches its builder fee (1 bp, approved automatically on first use) to every order. Each fill's `fee` includes it and `builderFee` shows that share, as on mainnet, so the quickstart's round trip costs 4.5 + 1 bp per side.

What was tested, wire samples and what was not: [docs/compat/ccxt.md](../compat/ccxt.md). The script used there is `tools/compat/ccxt/ccxt_flow.py --base-url http://127.0.0.1:3001`.
