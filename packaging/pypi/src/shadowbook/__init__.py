"""Shadowbook: a paper exchange that answers like Hyperliquid.

This package ships the ``shadowbook`` binary and a small API for tests::

    import shadowbook

    with shadowbook.serve() as sb:          # offline replay of the bundled BTC recording
        info, exchange, wallet, address = sb.clients()
        print(exchange.market_open("BTC", True, 0.001))

``pytest`` loads the fixtures ``shadowbook_url``, ``shadowbook_server``,
``shadowbook_clients`` and ``shadowbook_serve`` by itself once the package is installed.
"""

from __future__ import annotations

from ._bin import find_shadowbook_bin
from ._hl import Clients, clients
from ._server import Server, ShadowbookError, StrategyClock, recording, serve

try:
    from ._version import __version__
except ImportError:  # a source checkout; the wheel builder writes _version.py
    __version__ = "0+source"

__all__ = [
    "Clients",
    "Server",
    "ShadowbookError",
    "StrategyClock",
    "__version__",
    "clients",
    "find_shadowbook_bin",
    "recording",
    "serve",
]
