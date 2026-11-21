#!/usr/bin/env python3
"""Run Hummingbot's `hyperliquid_perpetual` connector against Shadowbook, without the CLI.

    HB_DIR=/path/to/hummingbot   # a checkout with `python setup.py build_ext --inplace` done
    $HB_DIR/../venv/bin/python hb_connector_flow.py --hb-dir $HB_DIR \
        --base-url http://127.0.0.1:3001 --log hb_capture.jsonl

The connector hardcodes https://api.hyperliquid.xyz. This script points it at Shadowbook
by overriding the two URL constants in memory before the connector is built (the same
values hummingbot-hyperliquid-url.patch makes configurable for the CLI). The mainnet
domain is kept, so Hummingbot signs with `source: "a"`: run Shadowbook with
`--default-source mainnet`.

Steps: start the connector on a Clock, wait until ready, read balances and positions,
set leverage, place and cancel a resting limit order, open with a market order and wait
for the fill, close with a market order, stop. Uses a fresh throwaway key unless --key.
Every REST request/response is appended to --log.
"""
import argparse
import asyncio
import json
import os
import sys
import time
from decimal import Decimal

ap = argparse.ArgumentParser()
ap.add_argument("--hb-dir", default=os.environ.get("HB_DIR"), required=os.environ.get("HB_DIR") is None)
ap.add_argument("--base-url", default="http://127.0.0.1:3001")
ap.add_argument("--ws-url", default=None)
ap.add_argument("--key")
ap.add_argument("--pair", default="BTC-USD")
ap.add_argument("--no-hip3", action="store_true", help="enable_hip3_markets=False")
ap.add_argument("--log", default="hb_capture.jsonl")
A = ap.parse_args()
if "hyperliquid.xyz" in A.base_url:
    sys.exit("refusing to sign against a real Hyperliquid host")
WS = A.ws_url or "ws" + A.base_url[len("http"):].rstrip("/") + "/ws"
sys.path.insert(0, os.path.abspath(A.hb_dir))
os.chdir(A.hb_dir)  # hummingbot resolves conf/ and logs/ relative to the root

import logging  # noqa: E402

from eth_account import Account  # noqa: E402

# surface connector warnings/errors (parse failures, rejected orders) on stderr
logging.basicConfig(level=logging.WARNING, format="  log %(levelname)s %(name)s: %(message)s")

import hummingbot.connector.derivative.hyperliquid_perpetual.hyperliquid_perpetual_constants as C  # noqa: E402

if not os.environ.get("HB_USE_PATCH"):
    C.PERPETUAL_BASE_URL = A.base_url.rstrip("/")
    C.PERPETUAL_WS_URL = WS
print(f"connector URLs: {C.PERPETUAL_BASE_URL} {C.PERPETUAL_WS_URL}")

from hummingbot.connector.derivative.hyperliquid_perpetual.hyperliquid_perpetual_derivative import (  # noqa: E402
    HyperliquidPerpetualDerivative,
)
from hummingbot.core.clock import Clock, ClockMode  # noqa: E402
from hummingbot.core.data_type.common import OrderType, PositionAction, PositionMode  # noqa: E402
from hummingbot.core.event.event_forwarder import SourceInfoEventForwarder  # noqa: E402
from hummingbot.core.event.events import MarketEvent, AccountEvent  # noqa: E402
from hummingbot.core.web_assistant.connections.rest_connection import RESTConnection  # noqa: E402

LOG = open(os.path.abspath(A.log) if os.path.isabs(A.log) else A.log, "a")
_orig_call = RESTConnection.call


async def logged_call(self, request):
    resp = await _orig_call(self, request)
    try:
        body = (await resp._aiohttp_response.read()).decode()
    except Exception as e:  # noqa: BLE001
        body = f"<unread: {e}>"
    LOG.write(json.dumps({"t": time.time(), "url": request.url, "req": request.data,
                          "status": resp.status, "resp": body}) + "\n")
    LOG.flush()
    return resp

RESTConnection.call = logged_call

EVENTS = []
RESULTS = []


def on_event(tag, _src, ev):
    name = MarketEvent(tag).name if tag in MarketEvent._value2member_map_ else (
        AccountEvent(tag).name if tag in AccountEvent._value2member_map_ else str(tag))
    EVENTS.append((name, ev))
    print(f"  event {name}: {str(ev)[:260]}")


async def wait_event(name, pred=lambda e: True, timeout=20):
    end = time.time() + timeout
    while time.time() < end:
        for n, e in EVENTS:
            if n == name and pred(e):
                return e
        await asyncio.sleep(0.2)
    raise TimeoutError(f"no {name} within {timeout}s")


def record(name, ok, detail=""):
    RESULTS.append((name, ok, detail))
    print(f"{'OK  ' if ok else 'FAIL'} {name}: {detail}"[:600])


