"""Scripted agent scenarios over MCP: a regression check that runs offline.

Each scenario is what an LLM agent would do for one request, sent as MCP tool calls to
`shadowbook mcp`, against a server replaying the bundled BTC recording: over stdio and over
Streamable HTTP (`shadowbook mcp --http`), each in both protocol eras (the 2025-11-25 handshake
and stateless 2026-07-28). Every scenario gets a fresh paper account and checks the account
afterwards, not only that calls succeeded.

    cargo build --release -p shadowbook
    python3 tools/demo/agent_eval.py                     # all scenarios, both transports, both protocols
    python3 tools/demo/agent_eval.py --transport http    # one transport
    python3 tools/demo/agent_eval.py --protocol 2026-07-28
    python3 tools/demo/agent_eval.py flip risk           # some
    python3 tools/demo/agent_eval.py --list

Exits 1 when a scenario fails. Standard library only.
"""

from __future__ import annotations

import argparse
import sys
import time
import traceback
from decimal import Decimal
from pathlib import Path

from mcp_client import DEFAULT_BIN, HANDSHAKE, STATELESS, Endpoint, Server, connect

# Set by main: "stdio" or "http", and the protocol revision.
TRANSPORT = "stdio"
PROTOCOL = HANDSHAKE


class Failed(AssertionError):
    pass


def check(cond: bool, what: str) -> None:
    if not cond:
        raise Failed(what)


class Agent:
    """One agent session: tool calls that must succeed, and the bytes its replies cost."""

    def __init__(self, binary: Path, url: str, flags: list[str] | None = None,
                 endpoint: Endpoint | None = None, client: str | None = None, protocol: str | None = None):
        self.mcp = connect(TRANSPORT, binary, url, flags, protocol or PROTOCOL, endpoint, client)
        self.calls = 0
        self.bytes = 0

    def try_(self, tool: str, /, **args) -> tuple[object, bool]:
        value, err = self.mcp.call(tool, args)
        self.calls += 1
        self.bytes += self.mcp.last_bytes
        return value, err

    def __call__(self, tool: str, /, **args) -> dict:
        value, err = self.try_(tool, **args)
        check(not err, f"{tool} {args} failed: {value}")
        check(isinstance(value, dict) and value.get("paper") is True, f"{tool}: not marked paper")
        return value

    def position(self, coin: str = "BTC") -> Decimal:
        for p in self("get_account").get("positions", []):
            if p["coin"] == coin:
                return Decimal(p["szi"])
        return Decimal(0)

    def mid(self, coin: str = "BTC") -> Decimal:
        m = self("get_market", coin=coin)
        return (Decimal(m["bids"][0][0]) + Decimal(m["asks"][0][0])) / 2

    def close(self) -> None:
        self.mcp.close()


def open_long(a: Agent) -> None:
    """'Buy $300 of BTC.' The fill is pushed to a subscriber of shadowbook://fills."""
    a.mcp.subscribe("shadowbook://fills")
    a.mcp.wait_notifications(0.5)
    r = a("place_order", coin="BTC", side="buy", size_usd=300)
    status = r["response"]["response"]["data"]["statuses"][0]
    check("filled" in status, f"market buy did not fill: {r}")
    size = Decimal(status["filled"]["totalSz"])
    check(Decimal("0.004") <= size <= Decimal("0.0051"), f"size for $300: {size}")
    check(a.position() == size, f"position {a.position()} != fill {size}")
    pushed = a.mcp.wait_notifications(0.7)
    check("shadowbook://fills" in pushed, f"no fills notification: {pushed}")
    fills = a("get_user_fills")
    check(fills["fills"][0]["dir"] == "Open Long", f"fill: {fills}")


