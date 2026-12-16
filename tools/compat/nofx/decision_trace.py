#!/usr/bin/env python3
"""Copy nofx's decision log into Shadowbook's Flight Recorder as annotations.

nofx records one decision record per cycle (`GET /api/decisions/latest`): the model's chain of
thought, the decisions it took (open_long, close_long, wait, ...) with their reasoning, and the
execution log. This bridge polls that log and, for every new record, posts to Shadowbook's
`POST /shadowbook/annotate`:

- one `response` note per cycle: the chain of thought, with the raw decision JSON, execution log
  and account snapshot in `data` (linked to no order);
- one `decision` note per action: "open_long BTCUSDT: <reasoning>", linked by `oid` to the order
  Shadowbook saw from the trader's wallet on that coin between the action's start and the
  record's save (nofx saves the record after acting and leaves `order_id` at 0, so the time
  window and the coin are what tie them). An action with no such order (a wait, or one nofx's
  own guards blocked) is linked to nothing.

All notes of a cycle share `decisionId` `nofx-<trader>-<cycle>`, so `scope` and the dashboards
show the reasoning next to the orders it produced.

Usage (with nofx set up by tools/compat/nofx/run.sh setup):
    python3 tools/compat/nofx/decision_trace.py [--api http://127.0.0.1:18080/api]
        [--shadowbook http://127.0.0.1:3001] [--trader sb-nofx] [--interval 20] [--backfill] [--once]

Standard library only. The nofx login comes from the same credentials file setup_nofx.py writes.
"""

import argparse
import datetime as dt
import json
import os
import sys
import time
import urllib.error
import urllib.request

MAX_TEXT = 8000


def http(method, url, body=None, token=None, timeout=30):
    headers = {"Content-Type": "application/json"}
    if token:
        headers["Authorization"] = "Bearer " + token
    data = None if body is None else json.dumps(body).encode()
    req = urllib.request.Request(url, data=data, method=method, headers=headers)
    try:
        with urllib.request.urlopen(req, timeout=timeout) as r:
            return r.status, json.loads(r.read() or b"null")
    except urllib.error.HTTPError as e:
        return e.code, e.read().decode(errors="replace")[:800]


def ms(stamp):
    """Go's RFC 3339 time (nanoseconds, `Z` or an offset) to epoch milliseconds."""
    if not stamp:
        return None
    s = stamp.replace("Z", "+00:00").replace(" ", "T")
    # Python parses at most 6 fractional digits.
    if "." in s:
        head, rest = s.split(".", 1)
        digits = "".join(c for c in rest if c.isdigit())
        tz = rest[len(digits):]
        s = f"{head}.{digits[:6].ljust(6, '0')}{tz}"
    when = dt.datetime.fromisoformat(s)
    if when.tzinfo is None:
        when = when.replace(tzinfo=dt.timezone.utc)
    return int(when.timestamp() * 1000)


def coin_of(symbol):
    """nofx symbols are Binance style (BTCUSDT); Hyperliquid coins are BTC."""
    for quote in ("USDT", "USDC", "USD"):
        if symbol.endswith(quote) and len(symbol) > len(quote):
            return symbol[: -len(quote)]
    return symbol


def orders_by_oid(history):
    """`historicalOrders` rows (one per status) to one entry per oid: coin and placement time."""
    out = {}
    for row in history or []:
        o = row.get("order", {})
        oid = o.get("oid")
        if oid is None:
            continue
        t = o.get("timestamp")
        if oid not in out or (t is not None and t < out[oid]["timestamp"]):
            out[oid] = {"oid": oid, "coin": o.get("coin"), "timestamp": t, "side": o.get("side")}
    return out


