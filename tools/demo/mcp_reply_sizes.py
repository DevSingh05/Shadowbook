"""Measures how big each MCP tool's typical reply is, in bytes (a proxy for tokens: JSON runs
about 3 to 4 bytes a token), offline on the bundled BTC recording.

    python3 tools/demo/mcp_reply_sizes.py              # table, largest first
    python3 tools/demo/mcp_reply_sizes.py --json out   # also write {tool: bytes}

Every tool is called once with the arguments an agent would typically use, after a short
session (fills, a resting order, a note), so the replies are not empty.
"""

from __future__ import annotations

import argparse
import json
from pathlib import Path

from mcp_client import DEFAULT_BIN, Mcp, Server


def session(m: Mcp, mid: float) -> list[tuple[str, dict]]:
    """Each tool once, in an order where every call has something to act on."""
    below = str(int(mid * 0.97))
    return [
        ("get_server_time", {}),
        ("get_risk_limits", {}),
        ("get_market", {"coin": "BTC"}),
        ("get_book_summary", {"coin": "BTC"}),
        ("estimate_fill", {"coin": "BTC", "side": "buy", "size": "0.01"}),
        ("preview_order", {"coin": "BTC", "side": "buy", "size": "0.01"}),
        ("get_recent_trades", {"coin": "BTC"}),
        ("get_candles", {"coin": "BTC"}),
        ("get_indicators", {"coin": "BTC", "interval": "1m"}),
        ("get_funding_history", {"coin": "BTC"}),
        ("list_markets", {}),
        ("list_outcomes", {}),
        ("get_order_flow", {"coin": "BTC"}),
        ("set_leverage", {"coin": "BTC", "leverage": 5, "cross": False}),
        ("session_annotate", {"text": "momentum long, stop under the range low"}),
        ("place_order", {"coin": "BTC", "side": "buy", "size": "0.01", "stop_loss": str(int(mid * 0.98))}),
        ("place_order", {"coin": "BTC", "side": "buy", "size": "0.002", "price": below}),
        ("place_orders", {"orders": [{"coin": "BTC", "side": "buy", "size": "0.001", "price": below},
                                     {"coin": "BTC", "side": "sell", "size": "0.001", "price": str(int(mid * 1.03))}]}),
        ("get_open_orders", {}),
        ("paper_queue_position", {}),
        ("get_order_status", {"oid": 3}),
        ("cancel_order", {"coin": "BTC", "oid": 3}),
        ("modify_order", {"oid": 4, "price": str(int(mid * 0.96))}),
        ("set_position_tpsl", {"coin": "BTC", "take_profit": str(int(mid * 1.05))}),
        ("place_trailing_stop", {"coin": "BTC", "percent": 2}),
        ("update_isolated_margin", {"coin": "BTC", "amount": 10}),
        ("get_account", {}),
        ("get_user_fills", {}),
        ("get_journal", {}),
        ("get_order_history", {}),
        ("get_performance", {}),
        ("get_portfolio_history", {}),
        ("get_my_funding", {}),
        ("get_rate_limit", {}),
        ("challenge_status", {}),
        ("leaderboard", {}),
        ("wait_for", {"coin": "BTC", "price": str(int(mid * 2)), "timeout_secs": 1}),
        ("close_position", {"coin": "BTC", "fraction": 0.5}),
        ("place_twap", {"coin": "BTC", "side": "buy", "size": "0.01", "minutes": 5}),
        ("cancel_twap", {"coin": "BTC", "twap_id": 0}),
        ("schedule_cancel", {"seconds": 60}),
        ("cancel_all", {}),
        ("transfer_usdc", {"amount": 10, "to": "spot"}),
        ("create_sub_account", {"name": "scalper"}),
        ("sub_account_transfer", {"sub_account": "scalper", "amount": 100, "to": "sub"}),
        ("list_sub_accounts", {}),
        ("use_account", {"account": "scalper"}),
        ("use_account", {"account": "master"}),
        ("create_vault", {"name": "trend", "description": "Follows the BTC trend", "initial_usd": 100}),
        ("list_vaults", {}),
        ("get_vault", {"vault": "trend"}),
        ("vault_transfer", {"vault": "trend", "direction": "deposit", "amount": 10}),
        ("paper_fund_account", {"amount": 1000}),
        ("close_all", {"confirm": True}),
        ("halt_trading", {}),
        ("paper_reset_account", {"confirm": True}),
    ]


def measure(binary: Path) -> dict[str, dict]:
    with Server(binary) as server:
        m = Mcp(binary, server.url)
        try:
            mid = float(m.call("get_market", {"coin": "BTC"})[0]["markPx"])
            out: dict[str, dict] = {}
            for name, args in session(m, mid):
                value, err = m.call(name, args)
                if name not in out:  # the first call of a tool is its typical one
                    out[name] = {"bytes": m.last_bytes, "error": err, "reply": value}
            return out
        finally:
            m.close()


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--bin", default=str(DEFAULT_BIN))
    ap.add_argument("--json", help="write {tool: bytes} here")
    ap.add_argument("--show", nargs="*", default=[], help="print these tools' replies")
    args = ap.parse_args()
    sizes = measure(Path(args.bin))
    total = 0
    for name, r in sorted(sizes.items(), key=lambda kv: -kv[1]["bytes"]):
        total += r["bytes"]
        note = f"  ERROR {str(r['reply'])[:80]}" if r["error"] else ""
        print(f"{r['bytes']:>7}  {name}{note}")
    print(f"{total:>7}  total over {len(sizes)} tools")
    for name in args.show:
        print(f"\n{name}:\n{json.dumps(sizes[name]['reply'])}")
    if args.json:
        Path(args.json).write_text(json.dumps({k: v["bytes"] for k, v in sorted(sizes.items())}, indent=1) + "\n")


if __name__ == "__main__":
    main()
