"""Demo bot for the Shadowbook dashboards.

Trades BTC, ETH and SOL (or --coins) with paper money against a local Shadowbook server so the dashboard has
something to show: it quotes a bid and an ask near the touch (maker fills from the
queue model), occasionally takes a directional market order, and keeps a stop loss
and take profit on its position. New random key per live run. Strategy replays use a public test identity.

    python demo_bot.py --base-url http://127.0.0.1:3001 --minutes 15
    python demo_bot.py --coins BTC --sleep 0 --until-feed-ends   # as fast as it can, on a replay
"""

import argparse
import json
import os
import random
import secrets
import time
import urllib.request

from eth_account import Account
from hyperliquid.exchange import Exchange
from hyperliquid.info import Info

NOTIONAL = 50.0  # paper USD per order, per coin


def best(info, coin):
    book = info.l2_snapshot(coin)
    bids, asks = book["levels"]
    return float(bids[0]["px"]), float(asks[0]["px"])


def statuses(resp):
    try:
        return resp["response"]["data"]["statuses"]
    except (KeyError, TypeError):
        return [resp]


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--base-url", default="http://127.0.0.1:3001")
    ap.add_argument("--minutes", type=float, default=15)
    ap.add_argument("--coins", default="BTC,ETH,SOL", help="comma-separated coins to trade")
    ap.add_argument("--sleep", type=float, default=2.5, help="seconds between decisions (0 = as fast as possible)")
    ap.add_argument("--until-feed-ends", action="store_true", help="stop when a replayed recording runs out")
    ap.add_argument("--quiet", action="store_true", help="print a progress line instead of every order")
    ap.add_argument("--strategy-clock", action="store_true", help="step a local strategy replay using a public demo key")
    args = ap.parse_args()
    if args.strategy_clock:
        from strategy_clock import StrategyClock
        with StrategyClock(args.base_url) as clock:
            run(args, clock)
    else:
        run(args, None)


def run(args, clock):
    coins = [c.strip().upper() for c in args.coins.split(",") if c.strip()]

    # The fixed public test key is used only after verifying the local replay.
    # Never fund this address. Live demos still get fresh random identities.
    wallet = Account.from_key(bytes.fromhex("11" * 32) if clock else secrets.token_bytes(32))
    rng = random.Random(42) if clock else random
    here = os.path.dirname(os.path.abspath(__file__))
    # Only the bot on the main demo server tells the web dashboard which account to show.
    if not clock and args.base_url.rstrip("/").endswith(":3001"):
        with open(os.path.join(here, "dashboard", "bot.json"), "w") as f:
            json.dump({"address": wallet.address.lower()}, f)

    info = Info(args.base_url, skip_ws=True)
    ex = Exchange(wallet, args.base_url)
    print(f"demo bot {wallet.address} on {args.base_url} (paper money, {', '.join(coins)})")

    # Order size per coin: about NOTIONAL dollars, rounded to the coin's size precision.
    decimals = {a["name"]: a["szDecimals"] for a in info.meta()["universe"]}
    size = {}
    for coin in list(coins):
        try:
            bid, ask = best(info, coin)
            d = decimals.get(coin, 2)
            size[coin] = max(round(NOTIONAL / ask, d), 10 ** -d)
            ex.update_leverage(10, coin, True)
            print(f"  {coin}: size {size[coin]} at ~{ask}")
        except Exception as e:
            if clock:
                raise
            print(f"  {coin}: skipped ({e})")
            coins.remove(coin)

    say = (lambda *a: None) if args.quiet else print
    quotes = {c: {} for c in coins}  # coin -> side -> (oid, px)
    stops = {c: [] for c in coins}
    end = time.time() + args.minutes * 60
    tick = 0
    while clock is not None or time.time() < end:
        if clock and (clock.ended or (tick and not clock.advance())):
            break
        tick += 1
        if args.until_feed_ends and not clock:
            with urllib.request.urlopen(args.base_url + "/shadowbook/health") as r:
                if json.load(r).get("feedEnded"):
                    break
            if args.quiet and tick % 10 == 0:
                print(f"\r  {tick} decisions made", end="", flush=True)
        for n, coin in enumerate(coins):
            sz, max_pos = size[coin], size[coin] * 4
            try:
                bid, ask = best(info, coin)
                state = info.user_state(wallet.address)
                pos = 0.0
                for p in state["assetPositions"]:
                    if p["position"]["coin"] == coin:
                        pos = float(p["position"]["szi"])

                # Quote at the touch, refresh when the market moves away.
                for is_buy, px in ((True, bid), (False, ask)):
                    side = "B" if is_buy else "A"
                    if (is_buy and pos >= max_pos) or (not is_buy and pos <= -max_pos):
                        continue
                    cur = quotes[coin].get(side)
                    live = {o["oid"] for o in info.open_orders(wallet.address)}
                    if cur and cur[0] in live and abs(cur[1] - px) <= px * 0.00007:
                        continue
                    if cur and cur[0] in live:
                        ex.cancel(coin, cur[0])
                    r = statuses(ex.order(coin, is_buy, sz, px, {"limit": {"tif": "Alo"}}))[0]
                    if isinstance(r, dict) and "resting" in r:
                        quotes[coin][side] = (r["resting"]["oid"], px)
                        say(f"{coin} quote {'bid' if is_buy else 'ask'} {sz} @ {px}")

                # Every so often take liquidity in a random direction (staggered per coin).
                if (tick + 2 * n) % 6 == 0 and abs(pos) < max_pos:
                    is_buy = rng.random() < 0.5
                    r = statuses(ex.market_open(coin, is_buy, sz, None, 0.01))[0]
                    if isinstance(r, dict) and "filled" in r:
                        f = r["filled"]
                        say(f"{coin} market {'buy' if is_buy else 'sell'} {f['totalSz']} @ {f['avgPx']}")

                # Keep a stop loss and take profit on the open position.
                if tick % 4 == 0:
                    for oid in stops[coin]:
                        ex.cancel(coin, oid)
                    stops[coin] = []
                    if abs(pos) >= sz:
                        mid = (bid + ask) / 2
                        long = pos > 0
                        for tpsl, px in (("sl", mid * (0.995 if long else 1.005)),
                                         ("tp", mid * (1.004 if long else 0.996))):
                            px = float(f"{px:.5g}")
                            ot = {"trigger": {"triggerPx": px, "isMarket": True, "tpsl": tpsl}}
                            r = statuses(ex.order(coin, not long, abs(pos), px, ot, reduce_only=True))[0]
                            if isinstance(r, dict) and "resting" in r:
                                stops[coin].append(r["resting"]["oid"])

                # Flatten if the position grows too large.
                if abs(pos) > max_pos:
                    ex.market_close(coin)
                    say(f"{coin} flatten")
            except Exception as e:  # keep the demo running through transient errors
                if clock:
                    raise
                say(f"{coin} error: {e}")
        if args.sleep and not clock:
            time.sleep(args.sleep)
    if args.until_feed_ends or clock:
        print(f"\r  {tick} decisions made")
        return  # the recorded market is over; there is nothing left to trade against

    for o in info.open_orders(wallet.address):
        ex.cancel(o["coin"], o["oid"])
    for coin in coins:
        try:
            ex.market_close(coin)
        except Exception:
            pass
    print("demo bot done")


if __name__ == "__main__":
    main()
