"""Prints the README's MCP transcript: the tool calls an agent makes for
"buy $100 of ETH with a 2% stop", against a running Shadowbook, with the real replies.

    shadowbook serve --replay fixtures/ws/ETH.all.jsonl --listen 127.0.0.1:3004 --no-persist --no-record &
    python3 tools/demo/mcp_transcript.py --url http://127.0.0.1:3004
"""

import argparse
import json
import subprocess
import tempfile
from decimal import Decimal
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--url", default="http://127.0.0.1:3004")
    ap.add_argument("--bin", default=str(ROOT / "target/release/shadowbook"))
    args = ap.parse_args()
    key = Path(tempfile.mkdtemp()) / "key"  # a fresh paper account
    mcp = subprocess.Popen(
        [args.bin, "mcp", "--url", args.url, "--key-file", str(key)],
        stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True,
    )
    n = 0

    def rpc(method, params):
        nonlocal n
        n += 1
        mcp.stdin.write(json.dumps({"jsonrpc": "2.0", "id": n, "method": method, "params": params}) + "\n")
        mcp.stdin.flush()
        return json.loads(mcp.stdout.readline())["result"]

    def call(name, arguments, keep=None):
        text = rpc("tools/call", {"name": name, "arguments": arguments})["content"][0]["text"]
        reply = json.loads(text)
        shown = keep(reply) if keep else reply
        print(f"→ {name} {json.dumps(arguments)}")
        print(f"← {json.dumps(shown)}\n")
        return reply

    rpc("initialize", {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "transcript", "version": "0"}})
    print('> buy $100 of ETH with a 2% stop\n')
    market = call("get_market", {"coin": "ETH"}, keep=lambda r: {
        "coin": r["coin"], "markPx": r["markPx"], "bestBid": r["bids"][0]["px"], "bestAsk": r["asks"][0]["px"],
        "szDecimals": r["szDecimals"], "...": "funding, open interest, 5 levels a side"})
    # 2% under the price a market buy pays now; ETH prices take 5 significant figures.
    stop = (Decimal(market["asks"][0]["px"]) * Decimal("0.98")).quantize(Decimal("0.1"))
    call("place_order", {"coin": "ETH", "side": "buy", "size_usd": 100, "stop_loss": str(stop)})
    call("get_open_orders", {})
    mcp.stdin.close()
    mcp.wait()


if __name__ == "__main__":
    main()