def bracket(a: Agent) -> None:
    """'Long 0.01 BTC with a 2% stop and a 4% target.' Both legs rest, reduce-only, sized."""
    mid = a.mid()
    sl, tp = (mid * Decimal("0.98")).quantize(Decimal(1)), (mid * Decimal("1.04")).quantize(Decimal(1))
    a("place_order", coin="BTC", side="buy", size="0.01", stop_loss=str(sl), take_profit=str(tp))
    check(a.position() == Decimal("0.01"), "entry did not fill")
    orders = a("get_open_orders")["orders"]
    legs = {o["type"]: o for o in orders}
    check(set(legs) == {"Stop Market", "Take Profit Market"}, f"legs: {orders}")
    for o in orders:
        check(o["side"] == "sell" and o.get("reduceOnly") is True, f"leg not a reduce-only sell: {o}")
        check(Decimal(o["sz"]) == Decimal("0.01"), f"leg size: {o}")
    check(Decimal(legs["Stop Market"]["triggerPx"]) == sl, f"stop: {legs}")
    check(Decimal(legs["Take Profit Market"]["triggerPx"]) == tp, f"target: {legs}")
    # Closing the position by hand leaves no orphan legs behind.
    a("close_all", confirm=True)
    check(a.position() == 0, "close_all left a position")
    check(a("get_open_orders")["orders"] == [], "close_all left orders")


def partial_close(a: Agent) -> None:
    """'Take half off.' Half the size closes and realizes PnL; half stays."""
    a("place_order", coin="BTC", side="buy", size="0.01")
    r = a("close_position", coin="BTC", fraction=0.5)
    check(a.position() == Decimal("0.005"), f"after half close: {a.position()} ({r})")
    fills = a("get_user_fills")["fills"]
    check(fills[0]["dir"] == "Close Long" and Decimal(fills[0]["sz"]) == Decimal("0.005"), f"fills: {fills}")
    journal = a("get_journal")
    check(journal["summary"]["trades"] == 2, f"journal: {journal}")


def flip(a: Agent) -> None:
    """'Flip short.' One sell of twice the long goes from +0.01 to -0.01."""
    a("place_order", coin="BTC", side="buy", size="0.01")
    a("place_order", coin="BTC", side="sell", size="0.02")
    check(a.position() == Decimal("-0.01"), f"after the flip: {a.position()}")
    dirs = [f["dir"] for f in a("get_user_fills")["fills"]]
    check(dirs[0] == "Long > Short", f"fill directions: {dirs}")


def risk(binary: Path, url: str) -> tuple[int, int]:
    """'Buy 0.01 BTC' under a $100 order cap: refused with what would fit; the agent retries
    with that and it fills. A halt then blocks new risk but still lets the position close."""
    a = Agent(binary, url, ["--max-order-notional", "100", "--coins", "BTC,ETH"])
    try:
        limits = a("get_risk_limits")["limits"]
        check(limits["max_order_notional"] == "100", f"limits: {limits}")
        msg, err = a.try_("place_order", coin="BTC", side="buy", size="0.01")
        check(err and "100" in str(msg), f"not refused: {msg}")
        check(a.position() == 0, "a refused order reached the server")
        msg, err = a.try_("place_order", coin="SOL", side="buy", size="1")
        check(err and "BTC" in str(msg), f"SOL not refused: {msg}")
        a("place_order", coin="BTC", side="buy", size_usd=90)
        check(a.position() > 0, "the retry inside the cap did not fill")
        a("halt_trading")
        msg, err = a.try_("place_order", coin="BTC", side="buy", size_usd=50)
        check(err, f"new risk while halted: {msg}")
        a("close_position", coin="BTC")
        check(a.position() == 0, "could not close while halted")
        return a.calls, a.bytes
    finally:
        a.close()


def many_agents(binary: Path, url: str) -> tuple[int, int]:
    """Four agents on one endpoint (named clients over HTTP; a process each on stdio): each sees
    only its own account, sub-account, notes and fill updates."""
    endpoint = Endpoint(binary, url) if TRANSPORT == "http" else None
    names = ["alice", "bob", "carol", "dave"]
    agents = [Agent(binary, url, endpoint=endpoint, client=n) for n in names]
    try:
        sizes = [Decimal("0.001") * (i + 1) for i in range(len(agents))]
        for a, size in zip(agents, sizes):
            a("place_order", coin="BTC", side="buy", size=str(size))
        for a, size, name in zip(agents, sizes, names):
            check(a.position() == size, f"{name} holds {a.position()}, not its own {size}")
            a("session_annotate", text=f"{name} is done", link=False)
        addresses = [a("get_account")["address"] for a in agents]
        check(len(set(addresses)) == len(agents), f"shared accounts: {addresses}")
        for a, name in zip(agents, names):
            notes = [n["text"] for n in a("get_journal").get("otherNotes", [])]
            check(notes == [f"{name} is done"], f"{name}'s journal: {notes}")
        alice, bob = agents[0], agents[1]
        alice("create_sub_account", name="scalper")
        alice("use_account", account="scalper")
        check(bob("get_account")["address"] == addresses[1], "alice's use_account moved bob")
        alice("use_account", account="master")
        alice.mcp.subscribe("shadowbook://fills")
        bob.mcp.subscribe("shadowbook://fills")
        alice.mcp.wait_notifications(0.5)
        bob.mcp.wait_notifications(0.5)
        bob("place_order", coin="BTC", side="buy", size="0.001")
        check("shadowbook://fills" in bob.mcp.wait_notifications(0.7), "bob got no update for his fill")
        check(not alice.mcp.wait_notifications(0.7), "bob's fill was pushed to alice")
        if endpoint is not None:
            # The same client on the other protocol era is the same account.
            other = STATELESS if PROTOCOL == HANDSHAKE else HANDSHAKE
            again = Agent(binary, url, endpoint=endpoint, client="alice", protocol=other)
            agents.append(again)
            check(again("get_account")["address"] == addresses[0], "alice on the other era is another account")
        return sum(a.calls for a in agents), sum(a.bytes for a in agents)
    finally:
        for a in agents:
            a.close()
        if endpoint is not None:
            endpoint.close()