async def main():
    acct = Account.from_key(A.key) if A.key else Account.create()
    key = acct.key.hex()
    key = key if key.startswith("0x") else "0x" + key
    print(f"address {acct.address}")
    conn = HyperliquidPerpetualDerivative(
        hyperliquid_perpetual_secret_key=key,
        hyperliquid_perpetual_address=acct.address,
        hyperliquid_perpetual_mode="arb_wallet",
        trading_pairs=[A.pair],
        trading_required=True,
        enable_hip3_markets=not A.no_hip3,
    )
    fwd = SourceInfoEventForwarder(on_event)
    for ev in list(MarketEvent) + list(AccountEvent):
        conn.add_listener(ev, fwd)

    clock = Clock(ClockMode.REALTIME, tick_size=1.0)
    clock.add_iterator(conn)
    with clock:
        runner = asyncio.ensure_future(clock.run())
        try:
            await flow(conn)
        finally:
            await conn.stop_network()
            runner.cancel()
            try:
                await runner
            except (asyncio.CancelledError, Exception):  # noqa: BLE001
                pass


async def flow(conn):
    pair = A.pair
    await conn.start_network()
    end = time.time() + 90
    while time.time() < end and not conn.ready:
        await asyncio.sleep(1)
    record("connector ready", conn.ready, json.dumps(conn.status_dict))
    if not conn.ready:
        return
    bal = {k: str(v) for k, v in conn.get_all_balances().items()}
    record("balances", "USD" in bal or "USDC" in bal, json.dumps(bal))
    record("positions (start)", True, str(conn.account_positions))
    conn.set_position_mode(PositionMode.ONEWAY)
    conn.set_leverage(pair, 5)
    await asyncio.sleep(3)
    record("set_leverage 5", conn.get_leverage(pair) == 5, f"leverage now {conn.get_leverage(pair)}")

    mid = conn.get_mid_price(pair)
    rule = conn.trading_rules[pair]
    amt = conn.quantize_order_amount(pair, Decimal("15") / mid)
    print(f"  mid {mid} amount {amt} rule min_size {rule.min_order_size} tick {rule.min_price_increment}")

    px = conn.quantize_order_price(pair, mid * Decimal("0.85"))
    oid = conn.buy(pair, amt, OrderType.LIMIT, px, position_action=PositionAction.OPEN)
    try:
        await wait_event("BuyOrderCreated", lambda e: e.order_id == oid)
        o = conn.in_flight_orders.get(oid)
        record("place resting limit", True, f"{oid} exchange_id {o and o.exchange_order_id} state {o and o.current_state}")
    except TimeoutError as e:
        record("place resting limit", False, str(e))
    conn.cancel(pair, oid)
    try:
        await wait_event("OrderCancelled", lambda e: e.order_id == oid)
        record("cancel", True, oid)
    except TimeoutError as e:
        record("cancel", False, str(e))

    oid = conn.buy(pair, amt, OrderType.MARKET, mid, position_action=PositionAction.OPEN)
    try:
        f = await wait_event("OrderFilled", lambda e: e.order_id == oid, 30)
        record("market buy fill", True, f"price {f.price} amount {f.amount} fee {f.trade_fee}")
        await wait_event("BuyOrderCompleted", lambda e: e.order_id == oid, 15)
        record("buy order completed", True, oid)
    except TimeoutError as e:
        record("market buy fill", False, str(e))
    await asyncio.sleep(12)  # position poll runs on the status polling loop
    pos = conn.account_positions
    record("positions (long)", len(pos) == 1, str({k: (str(p.amount), str(p.entry_price), p.leverage) for k, p in pos.items()}))
    bal = {k: str(v) for k, v in conn.get_all_balances().items()}
    print(f"  balances {bal}")

    mid = conn.get_mid_price(pair)
    oid = conn.sell(pair, amt, OrderType.MARKET, mid, position_action=PositionAction.CLOSE)
    try:
        f = await wait_event("OrderFilled", lambda e: e.order_id == oid, 30)
        record("market sell (close) fill", True, f"price {f.price} amount {f.amount}")
    except TimeoutError as e:
        record("market sell (close) fill", False, str(e))
    await asyncio.sleep(12)
    record("positions (after close)", len(conn.account_positions) == 0, str(conn.account_positions))
    record("balances (end)", True, json.dumps({k: str(v) for k, v in conn.get_all_balances().items()}))


if __name__ == "__main__":
    asyncio.run(main())
    fails = [r for r in RESULTS if not r[1]]
    print(f"\n{len(RESULTS) - len(fails)}/{len(RESULTS)} steps OK")
    for n, _, d in fails:
        print(f"  FAIL {n}: {d}"[:400])
    sys.exit(1 if fails or not RESULTS else 0)
