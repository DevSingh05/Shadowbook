# Quickstart: pytest fixture and one-line test server

`pip install shadowbook` gives a Python project the `shadowbook` binary, a function that starts a local paper exchange, and a pytest fixture built on it. No Rust, no server to start by hand, no network: by default the exchange replays a BTC recording that ships in the package, so a test sees the same book and the same fill prices on every run.

Verified 2026-12-17 with the 0.1.1 wheels from PyPI, `hyperliquid-python-sdk` 0.24.1 and pytest 9.2.0: the 0.1.1 examples on macOS arm64 (Python 3.14), and `shadowbook.serve()` with a filled order on Linux arm64 (Ubuntu 22.04 with Python 3.10, Debian 12 with Python 3.11) and x86-64 (Ubuntu 22.04). The 0.1.0 wheels were also run on Python 3.9 and 3.12, on Debian 13 and, for the tests that need no SDK, the Intel macOS wheel under Rosetta. `packaging/pypi/tests/test_package.py` covers the package examples. The strategy clock integration and recovery demo require 0.1.2 or later.

## 1. Install

```sh
pip install "shadowbook[hyperliquid]" pytest
```

The `hyperliquid` extra adds the official `hyperliquid-python-sdk`. Without it the package has no dependencies, and `shadowbook_url` works with any client.