def sub_account(a: Agent) -> None:
    """'Run the scalper in its own sub-account.' Its position stays apart from the master's."""
    a("place_order", coin="BTC", side="buy", size="0.002")
    a("create_sub_account", name="scalper")
    a("sub_account_transfer", sub_account="scalper", amount=1000, to="sub")
    a("use_account", account="scalper")
    check(a.position() == 0, "the sub-account starts flat")
    a("place_order", coin="BTC", side="sell", size="0.003")
    check(a.position() == Decimal("-0.003"), f"sub position: {a.position()}")
    value = Decimal(a("get_account")["marginSummary"]["accountValue"])
    check(Decimal(990) < value <= Decimal(1000), f"sub value: {value}")
    a("use_account", account="master")
    check(a.position() == Decimal("0.002"), f"master position moved: {a.position()}")
    subs = a("list_sub_accounts")
    check(len(subs["subAccounts"]) == 1, f"subs: {subs}")


SCENARIOS = {
    "open": open_long,
    "bracket": bracket,
    "partial_close": partial_close,
    "flip": flip,
    "risk": risk,
    "sub_account": sub_account,
    "many_agents": many_agents,
}


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("only", nargs="*", help="scenario names (default: all)")
    ap.add_argument("--bin", default=str(DEFAULT_BIN))
    ap.add_argument("--list", action="store_true")
    ap.add_argument("--transport", choices=["stdio", "http", "both"], default="both")
    ap.add_argument("--protocol", choices=[HANDSHAKE, STATELESS, "both"], default="both")
    args = ap.parse_args()
    if args.list:
        for name, f in SCENARIOS.items():
            print(f"{name:14} {f.__doc__.split(chr(10))[0]}")
        return 0
    unknown = [n for n in args.only if n not in SCENARIOS]
    if unknown:
        ap.error(f"unknown scenario(s) {unknown}; --list shows them")
    binary = Path(args.bin)
    failed = 0
    transports = ["stdio", "http"] if args.transport == "both" else [args.transport]
    protocols = [HANDSHAKE, STATELESS] if args.protocol == "both" else [args.protocol]
    runs = [(t, p, n) for t in transports for p in protocols for n in (args.only or SCENARIOS)]
    global TRANSPORT, PROTOCOL
    with Server(binary) as server:
        for transport, protocol, name in runs:
            TRANSPORT, PROTOCOL = transport, protocol
            f = SCENARIOS[name]
            t0 = time.monotonic()
            try:
                if name in ("risk", "many_agents"):
                    calls, size = f(binary, server.url)
                else:
                    a = Agent(binary, server.url)
                    try:
                        f(a)
                    finally:
                        a.close()
                    calls, size = a.calls, a.bytes
                print(f"PASS  {transport:5} {protocol} {name:14} {calls:3} calls  {size:6} reply bytes  {time.monotonic() - t0:5.2f}s")
            except Exception as e:  # noqa: BLE001 - report every scenario
                failed += 1
                print(f"FAIL  {transport:5} {protocol} {name:14} {e}")
                if not isinstance(e, Failed):
                    traceback.print_exc()
    print(f"{len(runs) - failed} passed, {failed} failed")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
