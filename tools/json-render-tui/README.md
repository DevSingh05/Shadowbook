# Terminal dashboard

A live terminal view of a running Shadowbook server: the mirrored order book, the account, its
orders with their place in the queue, and its fills; and, for a server with many bots or agents
on it, a leaderboard of every account and a detail page for any one of them. Built with
[`@json-render/tui`](https://github.com/vercel-labs/json-render): every second the app reads the
server and rebuilds the whole screen as a JSON spec, which json-render draws.

It is a client of the public and admin APIs, like any bot. It never touches the engine.

## Run it

Node 24 or newer (the app is TypeScript run directly by Node). With `shadowbook serve` running:

```sh
cd tools/json-render-tui
npm ci --ignore-scripts
npm start
```

| Setting | Default | |
|---|---|---|
| `SB_URL` | `http://127.0.0.1:3001` | The server to watch |
| `SB_USER` | the newest account | Start on this address |
| `SB_COINS` | `BTC,ETH,SOL` | Coins offered by the switcher |
| `SB_COIN` | the first of `SB_COINS` | Coin shown at start |
| `SB_WINDOW` | `allTime` | Leaderboard and Account detail window: `day`, `week`, `month` or `allTime` |
| `SB_SORT` | `pnl` | Leaderboard order: `pnl`, `roi`, `vlm` or `accountValue` |

Use a wide terminal: it is laid out for about 160 columns. Colours need a true-colour terminal.

`npm run frame` (or `node app.ts --headless [tab]`) prints one frame as text and exits, which is
how the layout is checked without a terminal. `KEYS=tab,right` presses keys first. `npm run html
-- [tab]` prints the frame as an HTML page with its colours, each cell a fixed box, for a browser
to screenshot; `docs/img/dashboard-leaderboard.png` and `dashboard-account.png` were made that way
from the test fixtures.

## What is on screen

| Tab | Shows |
|---|---|
| Overview | Mid price, equity, session PnL and fill count as large numbers with a chart each; a liquidity heat strip; the price with your fills and orders drawn on it; the order book ladder; your chosen metrics; open orders with a queue bar |
| Order book | 20 levels a side, a depth chart, bid/ask imbalance, spread history |
| Fills | Queue fills against book-walk fills, the trade tape, every fill with fee and closed PnL |
| Accounts | Every paper account; selecting one moves the whole dashboard to it. Buttons add paper USDC |
| Leaderboard | Every account ranked by PnL, ROI, volume or account value over a day, a week, a month or all time, from `GET /shadowbook/leaderboard`. Tiles for the account count (how many are up and down), total PnL, total volume and the leader; a bar per account either side of zero, or the best and the worst when they do not all fit. Selecting a row moves the whole dashboard to that account |
| Account detail | The selected account in the same window: equity, window PnL, volume and rank; equity and PnL curves from `/info` `portfolio`; positions, open orders and recent fills on every coin, not only the one on screen; its agent wallets; and its challenge rules from `GET /shadowbook/accounts/<addr>/rules`, each limit as a gauge of how much is used, with the breach message when the account is locked |
| Health & chaos | Feed status, the primary and standby upstream connections, gaps, the recording, every fault injection setting with how often it fired, and buttons that inject faults. The page turns red while any chaos is on |
| Customize | Tick which of 18 metrics the Overview shows |
| Help | What each part of Shadowbook does |

Keys: `←` `→` switch tabs, `Tab` moves to the next control (the coin switcher is the first one
after the tabs; on Leaderboard the window, then the sort, then the table), `↑` `↓` move in lists,
`Space` or `Enter` presses or picks the highlighted row, `Ctrl+C` quits.

## Many bots on one server

The leaderboard is one request a second however many accounts there are: each row carries every
window's PnL, ROI and volume, so changing the window or the sort redraws at once without asking
the server again. The order is the server's: highest first, ties by address. For the selected
account each poll adds two requests, `portfolio` and `rules`. Against a server
from before these routes the leaderboard ranks `GET /shadowbook/accounts` by session PnL and says
so, and the challenge panel says it needs a newer server.

## The queue bar

Each resting order in Open orders shows `ahead~ 2.555 of 16.4 BTC`: of the size resting at that
price, how much the engine estimates is in front of the order. Green is near the front. The `~`
is the same warning as in `shadowbook scope`: it is an estimate, because the public feed shows
totals per price and not individual orders. The numbers come from
`GET /shadowbook/accounts/<addr>/queue`; against a server without that route the row says so.

## Good to know

- On a replayed recording (`serve --replay`) the header reads `REPLAY` and only the coins in
  the recording are offered.
- With chaos on, some of the dashboard's own requests fail too. It retries and keeps the last
  good data on screen.
- The Fund buttons add paper money, and `shadowbook report` counts deposits as profit.
- Dependencies are pinned to exact versions. `--ignore-scripts` skips their install scripts;
  none are needed.

The solid part of a queue bar is ahead even under the optimistic estimate.
The shaded band spans the optimistic and pessimistic bounds. The vertical
marker shows the point estimate. Session PnL comes from the server and
excludes deposits and transfers into or out of the default perp balance.

Run `node test/frames.mjs` after installing dependencies to compare nine
offline frames, keyboard paths and the web dashboard with a funded account.
It also checks every leaderboard window and sort, 64 accounts, a locked
challenge and a server without the leaderboard and rules routes.
Use `node test/frames.mjs --update` to capture intentional layout changes.
