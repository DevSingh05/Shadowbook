#!/usr/bin/env python3
"""End-to-end check of a local Shadowbook with the official Hyperliquid Python SDK.

The SDK is used unmodified: only its base URL points at Shadowbook. The script reads meta and
user state, sets leverage, market-opens a small position, places a resting limit order away
from the market, modifies it, cancels it, reads open orders, fills and user state, listens to
userFills and orderUpdates over the SDK's websocket manager, and market-closes.

Usage:
    python tools/e2e_python_sdk.py --base-url http://127.0.0.1:3001 [--coin BTC] [--size 0.001]

The private key is a throwaway paper key. It is read from --key or $SHADOWBOOK_E2E_KEY; when
neither is given a fresh random key is generated for the run. No key is stored anywhere.

The script refuses to run against a hyperliquid.xyz host: it must never sign anything for the
real exchange.

Requires: pip install hyperliquid-python-sdk
"""

import argparse
import json
import os
import secrets
import sys
import threading
import time
import traceback

from eth_account import Account
from hyperliquid.exchange import Exchange
from hyperliquid.info import Info


class Run:
    """Collects one line per step and the request/response of every failure."""

    def __init__(self):
        self.steps = []

    def step(self, name, fn, check=None):
        started = time.time()
        try:
            result = fn()
            problem = check(result) if check else None
        except Exception as exc:  # noqa: BLE001 - every failure is reported, none hidden
            result = None
            problem = f"{type(exc).__name__}: {exc}"
            traceback.print_exc()
        elapsed_ms = int((time.time() - started) * 1000)
        ok = problem is None
        self.steps.append({"step": name, "ok": ok, "ms": elapsed_ms, "problem": problem})
        print(f"[{'ok' if ok else 'FAIL'}] {name} ({elapsed_ms} ms)")
        if not ok:
            print(f"       problem:  {problem}")
            print(f"       response: {json.dumps(result, default=str)[:2000]}")
        return result

    def failed(self):
        return [s for s in self.steps if not s["ok"]]


def statuses(response):
    try:
        return response["response"]["data"]["statuses"]
    except (KeyError, TypeError):
        return None


def expect_ok(response):
    if not isinstance(response, dict) or response.get("status") != "ok":
        return f"expected status ok, got {response!r}"
    return None


