"""measure.py <fixtures/ws dir> : market-data measurements from the raw recordings.
Read-only; prints plain text tables used in docs/spec/market-data-measurements.md."""
import json, sys, collections, bisect, base64, zlib, glob, os
from decimal import Decimal as D

DIR = sys.argv[1].rstrip("/") + "/"


def q(xs, p):
    xs = sorted(xs)
    return xs[min(len(xs) - 1, int(p * len(xs)))]


def summ(xs):
    if not xs:
        return "n=0"
    return "n=%d min=%.0f p10=%.0f p50=%.0f p90=%.0f p99=%.0f max=%.0f" % (
        len(xs), min(xs), q(xs, .1), q(xs, .5), q(xs, .9), q(xs, .99), max(xs))


def dec(d):
    if "u" in d:
        return d["u"]
    return json.loads(zlib.decompress(base64.b64decode(d["c"]), wbits=-15))


def analyse(f):
    rows = [json.loads(l) for l in open(DIR + f)]
    print("\n==========", f, "frames", len(rows), "dur_s %.1f" % ((rows[-1]["recv_ms"] - rows[0]["recv_ms"]) / 1000))
    slow, fast, l2, bbo, trf = [], [], [], [], []
    for o in rows:
        m = o["msg"]; ch = m["channel"]; d = m.get("data")
        if ch == "l2Book":
            (fast if d.get("fast") else slow).append(o)
        elif ch == "l2": l2.append(o)
        elif ch == "bbo": bbo.append(o)
        elif ch == "trades": trf.append(o)
    # ---- cadence, lag, levels
    for name, xs in (("l2Book default", slow), ("l2Book fast", fast), ("bbo", bbo)):
        if not xs: continue
        print(" [%s] frames=%d" % (name, len(xs)))
        print("   exch-time gap ms:", summ([b["msg"]["data"]["time"] - a["msg"]["data"]["time"] for a, b in zip(xs, xs[1:])]))
        print("   lag ms (recv - time):", summ([a["recv_ms"] - a["msg"]["data"]["time"] for a in xs[1:]]))
        if name != "bbo":
            print("   levels (bids,asks):", collections.Counter((len(a["msg"]["data"]["levels"][0]), len(a["msg"]["data"]["levels"][1])) for a in xs).most_common(3))
            print("   frame bytes:", summ([len(json.dumps(o["msg"], separators=(",", ":"))) for o in xs]))
    # ---- l2 diff reconstruction
    books = {}; ncount = {}
    if l2:
        snap = l2[0]["msg"]["data"]["s"]
        book = [[(l["px"], l["sz"]) for l in side] for side in snap["levels"]]
        books[snap["time"]] = [list(book[0]), list(book[1])]
        kinds = collections.Counter(); nchg = []; nrm = []; lags = []; times = [snap["time"]]
        for o in l2[1:]:
            d = o["msg"]["data"]; kinds["u" if "u" in d else "c"] += 1
            u = dec(d)
            nchg.append(len(u["l"][0]) + len(u["l"][1])); nrm.append(len(u["r"][0]) + len(u["r"][1]))
            for s in (0, 1):
                rm = set(u["r"][s]); dd = dict(x for i, x in enumerate(book[s]) if i not in rm)
                for lv in u["l"][s]: dd[lv["p"]] = lv["s"]
                book[s] = sorted(dd.items(), key=lambda x: D(x[0]), reverse=(s == 0))
            books[u["t"]] = [list(book[0]), list(book[1])]; times.append(u["t"]); lags.append(o["recv_ms"] - u["t"])
        print(" [l2 diff] frames=%d kinds=%s" % (len(l2), dict(kinds)))
        print("   exch-time gap ms:", summ([b - a for a, b in zip(times, times[1:])]))
        print("   lag ms:", summ(lags))
        print("   changed levels/diff:", summ(nchg), "| removed idx/diff:", summ(nrm))
        print("   reconstructed level counts:", collections.Counter((len(b[0]), len(b[1])) for b in books.values()).most_common(3))
        print("   frame bytes:", summ([len(json.dumps(o["msg"], separators=(",", ":"))) for o in l2[1:]]))
        zero_sz = sum(1 for o in l2[1:] for s in dec(o["msg"]["data"])["l"] for lv in s if D(lv["s"]) == 0)
        print("   zero-size level updates in l:", zero_sz)
        for name, xs in (("fast", fast), ("default", slow)):
            same = match = 0
            for o in xs:
                d = o["msg"]["data"]
                if d["time"] in books:
                    same += 1; b = books[d["time"]]
                    a = [[(l["px"], l["sz"]) for l in side] for side in d["levels"]]
                    if a[0] == b[0][:len(a[0])] and a[1] == b[1][:len(a[1])]: match += 1
            print("   vs l2Book %s: frames at an l2 time=%d/%d, px/sz identical=%d" % (name, same, len(xs), match))
    # ---- block clock: every distinct exchange timestamp seen on any channel
    alltimes = set(o["msg"]["data"]["time"] for o in bbo) | set(books)
    for o in trf[1:]:
        alltimes |= {t["time"] for t in o["msg"]["data"]}
    at = sorted(alltimes)
    print(" [block clock] distinct exchange timestamps=%d; gap ms: %s" % (len(at), summ([b - a for a, b in zip(at, at[1:])])))
    if books:
        bt = sorted(o["msg"]["data"]["time"] for o in bbo)
        l2t = sorted(books)
        per = [bisect.bisect_right(bt, b) - bisect.bisect_right(bt, a) for a, b in zip(l2t, l2t[1:])]
        print("   bbo frames between consecutive l2 frames:", summ(per), " l2 times that are also a bbo time: %d/%d" % (len(set(bt) & set(l2t)), len(l2t)))
    # ---- trades
    snapn = len(trf[0]["msg"]["data"]) if trf else 0
    snap_keys = {(t["time"], t["tid"]) for t in trf[0]["msg"]["data"]} if trf else set()
    trades = []; ftimes = []
    for o in trf[1:]:
        ftimes.append({t["time"] for t in o["msg"]["data"]})
        for t in o["msg"]["data"]: trades.append((o["recv_ms"], t))
    if not trades: return
    print(" [trades] snapshot trades=%d (span %.0f s); stream frames=%d trades=%d; dup of snapshot=%d" % (
        snapn, (trf[0]["msg"]["data"][-1]["time"] - trf[0]["msg"]["data"][0]["time"]) / 1000 if snapn else 0,
        len(trf) - 1, len(trades), sum(1 for _, t in trades if (t["time"], t["tid"]) in snap_keys)))
    print("   lag ms (recv - time):", summ([r - t["time"] for r, t in trades]))
    print("   frames with >1 distinct time: %d; consecutive frames sharing a time: %d; trades/frame: %s" % (
        sum(1 for x in ftimes if len(x) > 1), sum(1 for a, b in zip(ftimes, ftimes[1:]) if a & b),
        summ([len(o["msg"]["data"]) for o in trf[1:]])))
    tids = [t["tid"] for _, t in trades]
    print("   tid unique: %s; max bits: %d; time non-decreasing in stream: %s" % (
        len(set(tids)) == len(tids), max(tids).bit_length(), all(a[1]["time"] <= b[1]["time"] for a, b in zip(trades, trades[1:]))))
    zero = [t for _, t in trades if set(t["hash"][2:]) == {"0"}]
    print("   zero-hash trades: %d/%d" % (len(zero), len(trades)))
    byhash = collections.defaultdict(list)
    for _, t in trades:
        if set(t["hash"][2:]) != {"0"}: byhash[t["hash"]].append(t)
    print("   trades per non-zero hash:", sorted(collections.Counter(len(v) for v in byhash.values()).items())[:8])
    multi = one_taker = one_side = one_time = one_maker_each = 0
    for h, v in byhash.items():
        if len(v) > 1:
            multi += 1
            tk = {(t["users"][0] if t["side"] == "B" else t["users"][1]) for t in v}
            one_taker += len(tk) == 1; one_side += len({t["side"] for t in v}) == 1; one_time += len({t["time"] for t in v}) == 1
    print("   multi-trade hashes=%d: single taker(side rule)=%d single side=%d single time=%d" % (multi, one_taker, one_side, one_time))
    mk = collections.Counter(); tk = collections.Counter()
    for _, t in trades:
        b, s = t["users"]; mk[s if t["side"] == "B" else b] += 1; tk[b if t["side"] == "B" else s] += 1
    print("   distinct makers=%d takers=%d; top-1 maker share=%.2f top-5=%.2f; self-trades=%d" % (
        len(mk), len(tk), mk.most_common(1)[0][1] / len(trades), sum(c for _, c in mk.most_common(5)) / len(trades),
        sum(1 for _, t in trades if t["users"][0] == t["users"][1])))
    # price ordering inside a (time, side) block: taker walks the book away from mid
    mono = tot = 0
    blk = collections.defaultdict(list)
    for _, t in trades: blk[(t["time"], t["hash"], t["side"])].append(D(t["px"]))
    for (T, h, side), pxs in blk.items():
        if len(pxs) > 1:
            tot += 1
            mono += all((a <= b) if side == "B" else (a >= b) for a, b in zip(pxs, pxs[1:]))
    print("   multi-fill (time,hash,side) groups=%d; prices monotone away from mid=%d" % (tot, mono))
    # ---- (A) bbo-based per-block reconciliation, with order-count check
    bb = [o["msg"]["data"] for o in bbo]; bbt = [d["time"] for d in bb]
    groups = collections.defaultdict(lambda: [D(0), 0, set()])
    for _, t in trades:
        g = groups[(t["time"], t["side"], t["px"])]
        g[0] += D(t["sz"]); g[1] += 1; g[2].add(t["users"][1] if t["side"] == "B" else t["users"][0])
    res = collections.Counter(); vol = collections.Counter(); ncheck = collections.Counter()
    for (T, side, px), (sz, k, makers) in sorted(groups.items()):
        i = bisect.bisect_left(bbt, T)
        if i == 0: continue
        prev = bb[i - 1]; cur = bb[i] if i < len(bb) and bbt[i] == T else None
        rs = 1 if side == "B" else 0
        pl = prev["bbo"][rs]
        if cur is None: key = "no bbo frame at the trade's block time"
        elif pl is None or pl["px"] != px: key = "trade px was not the previous best px (walked deeper / book moved)"
        else:
            cl = cur["bbo"][rs]; exp = D(pl["sz"]) - sz
            if cl is not None and cl["px"] == px:
                c = D(cl["sz"])
                key = "same best px: after == before - traded (exact)" if c == exp else (
                    "same best px: after > expected (adds in same block)" if c > exp else "same best px: after < expected (cancels in same block)")
                if c == exp:
                    dn = pl["n"] - cl["n"]
                    ncheck["dn==fills" if dn == k else "dn==fills-1" if dn == k - 1 else "other(dn=%d,fills=%d)" % (dn, k) if False else "other"] += 1
            else:
                key = "level gone: traded >= displayed" if exp <= 0 else "level gone: traded < displayed (rest cancelled or moved)"
        res[key] += 1; vol[key] += sz
    tot = sum(res.values()); tv = sum(vol.values())
    print(" (A) bbo-based reconciliation per (block time, side, px) group: groups=%d" % tot)
    for k, v in res.most_common(): print("     %5d %6.1f%%  vol %5.1f%%  %s" % (v, 100 * v / tot, float(100 * vol[k] / tv), k))
    print("     order-count check on exact groups (n_before - n_after vs number of fills):", dict(ncheck))
    # ---- (B) l2 window reconciliation
    if books:
        tl = sorted(books); res = collections.Counter(); vol = collections.Counter(); ranks = collections.Counter()
        win = collections.defaultdict(lambda: collections.defaultdict(lambda: D(0)))
        for _, t in trades:
            j = bisect.bisect_left(tl, t["time"])
            if j == 0 or j >= len(tl): continue
            win[j][(t["side"], t["px"])] += D(t["sz"])
        for j, g in win.items():
            pb = books[tl[j - 1]]; cb = books[tl[j]]
            for (side, px), sz in g.items():
                rs = 1 if side == "B" else 0
                pd = dict(pb[rs]); cd = dict(cb[rs])
                if px not in pd: key = "px absent from previous frame (level created inside window)"
                else:
                    ranks[[p for p, _ in pb[rs]].index(px)] += 1
                    before = D(pd[px]); after = D(cd.get(px, "0"))
                    key = ("exact: decrease == traded" if before - after == sz else "decrease > traded (cancels too)" if before - after > sz
                           else "0 <= decrease < traded (adds too)" if after <= before else "size increased despite trades")
                res[key] += 1; vol[key] += sz
        tot = sum(res.values()); tv = sum(vol.values())
        print(" (B) l2-diff reconciliation per (~0.5 s window, side, px) group: groups=%d" % tot)
        for k, v in res.most_common(): print("     %5d %6.1f%%  vol %5.1f%%  %s" % (v, 100 * v / tot, float(100 * vol[k] / tv), k))
        print("     rank of traded level in previous frame:", sorted(ranks.items())[:8])
        # ---- (C) how much of the level-size change is explained by trades at all
        tr_at = collections.defaultdict(lambda: D(0))
        for _, t in trades:
            j = bisect.bisect_left(tl, t["time"])
            if 0 < j < len(tl): tr_at[(j, 1 if t["side"] == "B" else 0, t["px"])] += D(t["sz"])
        dec_tot = dec_tr = D(0); dec_events = dec_with_trade = 0; top_dec = top_tr = D(0)
        for j in range(1, len(tl)):
            for s in (0, 1):
                pd = dict(books[tl[j - 1]][s]); cd = dict(books[tl[j]][s])
                pxs = [p for p, _ in books[tl[j - 1]][s]]
                # only prices inside both frames' visible range are comparable
                if not books[tl[j]][s] or not pxs: continue
                lo = min(D(pxs[-1]), D(books[tl[j]][s][-1][0])) if s == 1 else None
                edge_prev = D(pxs[-1]); edge_cur = D(books[tl[j]][s][-1][0])
                for rank, p in enumerate(pxs):
                    inside = (D(p) <= min(edge_prev, edge_cur)) if s == 1 else (D(p) >= max(edge_prev, edge_cur))
                    if not inside: continue
                    d_ = D(pd[p]) - D(cd.get(p, "0"))
                    if d_ > 0:
                        tr = min(d_, tr_at.get((j, s, p), D(0)))
                        dec_tot += d_; dec_tr += tr; dec_events += 1; dec_with_trade += tr > 0
                        if rank == 0: top_dec += d_; top_tr += tr
        if dec_tot:
            print(" (C) size decreases between consecutive l2 frames (visible range): events=%d with any trade=%d (%.1f%%); volume explained by trades=%.1f%%; at best level only=%.1f%%" % (
                dec_events, dec_with_trade, 100 * dec_with_trade / dec_events, float(100 * dec_tr / dec_tot), float(100 * top_tr / top_dec) if top_dec else 0))


for f in sorted(os.path.basename(p) for p in glob.glob(DIR + "*.jsonl")):
    analyse(f)
