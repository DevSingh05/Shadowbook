# Demo

One script that runs Shadowbook with something to look at: a server, a small market-making bot
trading BTC, ETH and SOL with paper money, the web dashboard and the
[terminal dashboard](../json-render-tui/).

```sh
pip install hyperliquid-python-sdk     # the bot uses the official SDK
tools/demo/demo.sh start
```

| Command | What it does |
|---|---|
| `demo.sh start` | Server, bot, web dashboard (http://127.0.0.1:8077) and terminal dashboard, each in a Terminal window |
| `demo.sh tui` | The terminal dashboard on the live server |
| `demo.sh scope` | The built-in telemetry TUI, following the live session |
| `demo.sh replay` | Replays the session `start` is recording, checks it is deterministic, prints the report |
| `demo.sh backtest [speed]` | The bot against the bundled BTC recording at 20x (or `speed`), then the report |
| `demo.sh recorded` | A second server on port 3002 playing that recording at half speed, a bot on it, and the terminal dashboard |
| `demo.sh stop` | Stops everything the demo started |

The launcher builds the optimized release binary with Cargo. `start` and `recorded` open
Terminal windows on macOS. Elsewhere they start a detached tmux session and print
its attach command, or print separate commands when tmux is unavailable. Set `SB_PYTHON` to the Python that has the SDK if it is not
`python3`.

## What the pieces are

- **`demo_bot.py`** quotes a bid and an ask at the touch, now and then takes liquidity in a
  random direction, and keeps a stop loss and a take profit on its position. Its key is random
  and thrown away. `--coins`, `--sleep` and `--until-feed-ends` are what `backtest` uses.
- **`dashboard/index.html`** is a single page that polls the server: the book ladder, a price
  chart with fills and orders, the account, a deposit-adjusted PnL curve, open orders and fills, with a coin
  and an account selector. Serve the folder with any static server.

## Reading the backtest

`backtest` plays 3 minutes 10 seconds of recorded BTC market data fast and lets the bot decide
as quickly as it can. Fills use the same rules as a live run. Two things to know:

- **Results differ from run to run.** The bot runs on a real clock, so its timing against the
  sped-up market shifts, and it places some orders at random. The "deterministic" line means
  that run's recording replays identically, not that two backtests agree.
- **Speed is capped by the bot.** At 20x it makes roughly one decision per 1.6 seconds of market
  time.
