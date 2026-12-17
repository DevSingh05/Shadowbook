"""Record raw Hyperliquid websocket frames with local receive timestamps.

Superseded for recording market data to replay: use `shadowbook record` (hourly compressed
files with an index, reconnects, gap markers, retention; docs/quickstart/recording.md).
This script stays for what it alone does: capturing the raw frames of one connection, the
format of fixtures/ws/*.jsonl that the spec measurements and the feed's replay tests read.

usage: record.py <outdir> <seconds> <coin>[=subtypes] ...
Each line: {"recv_ms": <float ms since epoch>, "msg": <frame as sent by server>}
The frame text is embedded verbatim (not re-serialized) when it is JSON.
"""
import asyncio, json, sys, time
import websockets

URL = "wss://api.hyperliquid.xyz/ws"
UA = "research-client/1.0"

async def rec(outdir, coin, secs, mode):
    fname = coin.replace(":", "_") + ("" if mode == "std" else "." + mode) + ".jsonl"
    path = f"{outdir}/{fname}"
    if mode == "std":
        subs = [{"type": "l2Book", "coin": coin}, {"type": "trades", "coin": coin}, {"type": "bbo", "coin": coin}]
    elif mode == "all":
        subs = [{"type": "l2Book", "coin": coin}, {"type": "l2Book", "coin": coin, "fast": True}, {"type": "l2", "c": coin},
                {"type": "trades", "coin": coin}, {"type": "bbo", "coin": coin}]
    elif mode == "l2diff":
        subs = [{"type": "l2", "c": coin}, {"type": "trades", "coin": coin}]
    n = 0
    async with websockets.connect(URL, user_agent_header=UA, max_size=None, ping_interval=None) as ws:
        with open(path, "w") as f:
            for s in subs:
                await ws.send(json.dumps({"method": "subscribe", "subscription": s}))
            end = time.time() + secs
            last_ping = time.time()
            while True:
                now = time.time()
                if now >= end:
                    break
                if now - last_ping > 50:
                    await ws.send('{"method":"ping"}')
                    last_ping = now
                try:
                    raw = await asyncio.wait_for(ws.recv(), timeout=min(1.0, end - now))
                except asyncio.TimeoutError:
                    continue
                t = time.time() * 1000
                if isinstance(raw, bytes):
                    raw = raw.decode()
                try:
                    json.loads(raw)
                    body = raw
                except Exception:
                    body = json.dumps(raw)
                f.write('{"recv_ms":%.3f,"msg":%s}\n' % (t, body))
                n += 1
    print(coin, mode, n, "frames ->", path, flush=True)

async def main():
    outdir, secs = sys.argv[1], float(sys.argv[2])
    tasks = []
    for a in sys.argv[3:]:
        coin, _, mode = a.partition("=")
        tasks.append(rec(outdir, coin, secs, mode or "std"))
    await asyncio.gather(*tasks)

asyncio.run(main())
