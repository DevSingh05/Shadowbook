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

| Tool | What it does |
|---|---|
| `get_market` | Mark, mid, oracle, funding, open interest, size decimals, max leverage, top of book |
| `get_account` | Address, account value, margin, withdrawable, positions |
| `get_open_orders` | Resting orders |
| `get_user_fills` | Recent fills with fees and closed PnL |
| `place_order` | Limit (`Gtc`, `Alo`, `Ioc`) with a price; market (IOC at mid plus `slippage`, default 5%) without one. A resting order comes back with its place in the queue |
| `cancel_order`, `cancel_all` | Cancel one order, or all (optionally in one coin) |
| `set_leverage` | Leverage and cross or isolated margin |
| `paper_fund_account`, `paper_reset_account` | Add paper USDC; start the account over |
| `paper_queue_position` | Size ahead of each resting order (a range when estimated, exact with `--order-level-url`) |
| `session_annotate` | A note in the recorded session, shown by `shadowbook scope` and `report` |

Every answer carries `"paper": true`. A rejected order is a tool error with Hyperliquid's own
message, e.g. `rejected: "Order price cannot be more than 80% away from the reference price"`.

Perpetuals on the main dex only for now. Spot, HIP-3 and trigger orders work over the normal API
but not yet through these tools.

## Afterwards

The session is recorded like any other. `shadowbook report` gives the agent's PnL, fees and how
much of its volume filled from the queue model; `shadowbook scope` replays it with the agent's
notes next to its trades.
