"""Single-threaded Python SDK adapter for --replay-pace strategy.

Use as a context manager in a dedicated bot process. Each advance releases
the next full book or runs through an explicit exchange timestamp. SDK calls
already consume their modelled latency while waiting for the exchange reply.
"""
from urllib.parse import urlsplit
from unittest.mock import patch

import requests


class StrategyClock:
    def __init__(self, base_url, admin_token=None):
        url = urlsplit(base_url)
        if url.scheme != "http" or url.hostname not in ("localhost", "127.0.0.1", "::1"):
            raise ValueError("strategy clock requires a local replay")
        self.base = base_url.rstrip("/") + "/shadowbook"
        self.http = requests.Session()
        self.http.trust_env = False
        if admin_token:
            self.http.headers["Authorization"] = "Bearer " + admin_token
        health = self._request("GET", "/health")
        if not health.get("strategyClock"):
            raise ValueError("start the replay with --replay-pace strategy")
        self.now = health["engine"]["timeMs"]
        self.last_nonce = self.now - 1
        self.ended = health["feedEnded"]

    def _request(self, method, path, **kwargs):
        response = self.http.request(method, self.base + path, allow_redirects=False, timeout=30, **kwargs)
        response.raise_for_status()
        return response.json()

    def _nonce(self):
        # More than one order may share one exchange timestamp.
        self.last_nonce = max(self.now, self.last_nonce + 1)
        return self.last_nonce

    def __enter__(self):
        self.timestamps = patch("hyperliquid.exchange.get_timestamp_ms", self._nonce)
        self.timestamps.start()
        return self

    def __exit__(self, *exc):
        self.timestamps.stop()
        self.http.close()

    def advance(self, to_ms=None):
        reply = self._request("POST", "/clock/advance", json={} if to_ms is None else {"toMs": to_ms})
        self.now = reply["timeMs"]
        self.ended = reply["feedEnded"]
        return not self.ended
