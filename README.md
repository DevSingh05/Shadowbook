# Shadowbook

A paper exchange that answers like Hyperliquid. Point your bot at Shadowbook by changing one URL and it trades fake money against the real, live mainnet order book.

> **Status: early development.** Nothing here is usable yet. Progress is tracked in the [issues](../../issues).

## Why

Testing a trading bot on Hyperliquid today means one of three things: backtests that don't match live behaviour, a testnet whose market looks nothing like mainnet, or real money. Shadowbook is the fourth option: real market data, real rules, fake money.

## What it will do

- Mirror Hyperliquid's `/info`, `/exchange` and websocket API, so existing bots and SDKs work unmodified.
- Fill orders against the live mainnet book: limit orders wait in the queue, large orders fill partly, taker orders walk the book.
- Charge real fees and real hourly funding, and liquidate positions by Hyperliquid's margin rules.
- Record every decision and fill so a run can be replayed and inspected in a terminal UI.

## What it won't do

- Simulate sub-100ms strategies honestly. It is built for bots that decide in seconds or minutes.
- Claim to be identical to mainnet. Queue position is estimated from public data, and the measured error against real fills will be published.

## Layout

See [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md). The API specification the mirror is built from lives in [docs/spec/](docs/spec/).

## License

MIT
