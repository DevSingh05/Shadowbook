#!/usr/bin/env python3
"""Drive ccxt's `hyperliquid` exchange (REST, then ccxt.pro websocket) against Shadowbook.

    python ccxt_flow.py --base-url http://127.0.0.1:3001 --ws-url ws://127.0.0.1:3001/ws \
        --log capture.jsonl

Uses a fresh throwaway key unless --key is given. Never point this at mainnet: it signs
real orders. Every HTTP request and response is appended to --log as one JSON line, and
each step prints OK or FAIL with the error.

Shadowbook must accept mainnet-style signatures for a new signer, because ccxt signs with
`source: "a"` whatever the URL: run `shadowbook serve --default-source mainnet`.
"""
import argparse
import asyncio
import json
import sys
import time
import traceback

import ccxt
import ccxt.pro as ccxtpro
from eth_account import Account

SYMBOL = "BTC/USDC:USDC"
LOG = None
RESULTS = []


def log_http(url, body, status, text):
    if LOG:
        LOG.write(json.dumps({"t": time.time(), "url": url, "req": body, "status": status, "resp": text}) + "\n")
        LOG.flush()


class Logged(ccxt.hyperliquid):
    def fetch(self, url, method="GET", headers=None, body=None):
        try:
            return super().fetch(url, method, headers, body)
        finally:
            log_http(url, body, self.last_http_response and getattr(self, "last_response_status", None),
                     self.last_http_response)


def configure(ex, base, ws=None):
    ex.urls["api"] = dict(ex.urls["api"])
    ex.urls["api"]["public"] = base
    ex.urls["api"]["private"] = base
    if ws:
        ex.urls["api"]["ws"] = {"public": ws}
    return ex


def step(name, fn):
    try:
        out = fn()
        RESULTS.append((name, "OK", None))
        print(f"OK   {name}: {summarise(out)}")
        return out
    except Exception as e:  # noqa: BLE001 - we want every failure recorded
        RESULTS.append((name, "FAIL", f"{type(e).__name__}: {e}"))
        print(f"FAIL {name}: {type(e).__name__}: {e}")
        if "-v" in sys.argv:
            traceback.print_exc()
        return None


def summarise(out):
    if isinstance(out, dict):
        keys = ["id", "status", "type", "side", "price", "amount", "filled", "average", "triggerPrice"]
        s = {k: out.get(k) for k in keys if out.get(k) is not None}
        return json.dumps(s or {k: out[k] for k in list(out)[:6]}, default=str)[:400]
    if isinstance(out, list):
        return f"{len(out)} rows " + json.dumps(out[:2], default=str)[:400]
    return str(out)[:300]


def rest_flow(ex):
    markets = step("load_markets", ex.load_markets)
    if markets is not None:
        print(f"     {len(markets)} markets, BTC perp: {SYMBOL in markets}")
    step("fetch_balance", ex.fetch_balance)
    step("fetch_positions (empty)", lambda: ex.fetch_positions([SYMBOL]))
    step("set_leverage 5", lambda: ex.set_leverage(5, SYMBOL))
    book = step("fetch_order_book", lambda: ex.fetch_order_book(SYMBOL, 5))
    mid = (book["bids"][0][0] + book["asks"][0][0]) / 2
    amt = float(ex.amount_to_precision(SYMBOL, 15 / mid))  # ~15 USDC, above the $10 minimum
    print(f"     mid {mid}, amount {amt}")

    step("create_order market buy", lambda: ex.create_order(SYMBOL, "market", "buy", amt, mid))
    lim_px = float(ex.price_to_precision(SYMBOL, mid * 0.85))
    lim = step("create_order limit buy (resting)", lambda: ex.create_order(SYMBOL, "limit", "buy", amt, lim_px))
    if lim:
        new_px = float(ex.price_to_precision(SYMBOL, mid * 0.84))
        ed = step("edit_order", lambda: ex.edit_order(lim["id"], SYMBOL, "limit", "buy", amt, new_px))
        oid = (ed or lim)["id"]
        step("fetch_order (resting)", lambda: ex.fetch_order(oid, SYMBOL))
        step("fetch_open_orders (1 resting)", lambda: ex.fetch_open_orders(SYMBOL))
        step("cancel_order", lambda: ex.cancel_order(oid, SYMBOL))
        step("fetch_order (canceled)", lambda: ex.fetch_order(oid, SYMBOL))
    step("fetch_open_orders (after cancel)", lambda: ex.fetch_open_orders(SYMBOL))
    step("fetch_my_trades", lambda: ex.fetch_my_trades(SYMBOL))
    step("fetch_positions (long)", lambda: ex.fetch_positions([SYMBOL]))
    sl_px = float(ex.price_to_precision(SYMBOL, mid * 0.9))
    sl = step("create_order stop-loss trigger", lambda: ex.create_order(
        SYMBOL, "market", "sell", amt, sl_px, {"stopLossPrice": sl_px, "reduceOnly": True}))
    step("fetch_open_orders (stop resting)", lambda: ex.fetch_open_orders(SYMBOL))
    step("fetch_orders (historicalOrders)", lambda: ex.fetch_orders(SYMBOL))
    step("close: market sell reduceOnly", lambda: ex.create_order(
        SYMBOL, "market", "sell", amt, mid, {"reduceOnly": True}))
    step("fetch_positions (after close)", lambda: ex.fetch_positions([SYMBOL]))
    step("fetch_open_orders (after close)", lambda: ex.fetch_open_orders(SYMBOL))
    if sl:
        step("fetch_order (stop after close)", lambda: ex.fetch_order(sl["id"], SYMBOL))
    step("fetch_balance (end)", ex.fetch_balance)
    step("fetch_trading_fee", lambda: ex.fetch_trading_fee(SYMBOL))
    step("fetch_funding_history", lambda: ex.fetch_funding_history(SYMBOL))
    step("fetch_ledger", ex.fetch_ledger)