def expect_status(kind):
    def check(response):
        problem = expect_ok(response)
        if problem:
            return problem
        st = statuses(response)
        if not st or not isinstance(st[0], dict) or kind not in st[0]:
            return f"expected a {kind!r} status, got {st!r}"
        return None

    return check


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--base-url", default=os.environ.get("SHADOWBOOK_URL", "http://127.0.0.1:3001"))
    parser.add_argument("--key", default=os.environ.get("SHADOWBOOK_E2E_KEY"))
    parser.add_argument("--coin", default="BTC")
    parser.add_argument("--size", type=float, default=0.001)
    parser.add_argument("--leverage", type=int, default=5)
    args = parser.parse_args()

    base_url = args.base_url.rstrip("/")
    if "hyperliquid.xyz" in base_url or "hyperliquid-testnet.xyz" in base_url:
        sys.exit("refusing to run against Hyperliquid itself; point --base-url at Shadowbook")

    key = args.key or ("0x" + secrets.token_hex(32))
    wallet = Account.from_key(key)
    address = wallet.address
    coin, size = args.coin, args.size
    print(f"base url: {base_url}")
    print(f"address:  {address} (throwaway paper key)")

    run = Run()
    ws_messages = {"userFills": [], "orderUpdates": []}
    ws_lock = threading.Lock()

    def on_ws(channel):
        def callback(message):
            with ws_lock:
                ws_messages[channel].append(message)

        return callback

    info = run.step("construct Info (spotMeta, meta, websocket connect)", lambda: Info(base_url, skip_ws=False))
    if info is None:
        return finish(run, ws_messages)
    exchange = run.step("construct Exchange", lambda: Exchange(wallet, base_url))
    if exchange is None:
        return finish(run, ws_messages)

    meta = run.step(
        "info.meta",
        info.meta,
        lambda m: None if any(a["name"] == coin for a in m.get("universe", [])) else f"{coin} not in universe",
    )
    sz_decimals = next((a["szDecimals"] for a in (meta or {}).get("universe", []) if a["name"] == coin), 5)

    run.step(
        "info.user_state (before)",
        lambda: info.user_state(address),
        lambda s: None if "marginSummary" in s and "assetPositions" in s else "missing keys",
    )

    run.step(
        "ws subscribe userFills",
        lambda: info.subscribe({"type": "userFills", "user": address}, on_ws("userFills")),
    )
    run.step(
        "ws subscribe orderUpdates",
        lambda: info.subscribe({"type": "orderUpdates", "user": address}, on_ws("orderUpdates")),
    )

    run.step("exchange.update_leverage", lambda: exchange.update_leverage(args.leverage, coin), expect_ok)

    opened = run.step(
        f"exchange.market_open {coin} buy {size}",
        lambda: exchange.market_open(coin, True, size, None, 0.01),
        expect_status("filled"),
    )
    st = statuses(opened) or [{}]
    if isinstance(st[0], dict) and "filled" in st[0]:
        print(f"       filled {st[0]['filled']['totalSz']} @ {st[0]['filled']['avgPx']}")

    def funded_state(s):
        value = float(s["marginSummary"]["accountValue"])
        if value <= 0:
            return f"account value {value}"
        positions = [p["position"] for p in s["assetPositions"] if p["position"]["coin"] == coin]
        if not positions or float(positions[0]["szi"]) <= 0:
            return f"no long {coin} position: {s['assetPositions']!r}"
        if positions[0]["leverage"]["value"] != args.leverage:
            return f"leverage {positions[0]['leverage']!r}, expected {args.leverage}"
        return None

    run.step("info.user_state (after open)", lambda: info.user_state(address), funded_state)

    mids = run.step(
        "info.all_mids", info.all_mids, lambda m: None if coin in m else f"{coin} missing from allMids"
    )
    mid = float((mids or {}).get(coin, 0))
    # 10% and 12% below the market, rounded to five significant figures (a valid perp price).
    rest_px = float(f"{mid * 0.90:.5g}")
    moved_px = float(f"{mid * 0.88:.5g}")
    rest_sz = round(max(size, 12.0 / max(rest_px, 1e-9)), sz_decimals)

    resting = run.step(
        f"exchange.order resting GTC buy {rest_sz} @ {rest_px}",
        lambda: exchange.order(coin, True, rest_sz, rest_px, {"limit": {"tif": "Gtc"}}),
        expect_status("resting"),
    )
    st = statuses(resting) or [{}]
    oid = st[0].get("resting", {}).get("oid") if isinstance(st[0], dict) else None

    run.step(
        "info.query_order_by_oid (resting)",
        lambda: info.query_order_by_oid(address, oid),
        lambda r: None if r.get("status") == "order" and r["order"]["status"] == "open" else f"got {r!r}",
    )

    modified = run.step(
        f"exchange.modify_order -> {moved_px}",
        lambda: exchange.modify_order(oid, coin, True, rest_sz, moved_px, {"limit": {"tif": "Gtc"}}),
        expect_status("resting"),
    )
    st = statuses(modified) or [{}]
    new_oid = st[0].get("resting", {}).get("oid") if isinstance(st[0], dict) else None

    def has_modified_order(orders):
        mine = [o for o in orders if o["oid"] == new_oid]
        if not mine:
            return f"oid {new_oid} not in open orders: {orders!r}"
        if float(mine[0]["limitPx"]) != moved_px:
            return f"limitPx {mine[0]['limitPx']} != {moved_px}"
        return None

    run.step("info.open_orders (modified order present)", lambda: info.open_orders(address), has_modified_order)
    run.step(
        "info.frontend_open_orders",
        lambda: info.frontend_open_orders(address),
        lambda o: None if any(x["oid"] == new_oid and x["orderType"] == "Limit" for x in o) else f"got {o!r}",
    )

    def canceled(response):
        problem = expect_ok(response)
        if problem:
            return problem
        return None if statuses(response) == ["success"] else f"statuses {statuses(response)!r}"

    run.step("exchange.cancel", lambda: exchange.cancel(coin, new_oid), canceled)
    run.step(
        "info.open_orders (empty after cancel)",
        lambda: info.open_orders(address),
        lambda o: None if o == [] else f"still open: {o!r}",
    )

    def has_fill(fills):
        if not fills:
            return "no fills"
        need = {"coin", "px", "sz", "side", "time", "dir", "closedPnl", "fee", "feeToken", "tid", "oid", "hash",
                "startPosition", "crossed"}
        missing = need - set(fills[0])
        if missing:
            return f"fill row lacks {sorted(missing)}"
        return None if fills[0]["coin"] == coin and fills[0]["dir"] == "Open Long" else f"got {fills[0]!r}"

    run.step("info.user_fills", lambda: info.user_fills(address), has_fill)

    closed = run.step(
        f"exchange.market_close {coin}", lambda: exchange.market_close(coin), expect_status("filled")
    )
    st = statuses(closed) or [{}]
    if isinstance(st[0], dict) and "filled" in st[0]:
        print(f"       filled {st[0]['filled']['totalSz']} @ {st[0]['filled']['avgPx']}")

    run.step(
        "info.user_state (flat after close)",
        lambda: info.user_state(address),
        lambda s: None if s["assetPositions"] == [] else f"positions left: {s['assetPositions']!r}",
    )
    run.step(
        "info.user_fills (open and close)",
        lambda: info.user_fills(address),
        lambda f: None if len(f) >= 2 and f[0]["dir"] == "Close Long" else f"got {f!r}",
    )

    # The websocket frames arrive on the SDK's own thread; give the last ones a moment.
    time.sleep(1.5)

    def ws_fills_ok(_):
        with ws_lock:
            frames = list(ws_messages["userFills"])
        if not frames:
            return "no userFills frame at all"
        if not frames[0]["data"].get("isSnapshot"):
            return f"first frame is not the snapshot: {frames[0]!r}"
        streamed = [f for f in frames[1:] if "isSnapshot" not in f["data"]]
        fills = [x for f in streamed for x in f["data"]["fills"]]
        if len(fills) < 2:
            return f"expected the open and the close fill, got {len(fills)} in {len(frames)} frames"
        return None

    def ws_orders_ok(_):
        with ws_lock:
            frames = list(ws_messages["orderUpdates"])
        seen = {u["status"] for f in frames for u in f["data"]}
        missing = {"open", "filled", "canceled"} - seen
        return f"statuses seen {sorted(seen)}, missing {sorted(missing)}" if missing else None

    run.step("ws userFills: snapshot then streamed fills", lambda: None, ws_fills_ok)
    run.step("ws orderUpdates: open, filled, canceled", lambda: None, ws_orders_ok)

    run.step("disconnect websocket", info.disconnect_websocket)
    return finish(run, ws_messages)


def finish(run, ws_messages):
    failed = run.failed()
    print()
    print(f"{len(run.steps) - len(failed)}/{len(run.steps)} steps ok; "
          f"ws frames: userFills={len(ws_messages['userFills'])} orderUpdates={len(ws_messages['orderUpdates'])}")
    for s in failed:
        print(f"  FAILED {s['step']}: {s['problem']}")
    return 1 if failed else 0


if __name__ == "__main__":
    code = main()
    sys.stdout.flush()
    sys.stderr.flush()
    # The SDK's websocket manager runs non-daemon threads that would keep a failed run alive.
    os._exit(code)
