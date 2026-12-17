# Quickstart: LLM agents over MCP

`shadowbook mcp` is a [Model Context Protocol](https://modelcontextprotocol.io) server. An agent
in any MCP client (Claude Code, Claude Desktop, your own) gets tools to read the live market and
paper-trade on it. Orders go to your local Shadowbook, never to Hyperliquid.

## Set up

```sh
shadowbook serve                                  # terminal 1: the paper exchange
claude mcp add shadowbook -- shadowbook mcp       # Claude Code
```

`shadowbook` comes from `pip install shadowbook`, `cargo install shadowbook`, a release binary or
`tools/install.sh` (see [Install and run](../../README.md#install-and-run)). An MCP client starts
the command itself, so `shadowbook` has to be on the `PATH` that client sees; if it was installed
into a virtual environment, give the full path (`which shadowbook`) as the command. Claude Desktop can also install the MCP bundle `shadowbook-<version>.mcpb` from a
GitHub release: it carries the binaries and asks for the server URL, an admin token and optional
order, position and coin limits. The exchange itself still runs with `shadowbook serve`.

For Claude Desktop or another client, add a stdio server:

```json
{
  "mcpServers": {
    "shadowbook": { "command": "shadowbook", "args": ["mcp"] }
  }
}
```

On first start it creates a throwaway signing key in `~/.shadowbook/mcp-key` (mode 0600). One key
is one paper account, so `--key-file` gives a second agent its own account. `--url` points at a
server on another port; `--admin-token` (or `SHADOWBOOK_ADMIN_TOKEN`) is needed only if the server
has one.

### Over HTTP

For frameworks that connect by URL, or agents in another process or container, serve MCP over
Streamable HTTP instead of stdio:

```sh
shadowbook mcp --http 127.0.0.1:3010              # http://127.0.0.1:3010/mcp
SHADOWBOOK_MCP_TOKEN=... shadowbook mcp --http 0.0.0.0:3010   # any other bind needs a token
```

One endpoint speaks both protocol eras (see [Protocol versions](#protocol-versions)); each POST
picks its era. For a client that opens with `initialize` (2025-11-25 and earlier):

- `initialize` returns an `MCP-Session-Id` that later requests repeat. A request without it gets
  400, and an ended or unknown session gets 404.
- Each request is answered with JSON. Notifications are answered with 202.
- `GET` opens the session's Server-Sent Events stream, where resource updates arrive (one stream
  per session).
- `DELETE` ends the session.
- With a token set, every request needs `Authorization: Bearer <token>`. Without one, a browser
  `Origin` that is not loopback is refused, against DNS rebinding.
- Sessions idle for 30 minutes end.

For a 2026-07-28 client there is no session:

- Every request is its own POST. The `MCP-Protocol-Version` and `Mcp-Method` headers, and
  `Mcp-Name` for `tools/call`, `prompts/get` and `resources/read` (plain, or `=?base64?...?=`),
  must match the body, or the answer is 400 with `HeaderMismatch` (-32020).
- An unknown method gets 404; a malformed request or an unsupported version gets 400.
- `subscriptions/listen` is answered with a Server-Sent Events stream that stays open. Closing it
  ends the subscription.
- An `MCP-Session-Id` header is ignored. `GET` and `DELETE` without a session get 405.
- The token and Origin rules are the same as above.
- Requests that name no client share the default client's state (one active sub-account and
  one journal), as one stdio process would. Name each agent to give it its own (next section).

Framework recipes (Claude Agent SDK, OpenAI Agents SDK, LangChain, Cursor, VS Code) are in
[mcp-frameworks.md](mcp-frameworks.md).

### Many agents on one endpoint

One `shadowbook mcp --http` endpoint can serve many agents, each with its own paper account,
active sub-account, journal, resource subscriptions, halt and limits. Nothing one agent does
shows up for another. This holds on both protocol eras, and across any number of sessions an
agent opens.

**How a request is assigned to an agent ("client"):**

1. **By its bearer token**, when the operator gives each agent its own token in a clients file.
   The token decides the client. A request that also names a different client is refused
   (403).
2. **By the name it sends**: the `Shadowbook-Client: <name>` header, or for clients that cannot
   set headers, `_meta["io.github.devsingh05.shadowbook/client"]` in each request's params.
   Accepted only where a name cannot be used to take over someone else's account (see the
   table below).
   - A name is 1 to 64 letters, digits, `.`, `_` or `-`, starting with a letter or digit.
   - A header and a `_meta` name that differ are refused (400), and so is the header sent twice.
3. **Neither**: the default client, which signs with `--key-file` exactly as before.
   - Stateless (2026-07-28) requests share its state.
   - Each handshake session gets its own state on that one account.
   - One local agent needs no configuration.

A handshake session belongs to the client that opened it. Using its `MCP-Session-Id` as
another client, or with no name, is refused (403). A client that reconnects with the same name
or token gets the same account and journal back, whichever protocol it now speaks.

**When a name needs a token of its own.** A bare name proves nothing, so the server accepts it
only where that cannot hand one person's account to another:

| Endpoint | No name | A name with no token of its own |
|---|---|---|
| Loopback, no token | Default client | Accepted: one person's agents on one machine |
| Loopback, `--http-token` | Default client (token required) | Accepted (token required) |
| Not loopback, no token | Refused at start | Refused at start |
| Not loopback, `--http-token` only | Default client | **403**, with the commands to set up per-client tokens |
| Any bind, `--http-clients` | Default client, if `--http-token` is also set; else 401 | 403 for a name in the clients file (only its token is that client); other names as in the rows above |
| Not loopback, `--allow-unauthenticated-client-names` | Default client | Accepted, and the server warns at start that anyone holding the shared token can act as any client |

The start-up line says which mode the endpoint is in: `single client`, `named clients (loopback,
unauthenticated)` or `per-client tokens`.

**Operator setup for N agents with their own tokens.** Add each agent; the token is printed
once, and the file keeps only its SHA-256:

```sh
shadowbook mcp-clients add alice
shadowbook mcp-clients add bob
shadowbook mcp-clients add carol
shadowbook mcp --http 0.0.0.0:3010 --http-clients ~/.shadowbook/mcp-clients.toml
```

```text
client:  alice
token:   3f9c0b7d21e84a55...(64 hex digits)
header:  Authorization: Bearer 3f9c0b7d21e84a55...
```

- Each agent sends `Authorization: Bearer <its token>`, and nothing else is needed: the token
  names it.
- `add` writes `~/.shadowbook/mcp-clients.toml` (`--clients-file` to choose another) with mode
  0600, in a 0700 directory when it creates one.
- `shadowbook mcp-clients rotate alice` prints a new token; the old one stops working.
- A running endpoint re-reads the file when it changes, so `add`, `rotate` and `remove` take
  effect at the next request, with no restart. A session opened with a rotated token is
  refused from then on. If the file stops parsing, the endpoint keeps the clients it had and
  says so; if it disappears, no per-client token works until it is back.
- Limits per agent go in its table, with the names of the `mcp` flags (`max_order_notional`,
  `coins`, `max_position_notional`, `max_leverage`, `max_open_orders`, `price_band_bps`). A key
  left out keeps the endpoint's flag. A client already in memory picks up new limits when it
  next comes into memory.

```toml
[clients.bob]
token_sha256 = "c108d720..."   # written by `mcp-clients add`; a hand-written `token = "..."` also works
max_order_notional = "500"
coins = ["BTC", "ETH"]
```

- With `--http-token` as well, that shared token still works for the default client. It can
  carry a name only on loopback, and never a name that is in the clients file.
- The server warns if the file is readable by others. Tokens are compared in constant time,
  and no error or log line shows one.

**Where each client's state lives:** `<key file>.clients/`, by default
`~/.shadowbook/mcp-key.clients/`.

| File | What it holds |
|---|---|
| `<name>.key` | The client's signing key, which is its paper account. Created on first use, mode 0600, in a 0700 directory |
| `<name>.journal.json` | Its `session_annotate` notes |
| `<name>.json` | Its address, when it was created and when it was last seen |

The active sub-account and a halt live in memory only, so a restart resets them, as with stdio.

**Limits on memory:**

- At most `--max-clients` named clients (default 256) are in memory at once. A new name past
  that gets HTTP 503 with "this endpoint already serves N clients" until one has gone idle.
- A client leaves memory when it has been idle for 30 minutes and has no open session or
  stream. Its files stay, so it comes back with its account and journal.
- The default client never counts against the cap.

**Operator view:**

```sh
shadowbook mcp-clients              # name, whether it has a token, address, last seen, account value
shadowbook mcp-clients --json
shadowbook mcp-clients remove bob   # drops bob's token; moves bob's files to <key file>.clients/removed/bob-<time>/
```

- They read `--key-file` (default `~/.shadowbook/mcp-key`) to find the directory and
  `--clients-file` (default `~/.shadowbook/mcp-clients.toml`) for the tokens. The list never
  shows a token.
- Remove keeps the key, so the paper account is not lost. The name gets a new account the next
  time it connects, and a running endpoint notices at that client's next request.
- "Last seen" is written at most once a minute.

On stdio there is one agent per process: run one `shadowbook mcp` per agent, each with its own
`--key-file`.

### Protocol versions

The server speaks the 2026-07-28 revision of MCP and the handshake revisions before it
(2025-11-25, 2025-06-18, 2025-03-26 and 2024-11-05), on stdio and over HTTP, in one process.
How a client opens decides which one it gets:

- **`initialize` (2025-11-25 and earlier).** The server answers `initialize` with the newest
  version both sides know and serves that version from then on. Nothing changed for these clients.
- **A request whose `params._meta` carries `io.modelcontextprotocol/protocolVersion`
  (2026-07-28).** No handshake. `server/discover` reports the supported versions, capabilities,
  instructions and the server's name. Every request is checked on its own:
  - A version the server does not speak gets `UnsupportedProtocolVersionError` (-32022) with
    `data.supported` listing every version here, so a client can retry or fall back to
    `initialize`.
  - Results carry `resultType: "complete"` and `_meta["io.modelcontextprotocol/serverInfo"]`.
  - Lists and discovery are cacheable for an hour (`ttlMs`, `cacheScope: "public"`).
    `resources/read` has `ttlMs: 0` and is private.
  - A missing resource is -32602.
  - `ping`, `logging/setLevel` and `resources/subscribe`/`unsubscribe` are gone in this
    revision; `subscriptions/listen` replaces the subscription calls.

A client that supports both eras probes with `server/discover` and falls back to `initialize` if
that fails, so with this server it stays on 2026-07-28.

## Tools

| Group | Tools |
|---|---|
| Market | `get_market` (mark, mid, oracle, funding, OI, size decimals, max leverage, top of book; spot pairs and builder-dex perps too), `list_markets` (main-dex perps sorted by volume, funding or OI; `market: "spot"` for spot pairs with their API coin names; `market: "dexes"` for the builder dexes, or a dex name for its perps), `get_server_time` (wall clock and the exchange clock, which is the recording's time in a replay), `get_recent_trades`, `get_candles`, `get_funding_history` |
| Analysis | `get_indicators` (SMA 20/50/200, EMA 12/26, MACD 12/26/9, RSI 14, ATR 14, Bollinger 20/2 with %B, range position and a plain reading, from closed candles), `get_book_summary` (spread in bps, microprice, resting size and USDC within bands around the mid with the bid/ask imbalance of each), `get_order_flow` (aggressive buy and sell volume, delta, cumulative volume delta by bucket, VWAP and the largest trades over a window, from the public tape kept since the first call on the coin) |
| Leaderboard | `leaderboard` (every paper account on the server ranked by PnL, ROI, volume or account value over a day, week, month or all time, and this account's place; deposits are not PnL) |
| Prediction markets | `list_outcomes` (HIP-4 outcomes as plain questions, e.g. "Will BTC be at or above 44736 at 2026-12-17 06:00 UTC?", with the Yes and No coins, each side's mid and the implied probability; filter by `query` or `underlying`) |
| Before trading | `estimate_fill` (average and worst price, slippage in bps from walking the live book), `preview_order` (the exact wire order, fee, taker or maker, size resting ahead, which limit would block it; sends nothing) |
| Orders | `place_order` (limit, market, `size_usd`, `cloid`, `take_profit`/`stop_loss` bracket, or a stop/take-profit trigger with `trigger_px`), `place_orders` (up to 20 orders in one signed action, each answered on its own; risk limits checked for all before anything is sent), `modify_order` (cancel-and-replace: new oid, back of the queue, legs move with it), `cancel_order` (by oid or cloid), `cancel_all`, `schedule_cancel` (dead man's switch) |
| Positions | `close_position` (all or a fraction), `set_position_tpsl`, `place_trailing_stop` (follows the best mark; protects the whole position by default), `place_twap` / `cancel_twap` (work a large order over 5 min to 7 days), `set_leverage`, `update_isolated_margin`, `close_all` (needs `confirm: true`) |
| Account | `get_account` (with spot balances, outcome shares and each builder dex's margin and positions), `transfer_usdc` (between perp, spot and builder dexes), `get_rate_limit` (requests used, the cap of 10000 plus 1 per USDC traded, what is left), `get_open_orders`, `get_order_status`, `get_order_history` (every order in its latest state), `get_user_fills` (by coin and hours, with closed PnL, fee and net totals), `get_my_funding` (with totals per coin) |
| Results | `get_performance` (PnL, fees, volume, maker share, win rate, average and largest win and loss, profit factor, and from the equity curve the return, max drawdown and hourly Sharpe), `get_portfolio_history` (account value and trading PnL over a day, week, month or all time, sampled every 15 minutes; deposits and transfers are not PnL) |
| Sub-accounts | `create_sub_account`, `list_sub_accounts`, `sub_account_transfer` (USDC between master and a sub-account), `use_account` (every tool then reads and trades that sub-account or a vault you lead; `master` switches back) |
| Vaults | `create_vault` (you lead it, first deposit at least 100 USDC), `vault_transfer` (deposit, or withdraw after the 1-day lockup; no amount withdraws everything), `get_vault` (leader, value, positions, your stake, followers, return, drawdown and Sharpe), `list_vaults` |
| Waiting | `wait_for` (an order leaving the book, or the mid reaching a price, up to 120 s) |
| Paper only | `paper_fund_account`, `paper_reset_account` (needs `confirm: true`), `paper_queue_position` (size ahead of each resting order; exact with `--order-level-url`) |
| Safety | `get_risk_limits`, `challenge_status` (the operator's challenge rules on this account: equity, daily loss, drawdown, locked, breach; read-only), `halt_trading` (kill switch: cancels everything and refuses new risk until the MCP server restarts) |
| Journal | `session_annotate` (why: linked to the next order placed, to `oid`, or to none with `link: false`; `tags`), `get_journal` (each order's fills rolled into one trade next to its notes) |

Every answer carries `"paper": true`. A rejected order is a tool error with Hyperliquid's own
message, e.g. `rejected: "Order price cannot be more than 80% away from the reference price"`.
An order the operator's limits refuse is a tool error starting `blocked by risk limits:` that
names the limit and what would pass, e.g. `order notional 865.3 USDC is over max_order_notional
100; at 86530 the largest allowed size is 0.00115 BTC (or size_usd up to 100)`.

## Resources and prompts

Besides tools, the server offers five resources a client can attach to the conversation:
`shadowbook://rules` (how the venue behaves, the operator's limits, the error formats and the
coin, price and size conventions), `shadowbook://account` (as `get_account`),
`shadowbook://journal` (as `get_journal`), `shadowbook://orders` (as `get_open_orders`) and
`shadowbook://fills` (as `get_user_fills`). Two prompts: `trade_plan` (argument `coin`, optional
`budget_usd`: research, decide, write down why, trade with a stop and target) and
`session_review` (performance, equity curve and journal, and what to change).

### Pushed updates instead of polling

The resources can be subscribed to (`resources/subscribe` with the `uri`; the server announces
`"subscribe": true`). The MCP server follows the active account's `orderUpdates` and `userFills`
on the exchange's websocket and sends `notifications/resources/updated`:

| Event | Resources updated |
|---|---|
| A fill (own order, trigger, liquidation) | `fills`, `account`, `journal`, `orders` |
| An order rests, is canceled, modified or triggers | `orders` |
| `use_account` switches account | every subscribed one |

Frames that arrive together (an order and its fills) become one notification per resource. The
client then reads the resource for the new state. `resources/unsubscribe` stops them; with
nothing subscribed the websocket is closed.

On 2026-07-28 the same updates come through `subscriptions/listen`:

```json
{"jsonrpc": "2.0", "id": "L1", "method": "subscriptions/listen", "params": {
  "_meta": {"io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientCapabilities": {}},
  "notifications": {"resourceSubscriptions": ["shadowbook://fills", "shadowbook://orders"]}}}
```

- The first message is `notifications/subscriptions/acknowledged`. Its `notifications` field
  names what the server will send: the resources that exist. The tool, prompt and resource
  lists never change, so list-change flags are left out.
- Every update carries `_meta["io.modelcontextprotocol/subscriptionId"]`, which is the listen
  request's id.
- On stdio, `notifications/cancelled` with that `requestId` ends the stream. Over HTTP, closing
  the response does.

Several streams can be open at once.

### Compact replies

Tool replies are compact by default: no nulls or empty lists, no wire fields that are always the
same (a plain limit's `triggerPx: "0.0"`, a fill's hash), USDC amounts to the cent, open orders
as `{oid, coin, side: buy|sell, type, tif, px, sz, ...}`, book levels as `[px, sz]`, and long
uniform lists as `columns` plus `rows`. Explanations that never change are in each tool's
description, not in every reply. Pass `"verbose": true` to any tool for the full reply. On the
bundled recording a typical call of every tool came to 15,958 bytes instead of 21,799 (27%
less; open orders, queue position, performance, leaderboard, fills and order status about half);
`python3 tools/demo/mcp_reply_sizes.py` measures it.

### Regression check

`python3 tools/demo/agent_eval.py` runs scripted agent scenarios over MCP: on stdio and over
Streamable HTTP, each in both protocol eras (2025-11-25 and 2026-07-28), offline on the bundled
recording. `many_agents` puts four named agents on one endpoint and checks that none sees another's
account, sub-account, notes or updates. The scenarios: open, bracket, partial close, flip, a risk-limit refusal and recovery,
and a sub-account. CI runs it on every push.

## Journal

Call `session_annotate` before the order it explains: the note is linked to the next order the
session places (or give `oid`, or `link: false` for a decision not to trade). `get_journal` then
shows each order's fills as one trade (size, average price, closed PnL, fees, maker or taker)
with its notes, and the notes about no trade. Notes are kept in the MCP session and, when the
server records, in the session file for `shadowbook scope`; with `--no-record` they stay in the
journal only (the answer says `inRecording: false`).

## Limits the agent cannot change

Set them on the command line; the agent can read them with `get_risk_limits` but no tool changes
them. Reduce-only orders and closes are always allowed (they only face the price band).

| Flag | Refuses |
|---|---|
| `--max-order-notional USDC` | an order whose size x price is over this |
| `--max-position-notional USDC` | an order that would grow a position past this |
| `--max-leverage X` | `set_leverage` above this |
| `--max-open-orders N` | an order that would leave more than N resting (bracket legs count) |
| `--price-band-bps BPS` | a price more than this far through the mid (passive prices far away are fine) |
| `--coins BTC,ETH` | any other coin |

Bracket legs on the wrong side of the entry (a buy's stop above it, say) are refused too.

Challenge rules (max daily loss, max drawdown, profit target) are the operator's as well: set them
with `POST /shadowbook/accounts/<addr>/rules`; the agent sees them with `challenge_status` and no
tool sets or clears them.

## Prediction markets

`list_outcomes` turns each HIP-4 outcome into a question. Side 0 (Yes, or the first named team)
trades as coin `#<10·outcome>` and side 1 (No) as `#<10·outcome+1>`; side 0's mid is the implied
probability. The order tools take these coins: sizes are whole shares, prices lie between 0 and 1
with at most 5 significant figures and 5 decimals (other prices are refused with the nearest valid
one), and market orders stay inside that range. Shares are bought with spot USDC, so move some
first with `transfer_usdc` (`to: "spot"`) unless the server runs `--unified-accounts`;
`close_position` sells the shares. Triggers, brackets, trailing stops, leverage and margin are
refused on outcome coins (they are reduce-only or perp-only). Outcome markets need the live feed:
a recording has none.

## Spot and builder dexes

Spot pairs trade under their API names: `PURR/USDC` for canonical pairs, `@<index>` for the
rest (`@107` is HYPE/USDC; `list_markets` with `market: "spot"` shows both names, and a readable
name like `HYPE/USDC` is answered with the coin to use). They are paid from spot USDC
(`transfer_usdc` with `to: "spot"`), sizes follow the base token's decimals, and prices allow
`8 - szDecimals` decimals. A buy's fee is taken in the base token, so 2.5 HYPE bought leaves
2.49825; `close_position` sells the balance down to the size step. Reduce-only orders,
triggers, brackets and leverage are refused on spot pairs.

Builder-deployed (HIP-3) perps are named `dex:COIN`, e.g. `xyz:XYZ100`. Each dex holds its own
margin: move collateral with `transfer_usdc` (`to: "xyz"`, and `from: "xyz", to: "perp"` back),
which sends the dex's collateral token. `get_account` lists each dex in use under
`builderDexes`.

In `--replay`, `get_candles` is built from the
trades replayed so far and `get_funding_history` lists the funding settlements recorded so far (an
hourly archive has them, a websocket recording does not; the premium is not recorded and reads
`0.0`). `get_order_flow` keeps the tape from its first call on a coin (the server's recent trades
seed it), so a long window fills in over time; `windowCovered` says whether it is complete.

## Afterwards

The session is recorded like any other. `shadowbook report` gives the agent's PnL, fees and how
much of its volume filled from the queue model; `shadowbook scope` replays it with the agent's
notes next to its trades.
