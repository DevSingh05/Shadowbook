# Terminal dashboard

A live terminal view of a running Shadowbook server: the mirrored order book, the account, its
orders with their place in the queue, and its fills. Built with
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

Use a wide terminal: it is laid out for about 160 columns. Colours need a true-colour terminal.

`npm run frame` (or `node app.ts --headless [tab]`) prints one frame as text and exits, which is
how the layout is checked without a terminal. `KEYS=tab,right` presses keys first.

## What is on screen

| Tab | Shows |
|---|---|
| Overview | Mid price, equity, session PnL and fill count as large numbers with a chart each; a liquidity heat strip; the price with your fills and orders drawn on it; the order book ladder; your chosen metrics; open orders with a queue bar |
| Order book | 20 levels a side, a depth chart, bid/ask imbalance, spread history |
| Fills | Queue fills against book-walk fills, the trade tape, every fill with fee and closed PnL |
| Accounts | Every paper account; selecting one moves the whole dashboard to it. Buttons add paper USDC |
| Health & chaos | Feed status, gaps, the recording, and buttons that inject faults. The page turns red while chaos is on |
| Customize | Tick which of 18 metrics the Overview shows |
| Help | What each part of Shadowbook does |

Keys: `←` `→` switch tabs, `Tab` moves to the next control (the coin switcher is the first one
after the tabs), `↑` `↓` move in lists, `Space` or `Enter` presses, `Ctrl+C` quits.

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

Run `node test/frames.mjs` after installing dependencies to compare seven
offline frames, keyboard paths and the web dashboard with a funded account.
Use `node test/frames.mjs --update` to capture intentional layout changes.
