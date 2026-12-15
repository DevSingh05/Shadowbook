#!/usr/bin/env python3
"""Turn one hour of the public "An Open Book" dataset into an `l4Book` capture.

The dataset (Albers, Cucuringu, Howison, Shestopaloff, Zenodo, doi:10.5281/zenodo.18184441,
CC BY 4.0) holds a Hyperliquid node's raw book diffs and order statuses for BTC, ETH and SOL in
December 2025. Book diffs carry no time, so each one is timed from its order's status records,
joined on `oid`: `new` from the `open` status, `remove` from the order's final status, `update`
from the diff before it (the file is in time order).

An `update` is not always a fill: most shrink an order without a trade, away from the best
price. Only an `update` whose order has a `filled` status in the same block is a partial fill;
those, like a node's own `l4Book` frames, get a `filled` order status, and the rest get none.

The book starts empty at the top of the hour, so orders placed before then are missing. The
capture therefore starts after a warm-up (`--start-min`): the book built up to then becomes the
snapshot. Near the touch nearly every order has turned over by then; `sb-calibrate evaluate-l4`
reports how many diffs still name an order the snapshot lacked.

Output: JSON lines `{"recv_ms": ..., "msg": <frame>}`, the format `shadowbook serve --replay`
reads, with the frames `hyperliquid-dex/order_book_server` sends for an `l4Book` subscription:
one `Snapshot`, then one `Updates` per block (here: per millisecond of block time).

    python3 tools/l4/convert_open_book.py --diffs ex0.gz --statuses btc_00.data.gz \\
        --coin BTC --start-min 40 --minutes 2 --out fixtures/l4/BTC.l4.jsonl
"""

import argparse
import datetime
import gzip
import json
import struct
import sys

# Order status record, SCHEMA.md section 1: 54 bytes, little endian.
RECORD = struct.Struct("<QIBBBIIQIiBBBBBBBII")
OPEN, FILLED = 1, 5
# Statuses that end an order's life on the book.
TERMINAL = {2, 4, 5, 7, 10, 11, 12, 13, 14, 16}
NAMES = {2: "canceled", 4: "canceled", 5: "filled", 7: "reduceOnlyCanceled",
         10: "scheduledCancel", 11: "siblingFilledCanceled", 12: "selfTradeCanceled",
         13: "marginCanceled", 14: "vaultWithdrawalCanceled", 16: "liquidatedCanceled"}


def load_statuses(path):
    """oid -> open time; oid -> (end time, status); (oid, time) of every fill status, in ms."""
    raw = gzip.open(path).read()
    opened, ended, filled_at = {}, {}, set()
    for r in RECORD.iter_unpack(raw):
        ts, status, oid = r[0] // 1_000_000, r[3], r[7]
        if status == OPEN:
            opened.setdefault(oid, ts)
        if status in TERMINAL:
            ended[oid] = (ts, status)
        if status == FILLED:
            filled_at.add((oid, ts))
    return opened, ended, filled_at


def kind(diff):
    raw = diff["raw_book_diff"]
    return raw if isinstance(raw, str) else next(iter(raw))


