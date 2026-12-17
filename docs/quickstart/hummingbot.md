# Quickstart: Hummingbot

Hummingbot's `hyperliquid_perpetual` connector hardcodes `https://api.hyperliquid.xyz`, so it needs a small change: either a 4-line source patch that reads the URLs from environment variables, or setting two constants before the connector is built. Shadowbook ships both.

Verified 2026-11-21: `tools/compat/hummingbot/hb_connector_flow.py` (the in-memory override) passed 12 of 12 steps against a live Shadowbook started with `--default-source mainnet`, using the Hummingbot `3351ada` checkout and venv that `setup_hb.sh` had built earlier. `setup_hb.sh` itself was not re-run from scratch for this page. The interactive Hummingbot CLI has not been tested against Shadowbook. Full results: [docs/compat/hummingbot.md](../compat/hummingbot.md).

You need `git`, [`uv`](https://docs.astral.sh/uv/) (the setup script makes a Python 3.12 venv with it) and a C compiler for Hummingbot's Cython modules. conda is not needed.

## 1. Start Shadowbook

```sh
git clone https://github.com/DevSingh05/Shadowbook && cd Shadowbook   # the patch and scripts below are in the repository
pip install shadowbook                          # or: cargo install shadowbook, a release binary, or tools/install.sh to build from source
shadowbook serve --default-source mainnet       # live data on http://127.0.0.1:3001
```

With the URL patched, Hummingbot believes it talks to mainnet and signs as mainnet, hence `--default-source mainnet`. (The default `testnet` also worked in testing, because Hummingbot reads its balance before it signs anything.) Use live mode, the only mode tested with Hummingbot. A `--replay` server answers `/info` from captured responses and returns HTTP 500 for the HIP-3 dexes it has none for, which the connector asks about at startup unless `hb_connector_flow.py` gets `--no-hip3`.

## 2. Build Hummingbot with the patch

In a second terminal:

```sh
tools/compat/hummingbot/setup_hb.sh .research/hummingbot
```

This clones Hummingbot at `3351ada`, makes `.research/hummingbot/venv`, installs the dependencies this connector needs, builds the Cython modules (a few minutes) and applies `hummingbot-hyperliquid-url.patch`.

## 3. Run the connector against Shadowbook

```sh
.research/hummingbot/venv/bin/python tools/compat/hummingbot/hb_connector_flow.py \
    --hb-dir .research/hummingbot/hb --base-url http://127.0.0.1:3001 --log hb_capture.jsonl
```

It builds `HyperliquidPerpetualDerivative` with a throwaway key, runs it on Hummingbot's own `Clock`, and goes through start, balances, leverage, a resting limit order and its cancel, a market buy and a close. The end of a passing run:

```text
OK   market sell (close) fill: price 57976.0 amount 0.00025
OK   positions (after close): {}
OK   balances (end): {"USD": "9999.982704"}

12/12 steps OK
```

## 4. Watch it

```sh
shadowbook scope latest
```

## Your own Hummingbot setup

With the patch applied (step 2 does this), point the connector at Shadowbook through the environment and keep using the **mainnet** connector, `hyperliquid_perpetual`:

```sh
export HYPERLIQUID_PERPETUAL_BASE_URL=http://127.0.0.1:3001
export HYPERLIQUID_PERPETUAL_WS_URL=ws://127.0.0.1:3001/ws
```

Without patching the source, set the constants before the connector is created:

```python
from hummingbot.connector.derivative.hyperliquid_perpetual import hyperliquid_perpetual_constants as CONSTANTS
CONSTANTS.PERPETUAL_BASE_URL = "http://127.0.0.1:3001"
CONSTANTS.PERPETUAL_WS_URL = "ws://127.0.0.1:3001/ws"
```

Known gaps, from the compat run:

- The full CLI (`bin/hummingbot.py`) needs the complete dependency set from Hummingbot's `setup.py`, which `setup_hb.sh` does not install.
- On a freshly started Shadowbook, the first `trades` websocket frame can be empty and the connector logs one `TypeError` from `parse_symbol`, then carries on.
- Not tested: strategies, `api_wallet` mode.
- Tested 2026-12-17 (same checkout, live, 28 minutes): `LIMIT_MAKER` quotes at the touch filled through the queue (42 of 43 fills maker, partial fills included, 1.5 bp each) and arrived as `OrderFilled` events; the 06:00 UTC funding arrived as `FundingPaymentCompleted` (rate 0.0000125, mainnet's for that hour). The connector's balance equalled `accountValue` (9999.902191), and the account's fills, fees and funding summed to it exactly. Hummingbot asks `maxBuilderFee`, gets 0 and sends no builder fee.
