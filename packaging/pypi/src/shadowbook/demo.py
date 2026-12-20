"""Two identical HTTP failures. Was the paper order filled? Run with python -m shadowbook.demo."""

import shadowbook


def run(mode: str) -> None:
    try:
        from hyperliquid.utils.error import ServerError
        from hyperliquid.utils.types import Cloid
    except ImportError as exc:
        raise SystemExit('The demo needs the Python SDK. Run pip install "shadowbook[hyperliquid]".') from exc

    with shadowbook.serve(pace="strategy") as server:
        info, exchange, _, address = server.clients()
        cloid = Cloid.from_int(71)
        server.admin("POST", "/shadowbook/chaos/once", {"cloid": cloid.to_raw(), "mode": mode})

        def buy():
            return exchange.market_open("BTC", True, 0.001, cloid=cloid)

        try:
            buy()
        except ServerError as exc:
            if exc.status_code != 502:
                raise
        else:
            raise RuntimeError("expected the simulated 502")

        # The strategy clock is paused and this local server finished dispatch.
        # On a live network, a missing order can still be in flight.
        lookup = info.query_order_by_cloid(address, cloid)
        if lookup["status"] == "unknownOid":
            decision = "missing   retry once"
            buy()
        elif lookup["order"]["status"] == "filled":
            decision = "filled    skip retry"
        else:
            raise RuntimeError(f"unexpected order state: {lookup}")

        fills = info.user_fills(address)
        size = info.user_state(address)["assetPositions"][0]["position"]["szi"]
        if len(fills) != 1 or size != "0.001":
            raise RuntimeError(f"unexpected exposure: {len(fills)} fills, {size} BTC")
        print(f"{mode:10}  502   {decision}   {len(fills)} fill   {size} BTC")


if __name__ == "__main__":
    print("Fault       HTTP  Lookup    Decision     Result")
    for failure in ("refuse", "lostReply"):
        run(failure)
