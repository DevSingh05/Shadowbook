#!/usr/bin/env python3
"""Run Freqtrade live (dry_run false) against a local Shadowbook and check every step.

    python ft_flow.py --base-url http://127.0.0.1:3001 --freqtrade .venv/bin/freqtrade \
        --workdir /tmp/ft-run [--strategy-minutes 8]

Needs `shadowbook serve --default-source mainnet` (ccxt signs as mainnet) on --base-url.
The script makes a throwaway key, writes a Freqtrade config from config.template.json next
to this file, starts `freqtrade trade` itself (and stops it at the end), and drives it
through Freqtrade's REST API. Shadowbook's own /info and admin endpoints are used to check
what Freqtrade did. Each step prints OK or FAIL; the exit code is the number of failures.

It refuses a base URL on hyperliquid.xyz: Freqtrade runs in live mode and signs real orders.

Futures, isolated margin. The steps: forced entries through the REST API (market and limit,
long and short, leverage 5, 3 and 2), stoploss on exchange matched to a Shadowbook trigger
order, an unfilled limit entry canceled, the BTC stop fired by moving the mark with
POST /shadowbook/mark, a restart of Freqtrade with an open trade, an added entry (position
adjustment), a partial exit, the oversized stop firing, a forced exit, a strategy session on
SOL (ShadowbookProbe: a long or short every minute, closed two minutes later), and a check
that Freqtrade's trades match Shadowbook's fills and account value. --funding also holds an
XRP short across the next funding hour and compares funding.
"""
import argparse
import base64
import json
import shutil
import signal
import subprocess
import sys
import time
import traceback
import urllib.error
import urllib.request
from pathlib import Path

from eth_account import Account

HERE = Path(__file__).resolve().parent
API = "http://127.0.0.1:{port}/api/v1"
AUTH = ("probe", "probe")
RESULTS = []
STRATEGY_PAIR = "SOL/USDC:USDC"
FUNDING_PAIR = "XRP/USDC:USDC"


class Fail(Exception):
    pass


class Quiet(tuple):
    """A step result that prints as a short text."""

    def __new__(cls, value, text):
        obj = super().__new__(cls, value)
        obj.text = text
        return obj

    def __str__(self):
        return self.text


def http(method, url, body=None, auth=None, timeout=30):
    data = json.dumps(body).encode() if body is not None else None
    req = urllib.request.Request(url, data=data, method=method)
    req.add_header("content-type", "application/json")
    if auth:
        req.add_header("authorization", "Basic " + base64.b64encode(f"{auth[0]}:{auth[1]}".encode()).decode())
    try:
        with urllib.request.urlopen(req, timeout=timeout) as r:
            return json.loads(r.read() or b"null")
    except urllib.error.HTTPError as e:
        raise Fail(f"{method} {url} -> {e.code} {e.read()[:300]!r}") from None


