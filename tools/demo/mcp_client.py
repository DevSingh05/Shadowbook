"""A small MCP client (stdio, or Streamable HTTP) and an offline Shadowbook server, for the
scripts in tools/demo.

Used by mcp_reply_sizes.py and agent_eval.py. Standard library only.
"""

from __future__ import annotations

import http.client
import json
import os
import queue
import select
import socket
import subprocess
import tempfile
import threading
import time
import urllib.error
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
DEFAULT_BIN = ROOT / "target" / "release" / "shadowbook"


def free_port() -> int:
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


class Server:
    """`shadowbook serve` on a bundled recording, on a free port, with nothing kept on disk."""

    def __init__(self, binary: Path, recording: str = "fixtures/ws/BTC.all.jsonl", pace: str = "fast",
                 extra: list[str] | None = None):
        self.port = free_port()
        self.url = f"http://127.0.0.1:{self.port}"
        self.log = tempfile.NamedTemporaryFile(prefix="shadowbook-serve-", suffix=".log", delete=False)
        self.proc = subprocess.Popen(
            [str(binary), "serve", "--replay", recording, "--replay-pace", pace,
             "--replay-info", "fixtures/info", "--listen", f"127.0.0.1:{self.port}",
             "--no-persist", "--no-record", "--no-rate-limit", *(extra or [])],
            cwd=ROOT, stdout=self.log, stderr=subprocess.STDOUT,
        )
        for _ in range(300):
            try:
                with urllib.request.urlopen(f"{self.url}/shadowbook/health", timeout=1) as r:
                    health = json.load(r)
                if pace != "fast" or health.get("feedEnded"):
                    return
            except OSError:
                pass
            if self.proc.poll() is not None:
                break
            time.sleep(0.1)
        self.close()
        raise RuntimeError(f"the server did not start; see {self.log.name}")

    def close(self) -> None:
        if self.proc.poll() is None:
            self.proc.terminate()
            try:
                self.proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                self.proc.kill()

    def __enter__(self) -> "Server":
        return self

    def __exit__(self, *exc) -> None:
        self.close()


class Mcp:
    """`shadowbook mcp` on stdio with a fresh key (one fresh paper account)."""

    def __init__(self, binary: Path, url: str, flags: list[str] | None = None):
        self.key = Path(tempfile.mkdtemp(prefix="shadowbook-mcp-")) / "key"
        self.proc = subprocess.Popen(
            [str(binary), "mcp", "--url", url, "--key-file", str(self.key), *(flags or [])],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE,
        )
        self.next_id = 0
        self.buffer = b""
        self.notifications: list[dict] = []
        self.last_bytes = 0
        init = self.request("initialize", {"protocolVersion": "2025-11-25", "capabilities": {},
                                           "clientInfo": {"name": "tools/demo", "version": "0"}})
        self.server_info = init["result"]["serverInfo"]
        self.notify("notifications/initialized")

    def _send(self, msg: dict) -> None:
        self.proc.stdin.write((json.dumps(msg) + "\n").encode())
        self.proc.stdin.flush()

    def _line(self, timeout: float) -> bytes | None:
        end = time.monotonic() + timeout
        while b"\n" not in self.buffer:
            left = end - time.monotonic()
            if left <= 0:
                return None
            ready, _, _ = select.select([self.proc.stdout], [], [], left)
            if ready:
                chunk = os.read(self.proc.stdout.fileno(), 1 << 20)
                if not chunk:
                    raise RuntimeError("shadowbook mcp exited")
                self.buffer += chunk
        line, self.buffer = self.buffer.split(b"\n", 1)
        return line

    def notify(self, method: str, params: dict | None = None) -> None:
        self._send({"jsonrpc": "2.0", "method": method, **({"params": params} if params else {})})

    def request(self, method: str, params: dict | None = None, timeout: float = 30) -> dict:
        self.next_id += 1
        self._send({"jsonrpc": "2.0", "id": self.next_id, "method": method, "params": params or {}})
        while True:
            line = self._line(timeout)
            if line is None:
                raise TimeoutError(f"no answer to {method}")
            msg = json.loads(line)
            if "id" not in msg:
                self.notifications.append(msg)
            elif msg["id"] == self.next_id:
                return msg

    def call(self, name: str, args: dict | None = None) -> tuple[object, bool]:
        """Runs a tool: (parsed answer, is_error). `last_bytes` is the size of its text."""
        r = self.request("tools/call", {"name": name, "arguments": args or {}})
        if "error" in r:
            raise RuntimeError(f"{name}: {r['error']}")
        text = r["result"]["content"][0]["text"]
        self.last_bytes = len(text.encode())
        try:
            value = json.loads(text)
        except ValueError:
            value = text
        return value, bool(r["result"]["isError"])

    def wait_notifications(self, quiet: float = 0.5) -> list[str]:
        """Reads until `quiet` seconds pass with nothing new; returns the updated URIs."""
        while (line := self._line(quiet)) is not None:
            msg = json.loads(line)
            if "id" not in msg:
                self.notifications.append(msg)
        uris = [n["params"]["uri"] for n in self.notifications
                if n.get("method") == "notifications/resources/updated"]
        self.notifications.clear()
        return uris

    def close(self) -> None:
        if self.proc.stdin and not self.proc.stdin.closed:
            self.proc.stdin.close()
        try:
            self.proc.wait(timeout=10)
        except subprocess.TimeoutExpired:
            self.proc.kill()