async def pro_flow(base, ws, key, addr):
    ex = configure(ccxtpro.hyperliquid({"walletAddress": addr, "privateKey": key}), base, ws)
    results = {}
    try:
        await ex.load_markets()
        ob = await asyncio.wait_for(ex.watch_order_book(SYMBOL), 15)
        results["watch_order_book"] = f"OK bids {ob['bids'][:1]} asks {ob['asks'][:1]}"
        ob2 = await asyncio.wait_for(ex.watch_order_book(SYMBOL), 15)
        results["watch_order_book (update)"] = f"OK nonce {ob2.get('nonce')} ts {ob2.get('timestamp')}"
        tr = await asyncio.wait_for(ex.watch_trades(SYMBOL), 30)
        results["watch_trades"] = f"OK {len(tr)} trades"
        mid = (ob["bids"][0][0] + ob["asks"][0][0]) / 2
        amt = float(ex.amount_to_precision(SYMBOL, 15 / mid))
        watcher = asyncio.ensure_future(ex.watch_orders(SYMBOL))
        fills = asyncio.ensure_future(ex.watch_my_trades(SYMBOL))
        await asyncio.sleep(2)
        o = await ex.create_order(SYMBOL, "limit", "buy", amt, float(ex.price_to_precision(SYMBOL, mid * 0.85)))
        upd = await asyncio.wait_for(watcher, 10)
        results["watch_orders"] = "OK " + json.dumps([(u["id"], u["status"]) for u in upd])
        # arm the next watch before the action: ccxt.pro only resolves on frames that
        # arrive after the call
        watcher = asyncio.ensure_future(ex.watch_orders(SYMBOL))
        await asyncio.sleep(0.5)
        await ex.cancel_order(o["id"], SYMBOL)
        upd = await asyncio.wait_for(watcher, 10)
        results["watch_orders (cancel)"] = "OK " + json.dumps([(u["id"], u["status"]) for u in upd])
        # the first watch_my_trades result is the userFills snapshot (earlier fills), as on
        # mainnet; keep watching until the fill of the new order arrives
        mt = await asyncio.wait_for(fills, 10)
        mkt = await ex.create_order(SYMBOL, "market", "buy", amt, mid)
        deadline = time.time() + 10
        while not any(t["order"] == mkt["id"] for t in mt):
            mt = await asyncio.wait_for(ex.watch_my_trades(SYMBOL), max(0.1, deadline - time.time()))
        results["watch_my_trades"] = "OK new fill " + json.dumps(
            [(t["order"], t["price"], t["amount"]) for t in mt if t["order"] == mkt["id"]])
        try:
            pos = await asyncio.wait_for(ex.watch_positions([SYMBOL]), 15)
            results["watch_positions"] = "OK " + json.dumps([(p["symbol"], p["contracts"]) for p in pos])
        except Exception as e:  # noqa: BLE001
            results["watch_positions"] = f"FAIL {type(e).__name__}: {e}"
        try:
            o = await ex.create_order_ws(SYMBOL, "market", "sell", amt, mid, {"reduceOnly": True})
            results["create_order_ws (close)"] = f"OK {o['id']} {o.get('status')} filled {o.get('filled')}"
        except Exception as e:  # noqa: BLE001
            results["create_order_ws (close)"] = f"FAIL {type(e).__name__}: {e}"
    except Exception as e:  # noqa: BLE001
        results["pro (aborted)"] = f"FAIL {type(e).__name__}: {e}"
    finally:
        await ex.close()
    for k, v in results.items():
        print(f"{'OK  ' if v.startswith('OK') else 'FAIL'} {k}: {v[3:] if v.startswith('OK') else v[5:]}")
        RESULTS.append((k, "OK" if v.startswith("OK") else "FAIL", v[5:] if not v.startswith("OK") else None))


def main():
    global LOG
    ap = argparse.ArgumentParser()
    ap.add_argument("--base-url", default="http://127.0.0.1:3001")
    ap.add_argument("--ws-url", default=None, help="default: base url with ws:// and /ws")
    ap.add_argument("--key", help="hex private key (default: fresh throwaway)")
    ap.add_argument("--log", default="ccxt_capture.jsonl")
    ap.add_argument("--no-pro", action="store_true")
    ap.add_argument("-v", action="store_true")
    a = ap.parse_args()
    if "hyperliquid.xyz" in a.base_url:
        sys.exit("refusing to sign against a real Hyperliquid host")
    ws = a.ws_url or "ws" + a.base_url[len("http"):].rstrip("/") + "/ws"
    acct = Account.from_key(a.key) if a.key else Account.create()
    key = acct.key.hex()
    key = key if key.startswith("0x") else "0x" + key
    print(f"address {acct.address}")
    LOG = open(a.log, "a")
    ex = configure(Logged({"walletAddress": acct.address, "privateKey": key}), a.base_url)
    rest_flow(ex)
    if not a.no_pro:
        asyncio.run(pro_flow(a.base_url, ws, key, acct.address))
    fails = [r for r in RESULTS if r[1] != "OK"]
    print(f"\n{len(RESULTS) - len(fails)}/{len(RESULTS)} steps OK")
    for n, _, e in fails:
        print(f"  FAIL {n}: {e or ''}")
    sys.exit(1 if fails else 0)


if __name__ == "__main__":
    main()