class Run:
    def __init__(self, args):
        self.args = args
        self.base = args.base_url.rstrip("/")
        self.api = API.format(port=args.api_port)
        self.work = Path(args.workdir).resolve()
        self.work.mkdir(parents=True, exist_ok=True)
        acct = Account.from_key(args.key) if args.key else Account.create()
        self.addr = acct.address
        self.key = "0x" + acct.key.hex().removeprefix("0x")
        self.proc = None
        self.freqtrade = shutil.which(args.freqtrade) or args.freqtrade
        self.freqtrade = str(Path(self.freqtrade).absolute())
        self.ft_log = self.work / "freqtrade.log"

    # --- Shadowbook side -------------------------------------------------------------
    def info(self, body):
        return http("POST", self.base + "/info", body)

    def state(self):
        return self.info({"type": "clearinghouseState", "user": self.addr})

    def position(self, coin):
        for p in self.state()["assetPositions"]:
            if p["position"]["coin"] == coin:
                return p["position"]
        return None

    def open_orders(self):
        return self.info({"type": "frontendOpenOrders", "user": self.addr})

    def order_status(self, oid):
        return self.info({"type": "orderStatus", "user": self.addr, "oid": int(oid)})

    def set_mark(self, coin, px):
        return http("POST", self.base + "/shadowbook/mark", {"coin": coin, "markPx": str(px)})

    def mid(self, coin):
        return float(self.info({"type": "allMids"})[coin])

    # --- Freqtrade side --------------------------------------------------------------
    def ft(self, method, path, body=None):
        return http(method, self.api + path, body, auth=AUTH, timeout=60)

    def write_config(self):
        cfg = json.loads((HERE / "config.template.json").read_text())
        cfg["db_url"] = f"sqlite:///{self.work / 'trades.sqlite'}"
        cfg["user_data_dir"] = str(self.work / "user_data")
        cfg["strategy_path"] = str(HERE / "strategies")
        cfg["api_server"]["listen_port"] = self.args.api_port
        ex = cfg["exchange"]
        ex["walletAddress"] = self.addr
        ex["privateKey"] = self.key
        ex["ccxt_config"]["urls"]["api"] = {
            "public": self.base,
            "private": self.base,
            "ws": {"public": self.base.replace("http", "ws", 1) + "/ws"},
        }
        (self.work / "user_data").mkdir(exist_ok=True)
        path = self.work / "config.json"
        path.write_text(json.dumps(cfg, indent=2))
        return path

    def start_freqtrade(self):
        cfg = self.write_config()
        out = open(self.work / "freqtrade.out", "a")
        self.proc = subprocess.Popen(
            [self.freqtrade, "trade", "-c", str(cfg), "--logfile", str(self.ft_log), "-v"],
            stdout=out, stderr=subprocess.STDOUT, cwd=self.work,
        )
        print(f"     freqtrade pid {self.proc.pid}", flush=True)
        deadline = time.time() + 120
        while time.time() < deadline:
            if self.proc.poll() is not None:
                raise Fail(f"freqtrade exited with {self.proc.returncode}; see {self.ft_log}")
            try:
                if self.ft("GET", "/show_config")["state"] == "running":
                    return self.ft("GET", "/show_config")
            except (Fail, OSError):
                pass
            time.sleep(2)
        raise Fail("freqtrade API did not come up in 120 s")

    def stop_freqtrade(self):
        if self.proc and self.proc.poll() is None:
            self.proc.send_signal(signal.SIGINT)
            try:
                self.proc.wait(60)
            except subprocess.TimeoutExpired:
                self.proc.kill()
                self.proc.wait()
        self.proc = None

    def open_trade(self, pair):
        for t in self.ft("GET", "/status"):
            if t["pair"] == pair:
                return t
        return None

    def closed_trades(self):
        return [t for t in self.ft("GET", "/trades?limit=500")["trades"] if not t["is_open"]]

    def wait(self, what, fn, timeout=90, every=2):
        deadline = time.time() + timeout
        last = None
        while time.time() < deadline:
            try:
                last = fn()
            except Fail as e:
                last = e
            if last and not isinstance(last, Exception):
                return last
            time.sleep(every)
        raise Fail(f"timed out after {timeout}s waiting for {what}; last={last!r}")

    def ft_errors(self):
        """ERROR lines in the Freqtrade log, grouped by message head."""
        if not self.ft_log.exists():
            return {}
        out = {}
        for line in self.ft_log.read_text().splitlines():
            if " - ERROR - " in line:
                msg = line.split(" - ERROR - ", 1)[1]
                head = msg.split(" order ")[0] if msg.startswith("Could not cancel stoploss") else msg[:160]
                out[head] = out.get(head, 0) + 1
        return out


def step(name, fn):
    try:
        out = fn()
        RESULTS.append((name, True))
        print(f"OK   {name}: {out}", flush=True)
        return out
    except Exception as e:  # noqa: BLE001 - every failure is recorded
        RESULTS.append((name, False))
        print(f"FAIL {name}: {e}", flush=True)
        if not isinstance(e, Fail):
            traceback.print_exc()
        return None


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--base-url", default="http://127.0.0.1:3001")
    p.add_argument("--freqtrade", default="freqtrade", help="path to the freqtrade executable")
    p.add_argument("--workdir", required=True, help="config, database and logs go here")
    p.add_argument("--api-port", type=int, default=8089)
    p.add_argument("--key", help="private key (default: a new throwaway key)")
    p.add_argument("--strategy-minutes", type=float, default=8,
                   help="how long the strategy session on SOL runs")
    p.add_argument("--funding", action="store_true",
                   help="also hold an XRP short across the next hourly funding (up to 62 min) "
                        "and compare Freqtrade's funding fees with Shadowbook's userFunding")
    args = p.parse_args()
    if "hyperliquid.xyz" in args.base_url:
        sys.exit("refusing: this script signs live orders; point it at a local Shadowbook")

    r = Run(args)
    print(f"     account {r.addr}, workdir {r.work}", flush=True)
    try:
        flow(r, args)
    finally:
        r.stop_freqtrade()
    errors = r.ft_errors()
    print("     freqtrade ERROR lines:", json.dumps(errors, indent=1) if errors else "none")
    passed = sum(ok for _, ok in RESULTS)
    print(f"\n{passed}/{len(RESULTS)} steps passed")
    sys.exit(len(RESULTS) - passed)


