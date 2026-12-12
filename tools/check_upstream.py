"""Public data checks for scheduled CI. No wallet, exchange actions or local persistence."""
import argparse
import json
from pathlib import Path
import signal
import subprocess
import time
from urllib.request import Request, urlopen


def request(url, body=None):
    data = None if body is None else json.dumps(body).encode()
    req = Request(url, data=data, headers={"Content-Type": "application/json"})
    with urlopen(req, timeout=15) as response:
        return json.load(response)


def shapes(value, path="$"):
    """Union array element shapes. Ignore array lengths and changing values."""
    yield path, type(value).__name__
    if isinstance(value, dict):
        for key, item in value.items():
            yield from shapes(item, path + "." + key)
    elif isinstance(value, list):
        for item in value:
            yield from shapes(item, path + "[]")


def drift():
    root = Path(__file__).resolve().parents[1] / "fixtures/info"
    changed = False
    for name in ("l2Book", "meta", "spotMeta"):
        body = json.loads((root / f"{name}.request.json").read_text())
        recorded = json.loads((root / f"{name}.response.json").read_text())
        live = request("https://api.hyperliquid.xyz/info", body)
        old, new = set(shapes(recorded)), set(shapes(live))
        print(name, "missing", sorted(old - new), "added", sorted(new - old))
        changed |= old != new
    if changed:
        raise SystemExit("Review the shape changes above against fixtures/info")


def smoke(binary, seconds):
    addr = "127.0.0.1:37394"
    url = "http://" + addr
    server = subprocess.Popen([binary, "serve", "--listen", addr, "--no-persist", "--no-record"])
    try:
        for _ in range(100):
            if server.poll() is not None:
                raise RuntimeError("server exited during startup")
            try:
                request(url + "/shadowbook/health")
                break
            except OSError:
                time.sleep(0.2)
        else:
            raise TimeoutError("server did not start")
        body = {"type": "l2Book", "coin": "BTC"}
        # HTTP binds before metadata is ready. During startup /info may
        # proxy REST, so only begin measuring once the actual stream is fresh.
        for _ in range(30):
            first = request(url + "/info", body)
            feed = request(url + "/shadowbook/health")["feed"]
            if feed["connected"] and any(c["coin"] == "BTC" and c["fresh"] for c in feed["coins"]):
                break
            time.sleep(1)
        else:
            raise RuntimeError(f"no initial book sync: {feed}")
        if not all(first["levels"]):
            raise RuntimeError("missing initial depth")
        end = time.monotonic() + seconds
        while time.monotonic() < end:
            time.sleep(min(5, max(0, end - time.monotonic())))
            feed = request(url + "/shadowbook/health")["feed"]
            fresh = any(c["coin"] == "BTC" and c["fresh"] for c in feed["coins"])
            if not (feed["connected"] and fresh and feed["gaps"] == 0):
                raise RuntimeError(feed)
        last = request(url + "/info", body)
        if last["time"] <= first["time"] or not all(last["levels"]):
            raise RuntimeError("book stopped advancing")
        print("BTC book advanced without gaps", first["time"], last["time"])
    finally:
        if server.poll() is None:
            server.send_signal(signal.SIGINT)
            server.wait(timeout=20)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("check", choices=["smoke", "drift"])
    parser.add_argument("--binary", default="target/debug/shadowbook")
    parser.add_argument("--seconds", type=int, default=180)
    args = parser.parse_args()
    if args.check == "drift":
        drift()
    else:
        smoke(args.binary, args.seconds)