def iso(ms):
    return datetime.datetime.fromtimestamp(ms / 1000, datetime.UTC).strftime("%Y-%m-%dT%H:%M:%S.%f")


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--diffs", required=True, help="one hour of book diffs (exH.gz)")
    ap.add_argument("--statuses", required=True, help="the same hour's order statuses (coin_HH.data.gz)")
    ap.add_argument("--coin", required=True)
    ap.add_argument("--start-min", type=float, default=40, help="warm-up before the snapshot, minutes")
    ap.add_argument("--minutes", type=float, default=2, help="length of the capture after the snapshot")
    ap.add_argument("--out", required=True)
    a = ap.parse_args()

    opened, ended, filled_at = load_statuses(a.statuses)

    book = {}    # oid -> (side, px, sz, user)
    levels = {}  # (side, px) -> {oid: None}, insertion order = time priority
    hour = None
    last = 0
    start = end = None
    snapshot_done = False
    out = gzip.open(a.out, "wt") if a.out.endswith(".gz") else open(a.out, "w")
    block, block_time, height = [], None, 0
    stats = {"diffs": 0, "timed_by_neighbour": 0, "updates": 0, "frames": 0}

    def flush():
        nonlocal block, height
        if not block:
            return
        height += 1
        statuses = []
        for d in block:
            if kind(d) == "update" and (d["oid"], block_time) in filled_at:
                statuses.append({
                    "time": iso(block_time), "user": d["user"], "status": "filled",
                    "order": {"coin": d["coin"], "side": d["side"], "limitPx": d["px"],
                              "sz": d["raw_book_diff"]["update"]["newSz"], "oid": d["oid"],
                              "timestamp": opened.get(d["oid"], 0)},
                })
            if kind(d) == "remove":
                e = ended.get(d["oid"])
                statuses.append({
                    "time": iso(e[0] if e else block_time), "user": d["user"],
                    "status": NAMES.get(e[1], "canceled") if e else "canceled",
                    "order": {"coin": d["coin"], "side": d["side"], "limitPx": d["px"],
                              "sz": "0.0", "oid": d["oid"], "timestamp": opened.get(d["oid"], 0)},
                })
        msg = {"channel": "l4Book", "data": {"Updates": {
            "time": block_time, "height": height, "order_statuses": statuses, "book_diffs": block}}}
        out.write(json.dumps({"recv_ms": block_time + 1, "msg": msg}, separators=(",", ":")) + "\n")
        stats["frames"] += 1
        block = []

    def snapshot(t):
        sides = [[], []]
        for (side, px), oids in levels.items():
            sides[0 if side == "B" else 1].append((float(px), px, oids))
        sides[0].sort(key=lambda x: -x[0])
        sides[1].sort(key=lambda x: x[0])
        out_levels = [[], []]
        for i, lv in enumerate(sides):
            for _, px, oids in lv:
                for oid in oids:
                    side, _, sz, user = book[oid]
                    out_levels[i].append({"user": user, "coin": a.coin, "side": side, "limitPx": px,
                                          "sz": sz, "oid": oid, "timestamp": opened.get(oid, 0),
                                          "triggerCondition": "N/A", "isTrigger": False,
                                          "triggerPx": "0.0", "isPositionTpsl": False,
                                          "reduceOnly": False, "orderType": "Limit",
                                          "tif": None, "cloid": None})
        msg = {"channel": "l4Book", "data": {"Snapshot": {
            "coin": a.coin, "time": t, "height": 0, "levels": out_levels}}}
        out.write(json.dumps({"recv_ms": t + 1, "msg": msg}, separators=(",", ":")) + "\n")
        stats["frames"] += 1

    with gzip.open(a.diffs, "rt") as f:
        for line in f:
            d = json.loads(line)
            if d["coin"] != a.coin:
                continue
            k, oid = kind(d), d["oid"]
            if k == "new":
                t = opened.get(oid)
            elif k == "remove":
                t = ended.get(oid, (None,))[0]
            else:
                t = last
                stats["updates"] += 1
            if t is None:
                stats["timed_by_neighbour"] += 1
                t = last
            t = max(t, last)
            last = t
            if hour is None:
                # The first diffs can be timed just before the hour (orders opened then).
                hour = (t + 1_800_000) // 3_600_000 * 3_600_000
                start = hour + int(a.start_min * 60_000)
                end = start + int(a.minutes * 60_000)
            if t >= end:
                break
            if t >= start and not snapshot_done:
                snapshot(start)
                snapshot_done = True
            if snapshot_done:
                if block_time is not None and t != block_time:
                    flush()
                block_time = t
                block.append(d)
                stats["diffs"] += 1
            # Keep the book that the next snapshot (or the reader) needs.
            side, px = d["side"], d["px"]
            if k == "new":
                book[oid] = (side, px, d["raw_book_diff"]["new"]["sz"], d["user"])
                levels.setdefault((side, px), {})[oid] = None
            elif oid in book:
                s, p, _, u = book[oid]
                if k == "remove":
                    del book[oid]
                    lv = levels.get((s, p), {})
                    lv.pop(oid, None)
                    if not lv:
                        levels.pop((s, p), None)
                else:
                    book[oid] = (s, p, d["raw_book_diff"]["update"]["newSz"], u)
    flush()
    out.close()
    print(json.dumps({"coin": a.coin, "from_ms": start, "to_ms": end, "orders_at_end": None if not snapshot_done else
                      sum(len(v) for v in levels.values()), **stats}), file=sys.stderr)


if __name__ == "__main__":
    main()