def notes_for(record, orders, claimed, user, trader):
    """The annotations of one decision record. `claimed` holds oids already linked."""
    cycle = record.get("cycle_number")
    decision_id = f"nofx-{trader}-{cycle}"
    saved = ms(record.get("timestamp"))
    notes = [{
        "user": user, "kind": "response", "time": saved, "link": False, "decisionId": decision_id,
        "text": (record.get("cot_trace") or record.get("raw_response") or "")[:MAX_TEXT],
        "tags": ["nofx", f"cycle-{cycle}"],
        "data": {k: record.get(k) for k in ("decision_json", "execution_log", "account_state", "positions",
                                             "success", "error_message", "ai_request_duration_ms",
                                             "candidate_coins")},
    }]
    for action in record.get("decisions") or []:
        start = ms(action.get("timestamp")) or saved
        coin = coin_of(action.get("symbol", ""))
        match = None
        if action.get("success"):
            window = [o for o in orders.values()
                      if o["oid"] not in claimed and o["coin"] == coin and o["timestamp"] is not None
                      and start - 1000 <= o["timestamp"] <= (saved or start) + 1000]
            if window:
                match = min(window, key=lambda o: o["timestamp"])
                claimed.add(match["oid"])
        text = f"{action.get('action')} {action.get('symbol')}"
        if action.get("reasoning"):
            text += f": {action['reasoning']}"
        if action.get("error"):
            text += f" (not executed: {action['error']})"
        note = {"user": user, "kind": "decision", "time": start, "decisionId": decision_id,
                "text": text[:MAX_TEXT], "tags": ["nofx", action.get("action", "")], "data": action}
        if match:
            note["oid"] = match["oid"]
        else:
            note["link"] = False
        notes.append(note)
    return notes


def main():
    here = os.path.dirname(os.path.abspath(__file__))
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--api", default="http://127.0.0.1:18080/api")
    ap.add_argument("--shadowbook", default=os.environ.get("SHADOWBOOK_URL", "http://127.0.0.1:3001"))
    ap.add_argument("--creds", default=os.path.join(here, "../../../.research/nofx/credentials.json"))
    ap.add_argument("--trader", default="sb-nofx", help="nofx trader name")
    ap.add_argument("--interval", type=float, default=20.0, help="seconds between polls")
    ap.add_argument("--backfill", action="store_true", help="also copy the records that exist at start")
    ap.add_argument("--once", action="store_true", help="poll once and exit")
    a = ap.parse_args()

    creds = json.load(open(a.creds))
    s, r = http("POST", a.api + "/login", {"email": creds["nofx_user_email"], "password": creds["nofx_user_password"]})
    if s != 200:
        sys.exit(f"nofx login failed: {s} {r}")
    token = r["token"]
    s, traders = http("GET", a.api + "/my-traders", token=token)
    match = [t for t in (traders or []) if t.get("trader_name", t.get("name")) == a.trader]
    if s != 200 or not match:
        sys.exit(f"no nofx trader named {a.trader!r}")
    trader_id = match[0].get("trader_id") or match[0].get("id")
    user = creds["hl_address"].lower()
    sb = a.shadowbook.rstrip("/")
    print(f"nofx trader {a.trader} ({trader_id}) -> Shadowbook {sb}, wallet {user}")

    seen, claimed, first = set(), set(), True
    while True:
        s, records = http("GET", f"{a.api}/decisions/latest?trader_id={trader_id}&limit=100", token=token)
        if s != 200:
            print(f"decisions: {s} {records}", file=sys.stderr)
            records = []
        new = [rec for rec in records or [] if rec.get("id") not in seen]
        if first and not a.backfill:
            seen.update(rec.get("id") for rec in new)
            new = []
        first = False
        if new:
            _, history = http("POST", sb + "/info", {"type": "historicalOrders", "user": user})
            orders = orders_by_oid(history if isinstance(history, list) else [])
            for rec in sorted(new, key=lambda r: (r.get("cycle_number") or 0, r.get("id") or 0)):
                for note in notes_for(rec, orders, claimed, user, a.trader):
                    s, out = http("POST", sb + "/shadowbook/annotate", note)
                    if s != 200:
                        print(f"annotate cycle {rec.get('cycle_number')}: {s} {out}", file=sys.stderr)
                    else:
                        linked = out.get("linkedOids") or out.get("linked_oids") or []
                        print(f"cycle {rec.get('cycle_number')}: {note['kind']} {out.get('id')} "
                              f"{note['text'][:60]!r} -> {linked or 'no order'}")
                seen.add(rec.get("id"))
        if a.once:
            return 0
        time.sleep(a.interval)


if __name__ == "__main__":
    sys.exit(main())
