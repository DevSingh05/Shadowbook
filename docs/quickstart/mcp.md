# Quickstart: LLM agents over MCP

`shadowbook mcp` is a [Model Context Protocol](https://modelcontextprotocol.io) server. An agent
in any MCP client (Claude Code, Claude Desktop, your own) gets tools to read the live market and
paper-trade on it. Orders go to your local Shadowbook, never to Hyperliquid.

## Set up

```sh
shadowbook serve                                  # terminal 1: the paper exchange
claude mcp add shadowbook -- shadowbook mcp       # Claude Code
```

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

## Tools

| Group | Tools |
|---|---|
| Market | `get_market` (mark, mid, oracle, funding, OI, size decimals, max leverage, top of book), `list_markets` (sorted by volume, funding or OI), `get_recent_trades`, `get_candles`, `get_funding_history` |
| Leaderboard | `leaderboard` (every paper account on the server ranked by PnL, ROI, volume or account value over a day, week, month or all time, and this account's place; deposits are not PnL) |
| Prediction markets | `list_outcomes` (HIP-4 outcomes as plain questions, e.g. "Will BTC be at or above 44736 at 2026-12-17 06:00 UTC?", with the Yes and No coins, each side's mid and the implied probability; filter by `query` or `underlying`) |
| Before trading | `estimate_fill` (average and worst price, slippage in bps from walking the live book), `preview_order` (the exact wire order, fee, taker or maker, size resting ahead, which limit would block it; sends nothing) |
| Orders | `place_order` (limit, market, `size_usd`, `cloid`, `take_profit`/`stop_loss` bracket, or a stop/take-profit trigger with `trigger_px`), `modify_order` (cancel-and-replace: new oid, back of the queue, legs move with it), `cancel_order` (by oid or cloid), `cancel_all`, `schedule_cancel` (dead man's switch) |
| Positions | `close_position` (all or a fraction), `set_position_tpsl`, `place_trailing_stop` (follows the best mark; protects the whole position by default), `place_twap` / `cancel_twap` (work a large order over 5 min to 7 days), `set_leverage`, `update_isolated_margin`, `close_all` (needs `confirm: true`) |
| Account | `get_account` (with spot USDC and outcome shares), `transfer_usdc` (perp to spot and back), `get_open_orders`, `get_order_status`, `get_user_fills`, `get_my_funding`, `get_performance` (PnL, fees, volume, maker share, win rate) |
| Waiting | `wait_for` (an order leaving the book, or the mid reaching a price, up to 120 s) |
| Paper only | `paper_fund_account`, `paper_reset_account` (needs `confirm: true`), `paper_queue_position` (size ahead of each resting order; exact with `--order-level-url`) |
| Safety | `get_risk_limits`, `challenge_status` (the operator's challenge rules on this account: equity, daily loss, drawdown, locked, breach; read-only), `halt_trading` (kill switch: cancels everything and refuses new risk until the MCP server restarts) |
| Notes | `session_annotate`, shown by `shadowbook scope` and `report` |

Every answer carries `"paper": true`. A rejected order is a tool error with Hyperliquid's own
message, e.g. `rejected: "Order price cannot be more than 80% away from the reference price"`.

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

Perpetuals on the main dex and outcome sides only for now. Other spot pairs and HIP-3 work over
the normal API but not yet through these tools. In `--replay`, `get_candles` is built from the
trades replayed so far and `get_funding_history` lists the funding settlements recorded so far (an
hourly archive has them, a websocket recording does not; the premium is not recorded and reads
`0.0`).

## Afterwards

The session is recorded like any other. `shadowbook report` gives the agent's PnL, fees and how
much of its volume filled from the queue model; `shadowbook scope` replays it with the agent's
notes next to its trades.
