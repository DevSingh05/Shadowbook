#!/usr/bin/env python3
"""Logging reverse proxy: sits between a client and Shadowbook and writes every
request and response to a JSONL file.

Env: PORT (default 3001), UPSTREAM (default http://host.docker.internal:3001),
OUT (default /data/hl_capture.jsonl). Standard library only. HTTP only (no /ws).
"""
import json
import os
import time
import urllib.error
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

PORT = int(os.environ.get("PORT", "3001"))
UPSTREAM = os.environ.get("UPSTREAM", "http://host.docker.internal:3001").rstrip("/")
OUT = os.environ.get("OUT", "/data/hl_capture.jsonl")


def parse(b):
    try:
        return json.loads(b)
    except Exception:
        return b.decode("utf-8", "replace")


class H(BaseHTTPRequestHandler):
    def _proxy(self, method):
        n = int(self.headers.get("Content-Length") or 0)
        body = self.rfile.read(n) if n else None
        t0 = time.time()
        req = urllib.request.Request(UPSTREAM + self.path, data=body, method=method,
                                     headers={"Content-Type": self.headers.get("Content-Type", "application/json")})
        try:
            with urllib.request.urlopen(req, timeout=30) as r:
                code, ctype, data = r.status, r.headers.get("Content-Type", ""), r.read()
        except urllib.error.HTTPError as e:
            code, ctype, data = e.code, e.headers.get("Content-Type", ""), e.read()
        except Exception as e:
            code, ctype, data = 502, "text/plain", ("proxy error: %s" % e).encode()
        rec = {"t": t0, "ms": round((time.time() - t0) * 1000), "method": method, "path": self.path,
               "req": parse(body) if body else None, "status": code, "ctype": ctype, "resp": parse(data)}
        with open(OUT, "a") as f:
            f.write(json.dumps(rec) + "\n")
        self.send_response(code)
        self.send_header("Content-Type", ctype or "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_POST(self):
        self._proxy("POST")

    def do_GET(self):
        self._proxy("GET")

    def log_message(self, *a):
        pass


if __name__ == "__main__":
    print("capture proxy :%d -> %s, writing %s" % (PORT, UPSTREAM, OUT), flush=True)
    ThreadingHTTPServer(("0.0.0.0", PORT), H).serve_forever()
