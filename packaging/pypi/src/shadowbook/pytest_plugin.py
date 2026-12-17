"""pytest fixtures; loaded by pytest itself through the ``pytest11`` entry point.

    def test_buy(shadowbook_clients):
        info, exchange, wallet, address = shadowbook_clients
        assert exchange.market_open("BTC", True, 0.001)["status"] == "ok"

Every test gets its own server on its own port, replaying the bundled BTC recording
offline. ``@pytest.mark.shadowbook(...)`` passes options to ``shadowbook.serve``.
"""

from __future__ import annotations

from typing import Any, Callable, Iterator

import pytest

from ._hl import Clients
from ._server import Server, serve


def pytest_configure(config: pytest.Config) -> None:
    config.addinivalue_line(
        "markers",
        "shadowbook(replay='BTC', live=False, pace='fast', args=(), ...): options of "
        "shadowbook.serve() for the shadowbook_server, shadowbook_url and shadowbook_clients fixtures",
    )


@pytest.fixture
def shadowbook_serve() -> Iterator[Callable[..., Server]]:
    """Factory: ``shadowbook_serve(**options)`` starts a server (options as for
    ``shadowbook.serve``) and returns it; every server it started stops after the test."""
    started: list[Server] = []

    def start(*args: Any, **options: Any) -> Server:
        server = serve(*args, **options)
        started.append(server)  # before start(): a failed start is cleaned up too
        return server.start()

    try:
        yield start
    finally:
        for server in reversed(started):
            server.stop()


@pytest.fixture
def shadowbook_server(request: pytest.FixtureRequest, shadowbook_serve: Callable[..., Server]) -> Server:
    """A running ``shadowbook.Server`` for this test."""
    marker = request.node.get_closest_marker("shadowbook")
    if marker is None:
        return shadowbook_serve()
    return shadowbook_serve(*marker.args, **marker.kwargs)


@pytest.fixture
def shadowbook_url(shadowbook_server: Server) -> str:
    """Base URL of this test's server, e.g. ``http://127.0.0.1:52811``."""
    return shadowbook_server.url


@pytest.fixture
def shadowbook_clients(shadowbook_server: Server) -> Clients:
    """``(info, exchange, wallet, address)`` from the official Python SDK with a new
    throwaway wallet. The test is skipped when ``hyperliquid-python-sdk`` is not installed."""
    pytest.importorskip("hyperliquid", reason='needs pip install "shadowbook[hyperliquid]"')
    return shadowbook_server.clients()
