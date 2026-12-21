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
| `demo.sh backtest [speed]` | A repeatable BTC backtest. An explicit speed selects wall-clock playback instead |
| `demo.sh recorded` | A second server on port 3002 playing that recording at half speed, a bot on it, and the terminal dashboard |
| `demo.sh stop` | Stops everything the demo started |

The launcher builds the optimized release binary with Cargo. `start` and `recorded` open
Terminal windows on macOS. Elsewhere they start a detached tmux session and print
its attach command, or print separate commands when tmux is unavailable. Set `SB_PYTHON` to the Python that has the SDK if it is not
`python3`.

## What the pieces are

- **`demo_bot.py`** quotes a bid and an ask at the touch, now and then takes liquidity in a
  random direction, and keeps a stop loss and a take profit on its position. Live demos use a fresh key. The strategy-clock demo uses a publicly known test key only on a local replay. Never fund that address. `--coins`, `--sleep` and `--until-feed-ends` are what `backtest` uses.
- **`dashboard/index.html`** is a single page that polls the server: the book ladder, a price
  chart with fills and orders, the account, a deposit-adjusted PnL curve, open orders and fills, with a coin
  and an account selector. Serve the folder with any static server.

## Reading the backtest

`demo.sh backtest` uses the strategy clock. The server pauses at the first book,
and the bot asks for the next one after each decision. A synchronous order,
modify or cancel advances through its simulated latency before returning.
Market events during that delay still affect fills. A slow computation between
orders costs no exchange time.

The demo fixes the random seed, test identity and signing nonces. On the bundled
190-second BTC tape, two local runs each made 122 decisions and 54 fills and
produced byte-identical session files. CI compares the files from two fresh
directories. `demo.sh backtest 20` keeps the original wall-clock mode for testing
how quickly a bot can react to accelerated playback.

### Drive another Python strategy

From the checkout, start a dedicated server.

```sh
shadowbook serve --replay fixtures/ws/BTC.all.jsonl --replay-pace strategy \
  --no-persist --no-rate-limit --record ./data/trial-1
```

Wrap a single-threaded SDK loop in the clock context. The adapter uses the
SDK's timestamp function for deterministic nonces and restores it on exit.
Use a dedicated process and a repeatable test-only wallet.

```python
from tools.demo.strategy_clock import StrategyClock
from hyperliquid.info import Info

url = "http://127.0.0.1:3001"
with StrategyClock(url) as clock:
    info = Info(url, skip_ws=True)
    while not clock.ended:
        book = info.l2_snapshot("BTC")
        print(book["time"], book["levels"][0][0]["px"])
        # Run one strategy decision here, including any synchronous orders.
        clock.advance()
```

Use `clock.advance(to_ms=timestamp)` to request a particular exchange time.
Pass `admin_token=...` to `StrategyClock` when the admin API requires it.
For byte comparisons use separate, empty recording directories. Reusing
one directory adds a session suffix to prevent overwriting the previous run.

## One order, two kinds of 502

Run `python3 -m shadowbook.demo` after installing `shadowbook[hyperliquid]` 0.1.2 or later. The
[README example](../../README.md#break-it-on-purpose) shows the commands.
The script starts two isolated local strategy replays on the same BTC data.
Both orders receive a 502. Only the order that never reached the exchange
is retried. The example checks the final fill count and position size.

## MCP checks

| Script | Does |
|---|---|
| `python3 tools/demo/agent_eval.py` | Scripted agent scenarios over MCP on stdio and over Streamable HTTP, in the 2025-11-25 handshake and in stateless 2026-07-28 (`--transport stdio|http|both`, `--protocol 2025-11-25|2026-07-28|both`; open, bracket, partial close, flip, risk-limit refusal and recovery, sub-account, and four named agents on one endpoint), offline; exits 1 on a failure. In CI. |
| `python3 tools/demo/mcp_reply_sizes.py` | Bytes of a typical reply of every MCP tool (a proxy for tokens), largest first; `--show TOOL` prints replies, `--json FILE` saves the sizes |

Both start their own server on a free port with the bundled BTC recording and need a release build; `mcp_client.py` is the small MCP client they share.

## README media

All three run offline on the bundled recordings.

| Script | Makes | Needs |
|---|---|---|
| `tools/demo/gif.sh` | `docs/img/demo.gif`: the dashboard and the Quickstart snippet (`gif/bot.py`) on `fixtures/ws/BTC.all.jsonl`; the tapes are `gif/*.tape` | vhs (with ttyd and ffmpeg), Node for the dashboard, `SB_PYTHON` with the Python SDK; port 3001 free |
| `python3 tools/demo/mcp_transcript.py --url URL` | the README's MCP transcript, against a server started on `fixtures/ws/ETH.all.jsonl` (command in the script) | a release build |
| `tools/demo/social-preview.sh` | `docs/img/social-preview.png` (1280x640) from `social-preview.html` | Chrome or Chromium (`CHROME=...`) |
