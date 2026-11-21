#!/usr/bin/env python3
"""Place an order with the official Hyperliquid Python SDK and annotate it for the Flight Recorder.

The bot writes down why it trades (POST /shadowbook/annotate), then places the order with a
client order id (cloid). The annotation names the same cloid, so the recording links the note
to that order. `shadowbook replay` and the telemetry view then show the reasoning next to the
fill.

Usage:
    python tools/annotate_order.py --base-url http://127.0.0.1:3001 [--coin BTC] [--size 0.001]

The server must be recording (the default for a live run with a data directory, or
`shadowbook serve --record <dir>`). The key is a throwaway paper key generated for the run
unless --key is given. The script refuses to run against a hyperliquid.xyz host.

Requires: pip install hyperliquid-python-sdk
"""

import argparse
import json
import secrets
import sys
import urllib.request
from urllib.parse import urlparse

from eth_account import Account
from hyperliquid.exchange import Exchange
from hyperliquid.info import Info
from hyperliquid.utils.types import Cloid


def annotate(base_url, note):
    """POST one annotation; returns the stored annotation (with its id)."""
    req = urllib.request.Request(
        base_url.rstrip("/") + "/shadowbook/annotate",
        data=json.dumps(note).encode(),
        headers={"Content-Type": "application/json"},
    )
    with urllib.request.urlopen(req, timeout=10) as r:
        return json.load(r)


def main():
    p = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    p.add_argument("--base-url", default="http://127.0.0.1:3001")
    p.add_argument("--coin", default="BTC")
    p.add_argument("--size", type=float, default=0.001)
    p.add_argument("--key", help="paper private key (default: a fresh random one)")
    args = p.parse_args()

    host = urlparse(args.base_url).hostname or ""
    if host.endswith("hyperliquid.xyz"):
        sys.exit("refusing to sign for a hyperliquid.xyz host: point --base-url at Shadowbook")

    wallet = Account.from_key(args.key or "0x" + secrets.token_hex(32))
    info = Info(args.base_url, skip_ws=True)
    exchange = Exchange(wallet, args.base_url)

    mid = float(info.all_mids()[args.coin])
    px = float(f"{mid * 0.95:.5g}")  # a resting bid 5% below the market
    cloid = Cloid.from_str("0x" + secrets.token_hex(16))

    # 1. What the bot saw and decided, tied to the order by its cloid.
    note = annotate(args.base_url, {
        "user": wallet.address,
        "kind": "decision",
        "text": f"bid {args.size} {args.coin} at {px}: mid {mid}, expecting a dip",
        "data": {"mid": mid, "px": px, "model": "example"},
        "tags": ["example"],
        "cloid": cloid.to_raw(),
        "decisionId": "example-1",
    })
    print("annotation", note["id"], "at", note["time_ms"])

    # 2. The order, with the same cloid.
    result = exchange.order(args.coin, True, args.size, px, {"limit": {"tif": "Gtc"}}, cloid=cloid)
    print("order", json.dumps(result))

    # 3. Tidy up: cancel it again.
    print("cancel", json.dumps(exchange.cancel_by_cloid(args.coin, cloid)))


if __name__ == "__main__":
    main()