class HttpMcp(Mcp):
    """`shadowbook mcp --http` on a free loopback port, spoken to over Streamable HTTP: POST for
    each message with the session id, and the session's GET stream (SSE) for notifications."""

    PROTOCOL = "2025-11-25"

    def __init__(self, binary: Path, url: str, flags: list[str] | None = None):
        self.key = Path(tempfile.mkdtemp(prefix="shadowbook-mcp-")) / "key"
        self.port = free_port()
        self.endpoint = f"http://127.0.0.1:{self.port}/mcp"
        self.proc = subprocess.Popen(
            [str(binary), "mcp", "--url", url, "--key-file", str(self.key),
             "--http", f"127.0.0.1:{self.port}", *(flags or [])],
            stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        )
        self.next_id = 0
        self.session: str | None = None
        self.notifications: list[dict] = []
        self.pushed: queue.Queue[dict] = queue.Queue()
        self.last_bytes = 0
        for _ in range(100):
            try:
                with socket.create_connection(("127.0.0.1", self.port), timeout=0.2):
                    break
            except OSError:
                if self.proc.poll() is not None:
                    raise RuntimeError("shadowbook mcp --http exited") from None
                time.sleep(0.05)
        init = self.request("initialize", {"protocolVersion": self.PROTOCOL, "capabilities": {},
                                           "clientInfo": {"name": "tools/demo", "version": "0"}})
        self.server_info = init["result"]["serverInfo"]
        self.notify("notifications/initialized")
        self.stream = threading.Thread(target=self._listen, daemon=True)
        self.stream.start()

    def _post(self, msg: dict) -> tuple[int, dict, bytes]:
        headers = {"Content-Type": "application/json", "Accept": "application/json, text/event-stream"}
        if self.session:
            headers |= {"Mcp-Session-Id": self.session, "Mcp-Protocol-Version": self.PROTOCOL}
        req = urllib.request.Request(self.endpoint, json.dumps(msg).encode(), headers, method="POST")
        try:
            with urllib.request.urlopen(req, timeout=60) as r:
                return r.status, dict(r.headers), r.read()
        except urllib.error.HTTPError as e:
            return e.code, dict(e.headers), e.read()

    def notify(self, method: str, params: dict | None = None) -> None:
        status, _, body = self._post({"jsonrpc": "2.0", "method": method, **({"params": params} if params else {})})
        if status != 202:
            raise RuntimeError(f"{method}: HTTP {status} {body!r}")

    def request(self, method: str, params: dict | None = None, timeout: float = 30) -> dict:
        self.next_id += 1
        status, headers, body = self._post({"jsonrpc": "2.0", "id": self.next_id, "method": method,
                                            "params": params or {}})
        if status != 200:
            raise RuntimeError(f"{method}: HTTP {status} {body!r}")
        if method == "initialize":
            self.session = headers.get("mcp-session-id") or headers.get("Mcp-Session-Id")
        if headers.get("Content-Type", headers.get("content-type", "")).startswith("text/event-stream"):
            for msg in _sse_messages(body.decode().splitlines()):
                if msg.get("id") == self.next_id:
                    return msg
                self.notifications.append(msg)
            raise RuntimeError(f"{method}: the stream ended without an answer")
        return json.loads(body)

    def _listen(self) -> None:
        conn = http.client.HTTPConnection("127.0.0.1", self.port)
        conn.request("GET", "/mcp", headers={"Accept": "text/event-stream", "Mcp-Session-Id": self.session,
                                             "Mcp-Protocol-Version": self.PROTOCOL})
        resp = conn.getresponse()
        if resp.status != 200:
            return
        lines: list[str] = []
        for raw in resp:
            line = raw.decode().rstrip("\r\n")
            if line:
                lines.append(line)
                continue
            for msg in _sse_messages(lines):
                self.pushed.put(msg)
            lines = []

    def wait_notifications(self, quiet: float = 0.5) -> list[str]:
        while True:
            try:
                self.notifications.append(self.pushed.get(timeout=quiet))
            except queue.Empty:
                break
        uris = [n["params"]["uri"] for n in self.notifications
                if n.get("method") == "notifications/resources/updated"]
        self.notifications.clear()
        return uris

    def close(self) -> None:
        if self.session:
            req = urllib.request.Request(self.endpoint, method="DELETE",
                                         headers={"Mcp-Session-Id": self.session})
            try:
                urllib.request.urlopen(req, timeout=5).close()
            except OSError:
                pass
        self.proc.terminate()
        try:
            self.proc.wait(timeout=10)
        except subprocess.TimeoutExpired:
            self.proc.kill()


def _sse_messages(lines: list[str]) -> list[dict]:
    """JSON-RPC messages in the `data:` lines of SSE events (one event's lines, or several)."""
    out, data = [], []
    for line in [*lines, ""]:
        if line.startswith("data:"):
            data.append(line[5:].lstrip())
        elif not line and data:
            text = "\n".join(data)
            data = []
            if text.strip():
                out.append(json.loads(text))
    return out


def connect(transport: str, binary: Path, url: str, flags: list[str] | None = None) -> Mcp:
    """An MCP session over `stdio` or `http`."""
    return HttpMcp(binary, url, flags) if transport == "http" else Mcp(binary, url, flags)