Wheels carry the binary for macOS 11+ on Apple silicon, macOS 10.12+ on Intel, and Linux on x86-64 and ARM64 with glibc 2.28 or newer. They need Python 3.9 or newer and pip 20.3 or newer. Where pip finds no wheel it says `No matching distribution found for shadowbook`: on Alpine, on Windows, and with the Python 3.8 or older that Ubuntu 20.04, Debian 10 and RHEL 8 ship. Use a newer Python, [Docker](../../README.md#docker), a release binary or `cargo install shadowbook` there.

## 2. Write a test

Save as `test_bot.py`:

```python
def test_market_buy_fills(shadowbook_clients):
    info, exchange, wallet, address = shadowbook_clients

    order = exchange.market_open("BTC", True, 0.001)
    filled = order["response"]["data"]["statuses"][0]["filled"]
    assert filled["totalSz"] == "0.001"

    fills = info.user_fills(address)
    assert fills[0]["coin"] == "BTC" and fills[0]["dir"] == "Open Long"
    assert info.user_state(address)["assetPositions"][0]["position"]["szi"] == "0.001"
```

```sh
pytest test_bot.py
```

pytest finds the fixtures by itself; there is nothing to import or register. Each test gets its own server on its own free port, with a new throwaway wallet and a paper account of 10000 USDC. A server starts in well under a second.

## The fixtures

| Fixture | Gives |
|---|---|
| `shadowbook_url` | The base URL, e.g. `http://127.0.0.1:52811`. Put it where your bot has `https://api.hyperliquid.xyz` |
| `shadowbook_clients` | `(info, exchange, wallet, address)` from the official SDK with a new wallet. Skips the test when the SDK is not installed |
| `shadowbook_server` | The `shadowbook.Server` behind the other two: `.url`, `.ws_url`, `.port`, `.pid`, `.log`, `.health()`, `.info(body)`, `.admin(method, path, body)`, `.clients(wallet)` |
| `shadowbook_serve` | A factory for tests that need more than one server, or their own options. Every server it started stops after the test |

Testing your own bot usually needs only the URL:

```python
def test_my_bot_opens_a_position(shadowbook_url):
    bot = MyBot(base_url=shadowbook_url, private_key=TEST_KEY)
    bot.step()
    assert bot.position("BTC") > 0
```

Options go on a marker and are the arguments of `shadowbook.serve`:

```python
import pytest

@pytest.mark.shadowbook("ETH", args=["--starting-balance", "250"])
def test_small_account(shadowbook_clients):
    info, exchange, wallet, address = shadowbook_clients
    assert info.user_state(address)["marginSummary"]["accountValue"] == "250.0"
```

Two exchanges in one test:

```python
def test_two_exchanges(shadowbook_serve):
    a, b = shadowbook_serve(), shadowbook_serve("ETH")
    assert a.port != b.port
```

## Outside pytest

```python
import shadowbook

with shadowbook.serve() as sb:
    info, exchange, wallet, address = sb.clients()
    print(sb.url, exchange.market_open("BTC", True, 0.001))
```

`shadowbook.serve(...)` takes:

| Argument | Default | Meaning |
|---|---|---|
| `replay` | `"BTC"` | A bundled recording (`"BTC"` or `"ETH"`, about 190 s of mainnet data each) or the path of a websocket recording or a `shadowbook record` directory |
| `live` | `False` | `True` mirrors Hyperliquid mainnet's live market data instead. Needs network; only public market data is read |
| `pace` | `"fast"` | `"fast"`: the whole recording is applied before the server is ready, and the book then rests at its last frame. `"recorded"`: the book moves in real time. `"strategy"`: the book waits at the first frame until `sb.admin("POST", "/shadowbook/clock/advance", {})`. In 0.1.2 or later, `sb.clients()` signs on the recording clock and `sb.clock.advance()` releases the next book. See [strategy clock and lost replies](#strategy-clock-and-lost-replies) |
| `port` | `0` | `0` picks a free port |
| `args` | `()` | More `shadowbook serve` flags, such as `["--default-source", "mainnet"]` for ccxt (see [configuration](../configuration.md)) |
| `timeout` | `30` | Seconds to wait until the server is ready; `ShadowbookError` with the server's log after that |
| `binary` | installed one | Path of another `shadowbook` binary. The `SHADOWBOOK_BIN` environment variable does the same |

`shadowbook.clients(url, wallet=None, websocket=False, account_address=None, **sdk_options)` builds the SDK clients for any URL. `wallet` is a private key, an `eth_account` account, or nothing for a new key. With `websocket=True`, `info` opens the websocket so `info.subscribe` works; call `info.disconnect_websocket()` at the end.

## Strategy clock and lost replies

The [offline order recovery example](../../packaging/pypi/src/shadowbook/demo.py)
uses two local exchanges to show why an order's client ID matters after a 502.

```sh
python3 -m pip install -U "shadowbook[hyperliquid]>=0.1.2"
python3 -m shadowbook.demo
```

Pass a directory produced by `shadowbook record` as a string or a `Path`.
For example, `shadowbook.serve("data/markets", args=["--from", start, "--to", end])`
replays the requested time window. Use ISO timestamps or epoch milliseconds.

For step-by-step testing, `sb.clients()` and `shadowbook_clients` now sign
orders on that server’s exchange clock. The server advances through order
latency, then waits for the next decision. SDK 0.24.x has no public clock
hook, so Shadowbook supplies timestamps on the individual Exchange object.
Other SDK instances keep their own clock.

```python
import shadowbook

with shadowbook.serve(pace="strategy") as sb:
    client = sb.clients()
    print(sb.clock.now)
    print(client.exchange.market_open("BTC", True, 0.001))
    while sb.clock.advance():
        print(sb.clock.now, client.info.l2_snapshot("BTC")["time"])
```

`sb.clock.advance(to_ms)` seeks forward to an absolute exchange timestamp.
`sb.clock.ended` tells you when playback has finished. Reuse the same
test-only wallet and inputs in separate empty recording directories to
compare two runs byte for byte. Clients built separately from `sb.url`
still need a source of exchange-time nonces.

## Explain a paper order

This runs on the BTC recording in the wheel. It keeps a new Flight Recorder
session in a temporary directory and prints its path for later use.

```python
from subprocess import run
from tempfile import mkdtemp
import shadowbook

root = mkdtemp(prefix="shadowbook-demo-")
with shadowbook.serve(pace="strategy", args=["--record", root]) as sb:
    order = sb.clients().exchange.market_open("BTC", True, 0.001)
    oid = order["response"]["data"]["statuses"][0]["filled"]["oid"]
print(root)
run(["shadowbook", "explain", "latest", "--dir", root, "--oid", str(oid)], check=True)
```

## What to rely on

- **Same prices every run.** With the default `pace="fast"` the book is the recording's last frame. Two servers fill the same market order at the same price. Timestamps are wall-clock, so do not assert on `time`.
- **Nothing on disk.** The server runs with `--no-persist` unless `args` names `--data-dir`, `--record` or `--config`.
- **Nothing leaves the machine** in replay mode. Use a throwaway key anyway; `shadowbook_clients` makes one per test.
- **No orphan servers.** A server stops when its test or `with` block ends, pass or fail, and when the interpreter exits. If the Python process is killed outright (`kill -9`, `os._exit`, a crash in a C extension), a small watchdog process notices and stops the server. The package's tests kill their parent four ways and check.
- **The binary is the real one.** `shadowbook --version`, `shadowbook serve`, `shadowbook mcp` and the rest work from the same install; `python -m shadowbook` runs it too.

## Notes

- A `SHADOWBOOK_ADMIN_TOKEN` in your environment is not passed to test servers, so the admin API stays open to loopback callers; version 0.1.2 accepts an explicit `--admin-token` in `args` for readiness and admin requests.
- HIP-3, spot and HIP-4 coins need the SDK setup in the [Python SDK quickstart](python-sdk.md#hip-3-markets-spot-and-hip-4-outcomes). The bundled recordings carry BTC and ETH books only.
- With pytest-xdist every worker starts its own servers on free ports, so tests run in parallel without sharing state.
