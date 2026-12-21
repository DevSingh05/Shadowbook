# Shadowbook

**Real market. Fake money. One URL.**

[Shadowbook](https://github.com/DevSingh05/Shadowbook) is a paper exchange that answers like
Hyperliquid. Your bot keeps its code, its SDK and its signing key, sees the real order book,
and its orders never leave your machine.

```sh
pip install "shadowbook[hyperliquid]"
```

That installs the `shadowbook` command (the real binary, no Rust needed), a one-line test
server, a pytest fixture, and the official `hyperliquid-python-sdk`. Plain
`pip install shadowbook` leaves the SDK out and has no dependencies.

## Try it offline

```sh
python -m shadowbook.demo
```

Two identical HTTP 502 responses have different causes. In one case a paper
order was refused. In the other it filled and the reply was lost. The demo
checks the order by client ID and ends with one fill in each run. It uses
the included BTC recording and the `hyperliquid` extra.

## Paper trade

```sh
shadowbook serve               # live mainnet data on http://127.0.0.1:3001
```

```python
from eth_account import Account
from hyperliquid.exchange import Exchange

exchange = Exchange(Account.create(), "http://localhost:3001")
print(exchange.market_open("BTC", True, 0.001))
```

A throwaway key, a paper account with 10000 USDC, and a market buy filled against
Hyperliquid's real BTC book.

## Test a bot

```python
def test_market_buy_fills(shadowbook_clients):
    info, exchange, wallet, address = shadowbook_clients

    order = exchange.market_open("BTC", True, 0.001)
    assert "filled" in order["response"]["data"]["statuses"][0]

    fills = info.user_fills(address)
    assert fills[0]["coin"] == "BTC" and fills[0]["sz"] == "0.001"
```

The fixture starts a server on a free port for each test, on a BTC recording that ships in
the package: offline, the same prices on every run, stopped when the test ends.
`shadowbook_url` is the bare URL for any other client (ccxt, your own HTTP code).

Outside pytest:

```python
import shadowbook

with shadowbook.serve() as sb:              # or serve("ETH"), serve("my.jsonl"), serve(live=True)
    info, exchange, wallet, address = sb.clients()
    print(sb.url, exchange.market_open("BTC", True, 0.001))
```

Guide: [the pytest quickstart](https://github.com/DevSingh05/Shadowbook/blob/main/docs/quickstart/pytest.md).
Everything else (the terminal dashboard, replays, MCP for LLM agents, ccxt, Freqtrade,
Hummingbot): [the README](https://github.com/DevSingh05/Shadowbook#readme).

## Platforms

Wheels carry the binary for macOS 11+ on Apple silicon, macOS 10.12+ on Intel, and Linux on
x86-64 and ARM64 with glibc 2.28 or newer. Python 3.9 or newer and pip 20.3 or newer.
Elsewhere (Alpine, Windows), use Docker or `cargo install shadowbook`.

MIT license. Pre-1.0: expect rough edges.