def flow(r, args):
    step("shadowbook reachable", lambda: r.info({"type": "meta"})["universe"][0]["name"])

    def start():
        cfg = r.start_freqtrade()
        assert cfg["dry_run"] is False and cfg["trading_mode"] == "futures", cfg
        assert cfg["margin_mode"] == "isolated", cfg
        return f"{cfg['exchange']} {cfg['trading_mode']}/{cfg['margin_mode']}, dry_run={cfg['dry_run']}"

    if step("freqtrade starts live (futures, isolated)", start) is None:
        return
    r.start_value = float(r.state()["marginSummary"]["accountValue"])

    def balance():
        b = r.ft("GET", "/balance")
        usdc = [c for c in b["currencies"] if c["currency"] == "USDC"][0]
        if abs(usdc["balance"] - 10000) > 50:
            raise Fail(f"USDC balance {usdc}")
        return f"USDC {usdc['balance']}"

    step("balance read through ccxt fetch_balance", balance)

    hold = None
    if args.funding:
        def funding_open():
            r.ft("POST", "/forceenter", {"pair": FUNDING_PAIR, "side": "short", "ordertype": "market",
                                         "stakeamount": 300, "leverage": 3})
            t = r.wait("XRP short filled",
                       lambda: (t := r.open_trade(FUNDING_PAIR)) and t["amount"] > 0 and t)
            return Quiet((t,), f"trade {t['trade_id']} short {t['amount']} @ {t['open_rate']}, "
                               "held across the next funding hour")

        hold = step("forceenter short XRP to hold across a funding hour", funding_open)

    # 1. Forced market long on BTC at 5x, stoploss on exchange.
    def btc_long():
        r.ft("POST", "/forceenter", {"pair": "BTC/USDC:USDC", "side": "long", "ordertype": "market",
                                     "stakeamount": 150, "leverage": 5})
        t = r.wait("BTC trade filled", lambda: (t := r.open_trade("BTC/USDC:USDC")) and t["amount"] > 0 and t)
        pos = r.wait("BTC position", lambda: r.position("BTC"))
        lev = pos["leverage"]
        if lev != {"type": "isolated", "value": 5, "rawUsd": lev.get("rawUsd")}:
            raise Fail(f"leverage on Shadowbook {lev}")
        if abs(float(pos["szi"]) - t["amount"]) > 1e-9:
            raise Fail(f"szi {pos['szi']} vs freqtrade amount {t['amount']}")
        return f"trade {t['trade_id']} amount {t['amount']} @ {t['open_rate']}, Shadowbook isolated 5x"

    step("forceenter long BTC market, leverage 5", btc_long)

    def btc_stop():
        def sl():
            t = r.open_trade("BTC/USDC:USDC")
            o = [o for o in t["orders"] if o["ft_order_side"] == "stoploss" and o["status"] == "open"]
            return o and (t, o[0])

        t, o = r.wait("stoploss on exchange", sl)
        rows = [x for x in r.open_orders() if str(x["oid"]) == o["order_id"]]
        if not rows:
            raise Fail(f"stoploss {o['order_id']} not in frontendOpenOrders")
        row = rows[0]
        if not (row["isTrigger"] and row["reduceOnly"] and row["side"] == "A"):
            raise Fail(f"stoploss row {row}")
        if abs(float(row["triggerPx"]) - t["stop_loss_abs"]) > 1:
            raise Fail(f"triggerPx {row['triggerPx']} vs stop {t['stop_loss_abs']}")
        return f"oid {row['oid']} {row['orderType']} {row['triggerCondition']}, sz {row['sz']}"

    step("stoploss on exchange placed as a reduce-only trigger", btc_stop)

    # 2. Limit short on ETH far above the market: rests, then the open order is canceled.
    def eth_limit():
        px = round(r.mid("ETH") * 1.05, 1)
        r.ft("POST", "/forceenter", {"pair": "ETH/USDC:USDC", "side": "short", "ordertype": "limit",
                                     "price": px, "stakeamount": 100, "leverage": 2})
        t = r.wait("ETH limit order", lambda: r.open_trade("ETH/USDC:USDC"))
        oid = [o for o in t["orders"] if o["ft_order_side"] == "sell"][0]["order_id"]
        st = r.order_status(oid)["order"]["status"]
        if st != "open":
            raise Fail(f"order {oid} is {st}")
        return Quiet((t, oid, px), f"trade {t['trade_id']} oid {oid} resting at {px}")

    lim = step("forceenter short ETH limit 5% above mid rests on the book", eth_limit)

    def eth_cancel():
        t, oid, _ = lim
        try:
            r.ft("DELETE", f"/trades/{t['trade_id']}/open-order")
        except Fail as e:
            # Freqtrade cancels the order, deletes the trade (it never filled), then fails to
            # read the deleted trade back for its reply: a 502 "no active trade" on every
            # exchange. The checks below are what matters.
            if "no active trade" not in str(e):
                raise
        r.wait("ETH trade removed", lambda: r.open_trade("ETH/USDC:USDC") is None)
        st = r.order_status(oid)["order"]["status"]
        if st != "canceled":
            raise Fail(f"order {oid} is {st}")
        return f"oid {oid} canceled, trade removed"

    if lim:
        step("cancel the unfilled entry through the API", eth_cancel)

    # 3. Fire the BTC stop by moving the mark below its trigger.
    def btc_stop_fires():
        t = r.open_trade("BTC/USDC:USDC")
        stop = t["stop_loss_abs"]
        r.set_mark("BTC", round(stop * 0.997))
        def closed():
            for c in r.closed_trades():
                if c["trade_id"] == t["trade_id"]:
                    return c
            return None

        c = r.wait("BTC stoploss booked", closed, timeout=120)
        if c["exit_reason"] != "stoploss_on_exchange":
            raise Fail(f"exit_reason {c['exit_reason']}")
        if r.position("BTC") is not None:
            raise Fail("BTC position still open on Shadowbook")
        return f"exit_reason {c['exit_reason']} @ {c['close_rate']}, profit {c['profit_abs']:.4f}"

    step("stop fires on a mark move and Freqtrade books stoploss_on_exchange", btc_stop_fires)

    # 4. Market short on ETH at 2x, then forceexit.
    def eth_short():
        r.ft("POST", "/forceenter", {"pair": "ETH/USDC:USDC", "side": "short", "ordertype": "market",
                                     "stakeamount": 100, "leverage": 2})
        t = r.wait("ETH short filled", lambda: (t := r.open_trade("ETH/USDC:USDC")) and t["amount"] > 0 and t)
        pos = r.wait("ETH position", lambda: r.position("ETH"))
        if pos["leverage"]["type"] != "isolated" or pos["leverage"]["value"] != 2 or float(pos["szi"]) >= 0:
            raise Fail(f"ETH position {pos}")
        r.wait("ETH stoploss on exchange", lambda: any(
            o["ft_order_side"] == "stoploss" and o["status"] == "open"
            for o in r.open_trade("ETH/USDC:USDC")["orders"]))
        return f"trade {t['trade_id']} short {t['amount']} @ {t['open_rate']}, isolated 2x"

    step("forceenter short ETH market, leverage 2", eth_short)

    # 5. Restart Freqtrade with the ETH trade open: it must pick the trade and its stop up.
    def restart():
        r.stop_freqtrade()
        r.start_freqtrade()
        t = r.wait("ETH trade after restart", lambda: r.open_trade("ETH/USDC:USDC"))
        sl = [o for o in t["orders"] if o["ft_order_side"] == "stoploss" and o["status"] == "open"]
        if not sl:
            raise Fail(f"no open stoploss after restart: {t['orders']}")
        if r.order_status(sl[0]["order_id"])["order"]["status"] != "open":
            raise Fail("stoploss no longer open on Shadowbook")
        return f"trade {t['trade_id']} still open, stop {sl[0]['order_id']} still open"

    step("restart Freqtrade with an open trade and its stop", restart)

    def closed_trade(trade_id):
        for c in r.closed_trades():
            if c["trade_id"] == trade_id:
                return c
        return None

    def open_stop(pair):
        t = r.open_trade(pair)
        sl = [o for o in t["orders"] if o["ft_order_side"] == "stoploss" and o["status"] == "open"]
        return sl and (t, sl[0])

    # 5b. Position adjustment: add to the ETH short; Freqtrade replaces its stop.
    def eth_add():
        before = r.open_trade("ETH/USDC:USDC")
        r.ft("POST", "/forceenter", {"pair": "ETH/USDC:USDC", "side": "short", "ordertype": "market",
                                     "stakeamount": 50})
        r.wait("second ETH entry", lambda: (t := r.open_trade("ETH/USDC:USDC"))
               and t["nr_of_successful_entries"] == 2 and not t["has_open_orders"])
        t, sl = r.wait("new ETH stop", lambda: (x := open_stop("ETH/USDC:USDC"))
                       and abs(x[1]["amount"] - x[0]["amount"]) < 1e-9 and x)
        pos = r.position("ETH")
        if abs(float(pos["szi"]) + t["amount"]) > 1e-9:
            raise Fail(f"szi {pos['szi']} vs freqtrade amount {t['amount']}")
        row = [o for o in r.open_orders() if str(o["oid"]) == sl["order_id"]]
        if not row or abs(float(row[0]["sz"]) - t["amount"]) > 1e-9:
            raise Fail(f"stop {sl['order_id']} on Shadowbook: {row}")
        stops = [o for o in r.open_orders() if o["coin"] == "ETH" and o["isTrigger"]]
        if len(stops) != 1:
            raise Fail(f"{len(stops)} ETH stops on Shadowbook")
        return f"amount {before['amount']} -> {t['amount']}, stop {sl['order_id']} for {row[0]['sz']}"

    step("add to the ETH short (position adjustment) and the stop is replaced", eth_add)

    # 5c. Partial exit: Freqtrade keeps the stop, sized for the old amount, as on mainnet.
    def eth_partial():
        t = r.open_trade("ETH/USDC:USDC")
        half = round(t["amount"] / 2, 4)
        r.ft("POST", "/forceexit", {"tradeid": str(t["trade_id"]), "ordertype": "market", "amount": half})
        t2 = r.wait("partial exit filled", lambda: (x := r.open_trade("ETH/USDC:USDC"))
                    and x["amount"] < t["amount"] and not x["has_open_orders"] and x)
        pos = r.position("ETH")
        if abs(float(pos["szi"]) + t2["amount"]) > 1e-9:
            raise Fail(f"szi {pos['szi']} vs freqtrade amount {t2['amount']}")
        stops = [o for o in r.open_orders() if o["coin"] == "ETH" and o["isTrigger"]]
        return f"amount {t['amount']} -> {t2['amount']}; stop still sized {stops[0]['sz'] if stops else None}"

    step("partial exit of the ETH short", eth_partial)

    # 5d. The oversized stop fires: Shadowbook caps it at the position, Freqtrade books that.
    def eth_stop_fires():
        t = r.open_trade("ETH/USDC:USDC")
        r.set_mark("ETH", round(t["stop_loss_abs"] * 1.003, 1))
        c = r.wait("ETH stoploss booked", lambda: closed_trade(t["trade_id"]), timeout=120)
        if c["exit_reason"] != "stoploss_on_exchange":
            raise Fail(f"exit_reason {c['exit_reason']}")
        if r.position("ETH") is not None:
            raise Fail("ETH position still open on Shadowbook")
        sl = [o for o in c["orders"] if o["ft_order_side"] == "stoploss" and o["filled"]]
        if not sl or abs(sl[0]["filled"] - t["amount"]) > 1e-9:
            raise Fail(f"stop booked as {sl and sl[0]['filled']}, position was {t['amount']}")
        return f"stop filled {sl[0]['filled']} (the remaining position) @ {c['close_rate']}"

    step("the stop fires after the partial exit and is booked at the position size", eth_stop_fires)

    # 5e. Market entry and forceexit on BTC.
    def btc_exit():
        r.ft("POST", "/forceenter", {"pair": "BTC/USDC:USDC", "side": "long", "ordertype": "market",
                                     "stakeamount": 100, "leverage": 3})
        t = r.wait("BTC long", lambda: (x := r.open_trade("BTC/USDC:USDC")) and x["amount"] > 0
                   and any(o["ft_order_side"] == "stoploss" and o["status"] == "open" for o in x["orders"])
                   and x)
        lev = r.position("BTC")["leverage"]
        r.ft("POST", "/forceexit", {"tradeid": str(t["trade_id"]), "ordertype": "market"})
        c = r.wait("BTC trade closed", lambda: closed_trade(t["trade_id"]))
        if r.position("BTC") is not None:
            raise Fail("BTC position still open")
        left = [o for o in r.open_orders() if o["coin"] == "BTC"]
        if left:
            raise Fail(f"BTC orders left on Shadowbook: {left}")
        return (f"{lev['type']} {lev['value']}x, exit_reason {c['exit_reason']} @ {c['close_rate']}, "
                f"profit {c['profit_abs']:.4f}")

    step("forceenter long BTC at 3x, forceexit closes it and its stop goes", btc_exit)

    # 6. Strategy session on SOL.
    def strategy():
        deadline = time.time() + args.strategy_minutes * 60
        while time.time() < deadline:
            time.sleep(10)
        # Let the last trade close: entries stop when the session ends would need a pause,
        # so stop entering and wait for the exit of whatever is open.
        r.ft("POST", "/stopentry")
        r.wait("strategy trades closed", lambda: r.open_trade(STRATEGY_PAIR) is None, timeout=300, every=5)
        trades = [c for c in r.closed_trades() if c["pair"] == STRATEGY_PAIR]
        if not trades:
            raise Fail("no strategy trades")
        longs = sum(not c["is_short"] for c in trades)
        shorts = sum(c["is_short"] for c in trades)
        reasons = sorted({c["exit_reason"] for c in trades})
        return f"{len(trades)} round trips ({longs} long, {shorts} short), exits {reasons}"

    step(f"strategy session on {STRATEGY_PAIR} ({args.strategy_minutes:g} min)", strategy)

    if hold:
        def funding_close():
            t = hold[0]
            hour = (t["open_timestamp"] // 3_600_000 + 1) * 3_600_000
            while time.time() * 1000 < hour + 90_000:
                time.sleep(10)
            r.ft("POST", "/forceexit", {"tradeid": str(t["trade_id"]), "ordertype": "market"})

            def closed():
                for c in r.closed_trades():
                    if c["trade_id"] == t["trade_id"]:
                        return c
                return None

            c = r.wait("XRP trade closed", closed)
            rows = r.info({"type": "userFunding", "user": r.addr, "startTime": t["open_timestamp"]})
            rows = [x for x in rows if x["delta"]["coin"] == FUNDING_PAIR.split("/")[0]]
            if not rows:
                raise Fail("no funding row on Shadowbook")
            sb = sum(float(x["delta"]["usdc"]) for x in rows)
            ft = c["funding_fees"]
            if ft is None or abs(ft - sb) > max(0.05 * abs(sb), 1e-4):
                raise Fail(f"funding: Freqtrade {ft} vs Shadowbook userFunding {sb} ({len(rows)} rows)")
            return (f"{len(rows)} funding payment(s): Freqtrade {ft:.6f} vs Shadowbook {sb:.6f} USDC, "
                    f"rate {rows[0]['delta']['fundingRate']}")

        step("funding over the hour: Freqtrade's funding_fees match userFunding", funding_close)

    # 7. Reconcile Freqtrade's books with Shadowbook's.
    def reconcile():
        st = r.state()
        if st["assetPositions"]:
            raise Fail(f"positions left: {st['assetPositions']}")
        if r.ft("GET", "/status"):
            raise Fail("freqtrade still has open trades")
        fills = r.info({"type": "userFills", "user": r.addr})
        by_oid = {}
        for f in fills:
            by_oid[str(f["oid"])] = by_oid.get(str(f["oid"]), 0) + float(f["sz"])
        bad = []
        n = 0
        for c in r.closed_trades():
            for o in c["orders"]:
                if o["filled"]:
                    n += 1
                    got = by_oid.get(o["order_id"], 0)
                    if abs(got - o["filled"]) > 1e-9:
                        bad.append((c["trade_id"], o["order_id"], o["filled"], got))
        if bad:
            raise Fail(f"filled amounts differ (trade, oid, freqtrade, shadowbook): {bad}")
        # Account value moved by exactly the trades' cash flows (prices, fees, funding). The sum of
        # the fills' closedPnl can differ by a little: Hyperliquid, and Shadowbook after it, works
        # out closedPnl from the displayed (truncated) entry price, Freqtrade from exact prices.
        ft_pnl = sum(c["profit_abs"] for c in r.closed_trades())
        sb_pnl = float(st["marginSummary"]["accountValue"]) - r.start_value
        if abs(ft_pnl - sb_pnl) > 0.001:
            raise Fail(f"PnL Freqtrade {ft_pnl:.6f} vs account value change {sb_pnl:.6f}")
        return (f"{n} filled orders match userFills; PnL Freqtrade {ft_pnl:.6f} vs account value "
                f"change {sb_pnl:.6f} USDC")

    step("Freqtrade's trades match Shadowbook's fills, nothing left open", reconcile)


if __name__ == "__main__":
    main()
