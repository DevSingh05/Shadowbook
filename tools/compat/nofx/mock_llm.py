#!/usr/bin/env python3
"""Tiny OpenAI-compatible chat server that plays the LLM for nofx.

No real model, no key. Each call to /v1/chat/completions (or /chat/completions)
returns a nofx decision block. The script is a fixed sequence:

  call 1: open_long BTCUSDT, 2x, $100, stop-loss 2% below mid, take-profit 3% above
  call 2: close_long BTCUSDT
  later : wait

The BTC mid comes from the Hyperliquid-compatible URL in HL_URL (Shadowbook or the
capture proxy in front of it). If the prompt says take_profit must be 0
(signal-managed exits), take_profit is sent as 0.

Env: PORT (default 8000), HL_URL (default http://host.docker.internal:3001),
LOG_DIR (default /data) where prompts and replies are written as JSONL,
SCRIPT (comma list of actions, default "open_long,close_long").
Standard library only.
"""
import json
import os
import time
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

PORT = int(os.environ.get("PORT", "8000"))
HL_URL = os.environ.get("HL_URL", "http://host.docker.internal:3001").rstrip("/")
LOG_DIR = os.environ.get("LOG_DIR", "/data")
SCRIPT = [a.strip() for a in os.environ.get("SCRIPT", "open_long,close_long").split(",") if a.strip()]
STATE = {"calls": 0}


def btc_mid():
    req = urllib.request.Request(HL_URL + "/info", data=b'{"type":"allMids"}',
                                 headers={"Content-Type": "application/json"})
    with urllib.request.urlopen(req, timeout=10) as r:
        return float(json.load(r)["BTC"])


def decide(prompt_text):
    i = STATE["calls"]
    STATE["calls"] += 1
    action = SCRIPT[i] if i < len(SCRIPT) else "wait"
    if action in ("open_long", "open_short"):
        mid = btc_mid()
        long_ = action == "open_long"
        sl = round(mid * (0.98 if long_ else 1.02), 0)
        tp = round(mid * (1.03 if long_ else 0.97), 0)
        if "must be exactly 0" in prompt_text:
            tp = 0
        d = {"symbol": "BTCUSDT", "action": action, "leverage": 2, "position_size_usd": 100,
             "stop_loss": sl, "take_profit": tp, "confidence": 90, "risk_usd": 2,
             "reasoning": "mock: scripted open"}
    elif action in ("close_long", "close_short"):
        d = {"symbol": "BTCUSDT", "action": action, "confidence": 90, "reasoning": "mock: scripted close"}
    else:
        d = {"symbol": "BTCUSDT", "action": "wait", "reasoning": "mock: nothing scripted"}
    return ("<reasoning>\nScripted mock decision #%d (%s).\n</reasoning>\n\n<decision>\n```json\n%s\n```\n</decision>\n"
            % (i + 1, action, json.dumps([d], indent=2)))


def log(rec):
    try:
        os.makedirs(LOG_DIR, exist_ok=True)
        with open(os.path.join(LOG_DIR, "mock_llm.jsonl"), "a") as f:
            f.write(json.dumps(rec) + "\n")
    except OSError:
        pass


class H(BaseHTTPRequestHandler):
    def _send(self, code, obj):
        b = json.dumps(obj).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(b)))
        self.end_headers()
        self.wfile.write(b)

    def do_GET(self):
        if self.path.rstrip("/").endswith("/models"):
            return self._send(200, {"object": "list", "data": [{"id": "mock-trader", "object": "model"}]})
        self._send(200, {"ok": True, "calls": STATE["calls"]})

    def do_POST(self):
        n = int(self.headers.get("Content-Length") or 0)
        body = json.loads(self.rfile.read(n) or b"{}")
        if not self.path.rstrip("/").endswith("/chat/completions"):
            return self._send(404, {"error": {"message": "mock: only chat/completions"}})
        prompt = "\n".join(str(m.get("content", "")) for m in body.get("messages", []))
        try:
            text = decide(prompt)
        except Exception as e:  # report instead of crashing the handler
            text = "<decision>\n```json\n[{\"symbol\":\"BTCUSDT\",\"action\":\"wait\",\"reasoning\":\"mock error %s\"}]\n```\n</decision>" % e
        log({"t": time.time(), "path": self.path, "model": body.get("model"), "stream": body.get("stream"),
             "prompt_chars": len(prompt), "prompt": prompt, "reply": text})
        resp = {"id": "mock-%d" % STATE["calls"], "object": "chat.completion", "created": int(time.time()),
                "model": body.get("model") or "mock-trader",
                "choices": [{"index": 0, "message": {"role": "assistant", "content": text}, "finish_reason": "stop"}],
                "usage": {"prompt_tokens": len(prompt) // 4, "completion_tokens": len(text) // 4,
                          "total_tokens": (len(prompt) + len(text)) // 4}}
        if body.get("stream"):
            chunk = dict(resp, object="chat.completion.chunk",
                         choices=[{"index": 0, "delta": {"role": "assistant", "content": text}, "finish_reason": "stop"}])
            data = ("data: " + json.dumps(chunk) + "\n\ndata: [DONE]\n\n").encode()
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)
            return
        self._send(200, resp)

    def log_message(self, *a):
        pass


if __name__ == "__main__":
    print("mock LLM on :%d, HL_URL=%s, script=%s" % (PORT, HL_URL, SCRIPT), flush=True)
    ThreadingHTTPServer(("0.0.0.0", PORT), H).serve_forever()
