# Quickstart: Freqtrade

[Freqtrade](https://github.com/freqtrade/freqtrade) trades Hyperliquid through ccxt, so it runs on Shadowbook with no code change: you override ccxt's URLs in the config and start Shadowbook with `--default-source mainnet`. Run Freqtrade in **live** mode (`"dry_run": false`). Its dry-run mode simulates fills inside Freqtrade and never sends an order, so it would not test anything here. Against Shadowbook, live mode trades paper money on localhost.

Verified 2026-12-17 with Freqtrade 2026.11 (ccxt 4.5.97, Python 3.12) against a live-mode Shadowbook: `tools/compat/freqtrade/run.sh --funding` passed 18 of 18 steps. Full results: [docs/compat/freqtrade.md](../compat/freqtrade.md).

## 1. Start Shadowbook

```sh
pip install shadowbook                          # or: cargo install shadowbook, or a release binary (see the README)
shadowbook serve --default-source mainnet       # live mainnet data on http://127.0.0.1:3001
```

The scripted check in step 5 is in the repository; clone it for that (`git clone https://github.com/DevSingh05/Shadowbook`).

ccxt signs as mainnet whatever URL it talks to, hence `--default-source mainnet`. Use live mode: Freqtrade needs candles (`candleSnapshot` and the `candle` websocket), which a `--replay` server only has for the recorded coin and window.

## 2. Install Freqtrade

```sh
python3.12 -m venv .venv
.venv/bin/pip install freqtrade eth-account     # eth-account only to make a key
.venv/bin/python -c "from eth_account import Account; a = Account.create(); print(a.address, a.key.hex())"
```

The key is a throwaway. Shadowbook funds a new address with 10000 USDC the first time it is read.

## 3. Configure

The exchange part of `config.json`. Everything else is a normal futures config:

```json
"trading_mode": "futures",
"margin_mode": "isolated",
"stake_currency": "USDC",
"dry_run": false,
"exchange": {
  "name": "hyperliquid",
  "walletAddress": "0x...",
  "privateKey": "0x...",
  "ccxt_config": {
    "urls": {"api": {
      "public": "http://127.0.0.1:3001",
      "private": "http://127.0.0.1:3001",
      "ws": {"public": "ws://127.0.0.1:3001/ws"}
    }}
  },
  "pair_whitelist": ["BTC/USDC:USDC", "ETH/USDC:USDC"]
}
```

Freqtrade passes `ccxt_config` to all three of its ccxt instances (REST, async and the websocket one it uses for candles), so these four lines are the whole change. Stoploss on exchange works with `"stoploss": "limit"` and `"stoploss_on_exchange": true`; Freqtrade has no market stop type for Hyperliquid.

## 4. Run

```sh
.venv/bin/freqtrade trade -c config.json --strategy YourStrategy
```

At startup the log shows the URL override and Freqtrade's account check:

```text
Applying additional ccxt config: {'options': {'defaultType': 'swap'}, 'urls': {'api': {'public': 'http://127.0.0.1:3001', ...
Time offset to Hyperliquid is 0ms.
Wallets synced.
```

## 5. The scripted check

`tools/compat/freqtrade/run.sh` installs Freqtrade 2026.11 in a venv, writes a config with a fresh key, starts `freqtrade trade` and drives it through Freqtrade's REST API: forced entries (market and limit, long and short, leverage 2, 3 and 5), stoploss on exchange, a canceled entry, a stop fired by moving the mark, an added entry, a partial exit, a forced exit, a restart with an open trade and a strategy session. It then checks Freqtrade's trades against Shadowbook's fills and account value.

```sh
shadowbook serve --default-source mainnet       # first terminal
tools/compat/freqtrade/run.sh                   # second terminal; add --funding to hold a trade across a funding hour
```

## Things to know

- **Use live mode.** `"dry_run": true` never reaches Shadowbook's order path.
- Freqtrade has no testnet or demo switch for Hyperliquid (`"demo_trading": true` is refused at startup); the URL override is the way in.
- **`Could not cancel stoploss order` after an exit is expected.** Freqtrade sends the exit first and cancels the stop afterwards; by then Hyperliquid has canceled the reduce-only stop itself (`reduceOnlyCanceled`), so the cancel answers `Order was never placed, already canceled, or filled`. Mainnet does the same; Freqtrade logs the error and carries on. Details in [compat/freqtrade.md](../compat/freqtrade.md#stop-cancel-errors).
- `freqtrade download-data` refuses Hyperliquid ("Hyperliquid does not support downloading trades or ohlcv data"), on Shadowbook as on mainnet. Backtest data has to come from elsewhere.
- Unified accounts: with `shadowbook serve --unified-accounts`, Freqtrade logs `Unified Hyperliquid account detected.` and reads the spot balance, as it does on mainnet.

## Watch it

```sh
shadowbook scope latest
```
