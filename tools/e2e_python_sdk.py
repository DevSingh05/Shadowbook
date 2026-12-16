#!/usr/bin/env python3
"""End-to-end check of a local Shadowbook with the official Hyperliquid Python SDK.

The SDK is used unmodified: only its base URL points at Shadowbook. The script reads meta and
user state, sets leverage, market-opens a small position, places a resting limit order away
from the market, modifies it, cancels it, reads open orders, fills and user state, listens to
userFills and orderUpdates over the SDK's websocket manager, places a stop loss and a take
profit on the open position and a normalTpsl bracket, reads them back with frontend_open_orders,
cancels them, market-closes, then opens and closes a small isolated-margin position.

It then creates a sub-account and a vault, funds them, trades for them through vaultAddress, converts a fresh
account into a 2-of-2 multi-sig user, trades for it through multiSig
with the SDK's own signing helpers and converts it back.

With --hip3-coin it also sends USDC to that builder dex, market-opens and closes there and checks
the per-dex state and the HIP-3 fee; with --spot-coin it moves USDC to spot, buys and sells the
pair and checks balances and fee tokens. --skip-main leaves out the --coin flow, for a replay
that has only a HIP-3 recording.

Usage:
    python tools/e2e_python_sdk.py --base-url http://127.0.0.1:3001 [--coin BTC] [--size 0.001]
        [--hip3-coin xyz:XYZ100] [--spot-coin @107] [--skip-main]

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
from hyperliquid.utils.signing import (
    CONVERT_TO_MULTI_SIG_USER_SIGN_TYPES,
    float_to_wire,
    get_timestamp_ms,
    sign_l1_action,
    sign_multi_sig_l1_action_payload,
    sign_multi_sig_user_signed_action_payload,
)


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
    parser.add_argument("--hip3-coin", default="", help="also trade this builder-dex perp, e.g. xyz:XYZ100")
    parser.add_argument("--hip3-size", type=float, default=0.001)
    parser.add_argument("--spot-coin", default="", help="also buy and sell this spot pair, e.g. @107")
    parser.add_argument("--spot-size", type=float, default=0.5)
    parser.add_argument("--skip-main", action="store_true", help="skip the --coin perp flow")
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

    # A builder dex has to be named for the SDK to map its coins to asset ids.
    perp_dexs = ["", args.hip3_coin.split(":")[0]] if args.hip3_coin else None
    info = run.step(
        "construct Info (spotMeta, meta, websocket connect)",
        lambda: Info(base_url, skip_ws=False, perp_dexs=perp_dexs),
    )
    if info is None:
        return finish(run, ws_messages)
    exchange = run.step("construct Exchange", lambda: Exchange(wallet, base_url, perp_dexs=perp_dexs))
    if exchange is None:
        return finish(run, ws_messages)

    if not args.skip_main:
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

        # --- Trigger orders on the open position -------------------------------------------------
        sl_px = float(f"{mid * 0.85:.5g}")
        tp_px = float(f"{mid * 1.15:.5g}")

        def trigger(px, tpsl):
            return {"trigger": {"triggerPx": px, "isMarket": True, "tpsl": tpsl}}

        def resting_oid(response):
            st = statuses(response) or [{}]
            return st[0].get("resting", {}).get("oid") if isinstance(st[0], dict) else None

        sl = run.step(
            f"exchange.order stop loss sell {size} trigger {sl_px}",
            lambda: exchange.order(coin, False, size, sl_px, trigger(sl_px, "sl"), reduce_only=True),
            expect_status("resting"),
        )
        tp = run.step(
            f"exchange.order take profit sell {size} trigger {tp_px}",
            lambda: exchange.order(coin, False, size, tp_px, trigger(tp_px, "tp"), reduce_only=True),
            expect_status("resting"),
        )
        sl_oid, tp_oid = resting_oid(sl), resting_oid(tp)

        bracket_px = float(f"{mid * 0.90:.5g}")
        bracket_sz = round(max(size, 12.0 / max(bracket_px, 1e-9)), sz_decimals)
        bracket_orders = [
            {"coin": coin, "is_buy": True, "sz": bracket_sz, "limit_px": bracket_px,
             "order_type": {"limit": {"tif": "Gtc"}}, "reduce_only": False},
            {"coin": coin, "is_buy": False, "sz": bracket_sz, "limit_px": tp_px,
             "order_type": trigger(tp_px, "tp"), "reduce_only": True},
            {"coin": coin, "is_buy": False, "sz": bracket_sz, "limit_px": float(f"{mid * 0.80:.5g}"),
             "order_type": trigger(float(f"{mid * 0.80:.5g}"), "sl"), "reduce_only": True},
        ]

        def all_resting(response):
            problem = expect_ok(response)
            if problem:
                return problem
            st = statuses(response)
            ok = len(st) == 3 and all(isinstance(x, dict) and "resting" in x for x in st)
            return None if ok else f"statuses {st!r}"

        bracket = run.step(
            "exchange.bulk_orders normalTpsl bracket (limit + TP + SL)",
            lambda: exchange.bulk_orders(bracket_orders, grouping="normalTpsl"),
            all_resting,
        )
        parent_oid = resting_oid(bracket)

        def triggers_listed(orders):
            by_oid = {o["oid"]: o for o in orders}
            s, t, p = by_oid.get(sl_oid), by_oid.get(tp_oid), by_oid.get(parent_oid)
            if not s or not t or not p:
                return f"missing sl/tp/parent in {orders!r}"
            if s["orderType"] != "Stop Market" or not s["isTrigger"] or s["tif"] is not None:
                return f"stop row {s!r}"
            if s["triggerCondition"] != f"Price below {sl_px:g}":
                return f"stop condition {s['triggerCondition']!r}"
            if t["orderType"] != "Take Profit Market" or float(t["triggerPx"]) != tp_px:
                return f"take profit row {t!r}"
            kids = p["children"]
            if len(kids) != 2 or {k["orderType"] for k in kids} != {"Stop Market", "Take Profit Market"}:
                return f"bracket children {kids!r}"
            return None

        run.step("info.frontend_open_orders (triggers and bracket)", lambda: info.frontend_open_orders(address),
                 triggers_listed)

        def all_success(response):
            problem = expect_ok(response)
            if problem:
                return problem
            st = statuses(response)
            return None if st == ["success"] * 3 else f"statuses {st!r}"

        run.step(
            "exchange.bulk_cancel (stop, take profit, bracket parent)",
            lambda: exchange.bulk_cancel([{"coin": coin, "oid": o} for o in (sl_oid, tp_oid, parent_oid)]),
            all_success,
        )
        run.step(
            "info.frontend_open_orders (empty after cancel)",
            lambda: info.frontend_open_orders(address),
            lambda o: None if o == [] else f"still open: {o!r}",
        )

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

        # --- Isolated margin -----------------------------------------------------------------------
        run.step(
            f"exchange.update_leverage {args.leverage}x isolated",
            lambda: exchange.update_leverage(args.leverage, coin, is_cross=False),
            expect_ok,
        )
        run.step(
            f"exchange.market_open {coin} buy {size} (isolated)",
            lambda: exchange.market_open(coin, True, size, None, 0.01),
            expect_status("filled"),
        )
        run.step("exchange.update_isolated_margin +1", lambda: exchange.update_isolated_margin(1, coin), expect_ok)

        def isolated_state(s):
            positions = [p["position"] for p in s["assetPositions"] if p["position"]["coin"] == coin]
            if not positions:
                return f"no {coin} position"
            lev = positions[0]["leverage"]
            if lev.get("type") != "isolated" or lev.get("value") != args.leverage or "rawUsd" not in lev:
                return f"leverage {lev!r}"
            if float(s["crossMarginSummary"]["totalMarginUsed"]) != 0:
                return f"cross margin used {s['crossMarginSummary']!r}"
            return None

        run.step("info.user_state (isolated leverage)", lambda: info.user_state(address), isolated_state)
        run.step(
            "exchange.update_leverage cross with an open isolated position (refused)",
            lambda: exchange.update_leverage(args.leverage, coin, is_cross=True),
            lambda r: None if r.get("status") == "err" else f"accepted: {r!r}",
        )
        run.step(
            f"exchange.market_close {coin} (isolated)", lambda: exchange.market_close(coin), expect_status("filled")
        )
        run.step(
            "info.user_state (flat after isolated close)",
            lambda: info.user_state(address),
            lambda s: None if s["assetPositions"] == [] else f"positions left: {s['assetPositions']!r}",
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

    if args.hip3_coin:
        hip3_steps(run, info, exchange, address, args.hip3_coin, args.hip3_size)
    if args.spot_coin:
        spot_steps(run, info, exchange, address, args.spot_coin, args.spot_size)

    if not args.skip_main:
        multi_sig_steps(run, info, base_url, coin, args.size, perp_dexs)
        sub_account_steps(run, info, exchange, wallet, base_url, address, coin, args.size, perp_dexs)
        vault_steps(run, info, exchange, wallet, base_url, address, coin, args.size, perp_dexs)

    run.step("disconnect websocket", info.disconnect_websocket)
    return finish(run, ws_messages)


def sub_account_steps(run, info, exchange, wallet, base_url, address, coin, size, perp_dexs):
    """A sub-account: created, funded in micro-USD, listed, traded through vaultAddress, refunded."""
    created = run.step("exchange.create_sub_account", lambda: exchange.create_sub_account("sb-e2e"), expect_ok)
    sub = (created or {}).get("response", {}).get("data")
    if not isinstance(sub, str):
        run.step("sub-account address in the answer", lambda: created, lambda r: f"no address in {r!r}")
        return
    run.step("exchange.sub_account_transfer 100 USD in", lambda: exchange.sub_account_transfer(sub, True, 100_000_000),
             expect_ok)

    def listed(r):
        rows = [x for x in r or [] if x.get("subAccountUser", "").lower() == sub.lower()]
        if not rows:
            return f"{sub} not listed: {r!r}"
        value = float(rows[0]["clearinghouseState"]["marginSummary"]["accountValue"])
        return None if abs(value - 100) < 1e-6 else f"expected accountValue 100, got {value}"

    run.step("info.query_sub_accounts", lambda: info.query_sub_accounts(address), listed)
    for_sub = Exchange(wallet, base_url, vault_address=sub, perp_dexs=perp_dexs)
    px = float(f"{float(info.all_mids()[coin]) * 0.9:.5g}")
    rested = run.step("exchange.order for the sub-account (vaultAddress)",
                      lambda: for_sub.order(coin, True, size, px, {"limit": {"tif": "Gtc"}}), expect_status("resting"))
    run.step("info.open_orders of the sub-account",
             lambda: info.open_orders(sub),
             lambda r: None if isinstance(r, list) and len(r) == 1 else f"expected 1 order, got {r!r}")
    oid = (statuses(rested) or [{}])[0].get("resting", {}).get("oid")
    run.step("exchange.cancel for the sub-account", lambda: for_sub.cancel(coin, oid),
             lambda r: expect_ok(r) or (None if statuses(r) == ["success"] else f"statuses {statuses(r)!r}"))
    run.step("exchange.sub_account_transfer 50 USD out",
             lambda: exchange.sub_account_transfer(sub, False, 50_000_000), expect_ok)


def vault_steps(run, info, exchange, wallet, base_url, address, coin, size, perp_dexs):
    """A paper vault: created (signed with the SDK's sign_l1_action; the SDK has no helper),
    funded with vault_usd_transfer, read with vaultDetails, traded through vaultAddress."""
    ts = get_timestamp_ms()
    action = {"type": "createVault", "name": "sb-e2e vault", "description": "Shadowbook SDK e2e vault",
              "initialUsd": 100_000_000, "nonce": ts}

    def create():
        sig = sign_l1_action(wallet, action, None, ts, exchange.expires_after, False)
        return exchange._post_action(action, sig, ts)

    created = run.step("exchange.createVault (raw L1 action)", create, expect_ok)
    vault = (created or {}).get("response", {}).get("data")
    if not isinstance(vault, str):
        run.step("vault address in the answer", lambda: created, lambda r: f"no address in {r!r}")
        return
    run.step("exchange.vault_usd_transfer 50 USD in",
             lambda: exchange.vault_usd_transfer(vault, True, 50_000_000), expect_ok)

    def details(r):
        if not isinstance(r, dict) or r.get("vaultAddress") != vault:
            return f"not the vault: {r!r}"
        equity = float(r["followerState"]["vaultEquity"]) if r.get("followerState") else None
        return None if equity is not None and abs(equity - 150) < 1e-6 else f"leader equity {equity}"

    run.step("info.post vaultDetails", lambda: info.post("/info", {"type": "vaultDetails", "vaultAddress": vault,
                                                                  "user": address}), details)
    run.step("info.post userVaultEquities",
             lambda: info.post("/info", {"type": "userVaultEquities", "user": address}),
             lambda r: None if isinstance(r, list) and any(x.get("vaultAddress") == vault for x in r)
             else f"vault not listed: {r!r}")
    for_vault = Exchange(wallet, base_url, vault_address=vault, perp_dexs=perp_dexs)
    px = float(f"{float(info.all_mids()[coin]) * 0.9:.5g}")
    run.step("exchange.order for the vault (vaultAddress)",
             lambda: for_vault.order(coin, True, size, px, {"limit": {"tif": "Gtc"}}), expect_status("resting"))
    run.step("exchange.cancel for the vault",
             lambda: for_vault.cancel(coin, info.open_orders(vault)[0]["oid"]),
             lambda r: expect_ok(r) or (None if statuses(r) == ["success"] else f"statuses {statuses(r)!r}"))


def multi_sig_steps(run, info, base_url, coin, size, perp_dexs):
    """A 2-of-2 multi-sig user: converted, refused on its own key, trading through multiSig with
    the SDK's own signing helpers, then turned back into a normal user."""
    m, a, b = (Account.from_key("0x" + secrets.token_hex(32)) for _ in range(3))
    ex = {w.address: Exchange(w, base_url, perp_dexs=perp_dexs) for w in (m, a, b)}
    for label, w in (("multi-sig user", m), ("signer A", a), ("signer B", b)):
        run.step(f"exchange.schedule_cancel opens the {label}'s account",
                 lambda w=w: ex[w.address].schedule_cancel(None), expect_ok)
    run.step("exchange.convert_to_multi_sig_user (2 of A, B)",
             lambda: ex[m.address].convert_to_multi_sig_user([a.address, b.address], 2), expect_ok)

    def signers_set(r):
        if not isinstance(r, dict) or r.get("threshold") != 2:
            return f"expected threshold 2, got {r!r}"
        if sorted(r.get("authorizedUsers", [])) != sorted([a.address.lower(), b.address.lower()]):
            return f"unexpected authorizedUsers {r!r}"
        return None

    run.step("info.query_user_to_multi_sig_signers", lambda: info.query_user_to_multi_sig_signers(m.address),
             signers_set)

    mid = float(info.all_mids()[coin])
    px = float(f"{mid * 0.9:.5g}")
    action = {
        "type": "order",
        "orders": [{"a": info.name_to_asset(coin), "b": True, "p": float_to_wire(px), "s": float_to_wire(size),
                    "r": False, "t": {"limit": {"tif": "Gtc"}}}],
        "grouping": "na",
    }

    def refused(r):
        if isinstance(r, dict) and r.get("status") == "err":
            return None
        return f"expected an error, got {r!r}"

    run.step("exchange.order on the multi-sig user's own key (refused)",
             lambda: ex[m.address].order(coin, True, size, px, {"limit": {"tif": "Gtc"}}), refused)

    def sign_l1(wallets, ts):
        return [sign_multi_sig_l1_action_payload(w, action, False, None, ts, None, m.address, a.address)
                for w in wallets]

    ts = get_timestamp_ms()
    run.step("exchange.multi_sig order with 1 of 2 signatures (refused)",
             lambda: ex[a.address].multi_sig(m.address, action, sign_l1([a], ts), ts), refused)
    ts = get_timestamp_ms()
    run.step("exchange.multi_sig order signed by A and B", lambda: ex[a.address].multi_sig(
        m.address, action, sign_l1([a, b], ts), ts), expect_status("resting"))

    def one_open(r):
        return None if isinstance(r, list) and len(r) == 1 else f"expected 1 open order, got {r!r}"

    run.step("info.open_orders of the multi-sig user", lambda: info.open_orders(m.address), one_open)

    ts = get_timestamp_ms()
    revert = {"type": "convertToMultiSigUser", "signatureChainId": "0x66eee", "hyperliquidChain": "Testnet",
              "signers": "null", "nonce": ts}
    sigs = [sign_multi_sig_user_signed_action_payload(
        w, revert, False, CONVERT_TO_MULTI_SIG_USER_SIGN_TYPES, "HyperliquidTransaction:ConvertToMultiSigUser",
        m.address, a.address) for w in (a, b)]
    run.step("exchange.multi_sig convert back to a normal user",
             lambda: ex[a.address].multi_sig(m.address, revert, sigs, ts), expect_ok)
    run.step("info.query_user_to_multi_sig_signers (null again)",
             lambda: info.query_user_to_multi_sig_signers(m.address),
             lambda r: None if r is None else f"expected null, got {r!r}")


def hip3_steps(run, info, exchange, address, coin, size):
    """A builder-dex perp: collateral sent to its dex, a market open and close, the dex's state."""
    dex = coin.split(":")[0]
    run.step(
        f"exchange.order {coin} without collateral on {dex} (refused)",
        lambda: exchange.market_open(coin, True, size, None, 0.05),
        lambda r: None
        if (statuses(r) or [{}])[0].get("error", "").startswith("Insufficient margin to place order.")
        else f"expected the margin refusal, got {r!r}",
    )
    run.step(f"exchange.send_asset 100 USDC to the {dex} dex",
             lambda: exchange.send_asset(address, "", dex, "USDC", 100.0), expect_ok)

    def dex_funded(s):
        return None if float(s["marginSummary"]["accountValue"]) == 100.0 else f"got {s['marginSummary']!r}"

    run.step(f"info.user_state dex={dex} (funded)", lambda: info.user_state(address, dex), dex_funded)
    opened = run.step(f"exchange.market_open {coin} buy {size}",
                      lambda: exchange.market_open(coin, True, size, None, 0.05), expect_status("filled"))
    st = statuses(opened) or [{}]
    if isinstance(st[0], dict) and "filled" in st[0]:
        print(f"       filled {st[0]['filled']['totalSz']} @ {st[0]['filled']['avgPx']}")

    def hip3_fill(fills):
        rows = [f for f in fills if f["coin"] == coin]
        if not rows:
            return f"no {coin} fill"
        f = rows[0]
        # deployerFeeScale 1.0 and growth mode on xyz:XYZ100: 0.00045 x 2 x 0.1 = 0.00009.
        expected = float(f["px"]) * float(f["sz"]) * 0.00009
        if abs(float(f["fee"]) - expected) > 1e-6:
            return f"fee {f['fee']}, expected {expected:.6f} for {f!r}"
        return None

    run.step(f"info.user_fills ({coin} fee at the HIP-3 rate)", lambda: info.user_fills(address), hip3_fill)

    def dex_position(s):
        coins = [p["position"]["coin"] for p in s["assetPositions"]]
        return None if coins == [coin] else f"positions {coins!r}"

    run.step(f"info.user_state dex={dex} (position)", lambda: info.user_state(address, dex), dex_position)
    run.step(
        "info.user_state first dex (no HIP-3 position)",
        lambda: info.user_state(address),
        lambda s: None if all(p["position"]["coin"] != coin for p in s["assetPositions"]) else "leaked",
    )
    run.step(f"exchange.market_close {coin}", lambda: exchange.market_close(coin, None, None, 0.05),
             expect_status("filled"))


def spot_steps(run, info, exchange, address, coin, size):
    """A spot pair: USDC moved to spot, a market buy and sell, balances and fills."""
    run.step("exchange.usd_class_transfer 100 USDC perp -> spot",
             lambda: exchange.usd_class_transfer(100.0, False), expect_ok)

    def usdc_row(s):
        rows = [b for b in s.get("balances", []) if b["coin"] == "USDC"]
        return None if rows and float(rows[0]["total"]) == 100.0 else f"balances {s!r}"

    run.step("info.spot_user_state (100 USDC)", lambda: info.spot_user_state(address), usdc_row)
    bought = run.step(f"exchange.market_open {coin} buy {size}",
                      lambda: exchange.market_open(coin, True, size, None, 0.02), expect_status("filled"))
    st = statuses(bought) or [{}]
    if isinstance(st[0], dict) and "filled" in st[0]:
        print(f"       filled {st[0]['filled']['totalSz']} @ {st[0]['filled']['avgPx']}")

    def spot_fills(fills):
        rows = [f for f in fills if f["coin"] == coin]
        if not rows:
            return f"no {coin} fill"
        f = rows[0]
        if f["dir"] != "Buy" or f["feeToken"] == "USDC":
            return f"expected a Buy paying its fee in the base token: {f!r}"
        expected = float(f["sz"]) * 0.0007
        if abs(float(f["fee"]) - expected) > 1e-8:
            return f"fee {f['fee']}, expected {expected:.8f}"
        return None

    run.step(f"info.user_fills ({coin} buy, fee in the base token)", lambda: info.user_fills(address), spot_fills)
    state = run.step("info.spot_user_state (base token bought)", lambda: info.spot_user_state(address),
                     lambda s: None if len(s.get("balances", [])) >= 2 else f"balances {s!r}")
    base = [b for b in (state or {}).get("balances", []) if b["coin"] != "USDC"]
    held = float(base[0]["total"]) if base else 0.0
    sz_decimals = info.asset_to_sz_decimals[info.coin_to_asset[info.name_to_coin[coin]]]
    sell = float(int(held * 10**sz_decimals) / 10**sz_decimals)
    run.step(f"exchange.market_open {coin} sell {sell}",
             lambda: exchange.market_open(coin, False, sell, None, 0.02), expect_status("filled"))

    def sold(fills):
        rows = [f for f in fills if f["coin"] == coin]
        if not rows or rows[0]["dir"] != "Sell" or rows[0]["feeToken"] != "USDC":
            return f"expected a Sell paying USDC: {rows[:1]!r}"
        return None

    run.step(f"info.user_fills ({coin} sell, fee in USDC)", lambda: info.user_fills(address), sold)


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
