"""Starts and stops a local ``shadowbook serve`` process."""

from __future__ import annotations

import atexit
import json
import os
import re
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.request
import weakref
from pathlib import Path
from typing import Any, Iterable

from ._bin import find_shadowbook_bin
from ._hl import Clients, clients

__all__ = ["Server", "ShadowbookError", "recording", "serve"]

_HOST = "127.0.0.1"
_LISTENING = re.compile(r"listening\s+http://[^\s:]+:(\d+)")
# Flags that say where state goes; without one of them the server gets --no-persist.
_PERSIST_FLAGS = ("--data-dir", "--record", "--no-persist", "--config", "-c")
# localhost must not go through a proxy from the environment
_OPENER = urllib.request.build_opener(urllib.request.ProxyHandler({}))

# Runs next to each server and holds the read end of a pipe from this process. End of file
# without a byte means this process is gone (killed, crashed, os._exit) and could not stop
# the server itself, so the watchdog does: SIGTERM, then SIGKILL after three seconds.
_WATCHDOG = """
import os, signal, sys, time
pid = int(sys.argv[1])
if not sys.stdin.buffer.read(1):
    try:
        os.kill(pid, signal.SIGTERM)
        for _ in range(30):
            time.sleep(0.1)
            os.kill(pid, 0)
        os.kill(pid, signal.SIGKILL)
    except OSError:
        pass
"""

_live: "weakref.WeakSet[Server]" = weakref.WeakSet()


class ShadowbookError(RuntimeError):
    """The server did not start, or an admin request failed."""


def recording(name: str = "BTC") -> Path:
    """Path of a recording bundled with the package: ``"BTC"`` or ``"ETH"``.

    Each is about 190 seconds of Hyperliquid mainnet market data from 2026-11-20.
    """
    here = Path(__file__).resolve().parent
    roots = [here / "recordings" / "ws"]
    if len(here.parents) >= 4:  # a source checkout: the repository's fixtures
        roots.append(here.parents[3] / "fixtures" / "ws")
    for root in roots:
        path = root / f"{name}.all.jsonl"
        if path.is_file():
            return path
    known = sorted(p.name[: -len(".all.jsonl")] for p in roots[0].glob("*.all.jsonl"))
    raise ShadowbookError(f"no bundled recording named {name!r}; bundled: {known}")


def _resolve_recording(replay: str | os.PathLike[str]) -> Path:
    path = Path(replay)
    if path.is_file() or path.is_dir():
        return path.resolve()
    if isinstance(replay, str) and re.fullmatch(r"[A-Za-z0-9_]+", replay):
        return recording(replay)
    raise ShadowbookError(f"recording {str(replay)!r} is not a file or directory")


class StrategyClock:
    """Exchange time for one strategy replay. Signed SDK calls also advance time."""

    def __init__(self, server: Server) -> None:
        self._server = weakref.ref(server)
        self._last_nonce = 0
        self._lock = threading.Lock()

    def _active(self) -> Server:
        server = self._server()
        if server is None or not server.running:
            raise ShadowbookError("the strategy server is not running")
        return server

    @property
    def now(self) -> int:
        """Current exchange time in milliseconds, including order latency."""
        return self._active().health()["engine"]["timeMs"]

    @property
    def ended(self) -> bool:
        """True when the recording has run out of events."""
        return self._active().health()["feedEnded"]

    def advance(self, to_ms: int | None = None) -> bool:
        """Release the next book or advance to an exchange timestamp. False at EOF."""
        body = {} if to_ms is None else {"toMs": to_ms}
        reply = self._active().admin("POST", "/shadowbook/clock/advance", body)
        return not reply["feedEnded"]

    def _nonce(self) -> int:
        # SDK clients on this server can submit more than once in a millisecond.
        with self._lock:
            self._last_nonce = max(self._last_nonce + 1, self.now)
            return self._last_nonce


class Server:
    """A local Shadowbook server. Use :func:`serve`, or call ``start()`` and ``stop()``.

    After ``start()``: ``url`` (``http://127.0.0.1:<port>``), ``ws_url``, ``port``, ``pid``.
    """

    def __init__(
        self,
        *,
        replay: str | os.PathLike[str] = "BTC",
        live: bool = False,
        pace: str = "fast",
        port: int = 0,
        args: Iterable[str] = (),
        timeout: float = 30.0,
        binary: str | os.PathLike[str] | None = None,
    ) -> None:
        self.live = live
        self.replay: Path | None = None if live else _resolve_recording(replay)
        self.pace = pace
        self.args = [str(a) for a in args]
        self._admin_token = None
        for i, arg in enumerate(self.args):
            if arg == "--admin-token" and i + 1 < len(self.args):
                self._admin_token = self.args[i + 1]
            elif arg.startswith("--admin-token="):
                self._admin_token = arg.split("=", 1)[1]
        self._clock = StrategyClock(self) if not live and pace == "strategy" else None
        self.timeout = timeout
        self.binary = str(binary) if binary is not None else find_shadowbook_bin()
        self.port = port
        self._proc: subprocess.Popen[bytes] | None = None
        self._watchdog: subprocess.Popen[bytes] | None = None
        self._log_path: str | None = None
        self._log = ""

    # ---- lifecycle ----

    def command(self) -> list[str]:
        """The command line ``start()`` runs."""
        cmd = [self.binary, "serve", "--listen", f"{_HOST}:{self.port}"]
        if self.replay is not None:
            cmd += ["--replay", str(self.replay), "--replay-pace", self.pace]
        if not any(a.split("=", 1)[0] in _PERSIST_FLAGS for a in self.args):
            cmd.append("--no-persist")
        return cmd + self.args

    def start(self) -> "Server":
        if self._proc is not None:
            raise ShadowbookError("this server was already started")
        env = dict(os.environ)
        # A local test must not inherit an unrelated server's credentials.
        env.pop("SHADOWBOOK_ADMIN_TOKEN", None)
        fd, self._log_path = tempfile.mkstemp(prefix="shadowbook-", suffix=".log")
        try:
            self._proc = subprocess.Popen(
                self.command(), stdin=subprocess.DEVNULL, stdout=fd, stderr=subprocess.STDOUT, env=env
            )
        finally:
            os.close(fd)
        _live.add(self)
        try:
            self._start_watchdog()
            self._wait_ready()
        except BaseException:
            self.stop()
            raise
        return self

    def _start_watchdog(self) -> None:
        if os.name != "posix":
            return
        assert self._proc is not None
        self._watchdog = subprocess.Popen(
            [sys.executable, "-I", "-S", "-c", _WATCHDOG, str(self._proc.pid)],
            stdin=subprocess.PIPE,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            start_new_session=True,  # Ctrl-C in the terminal must not take the watchdog first
        )

    def _diagnostic_command(self) -> str:
        command = " ".join(self.command())
        return command.replace(self._admin_token, "<redacted>") if self._admin_token else command

    def _wait_ready(self) -> None:
        assert self._proc is not None
        deadline = time.monotonic() + self.timeout
        waiting_for: str | None = "the listening line"
        listening = False
        while True:
            if self._proc.poll() is not None:
                raise ShadowbookError(
                    f"shadowbook exited with status {self._proc.returncode} while starting\n"
                    f"command: {self._diagnostic_command()}\n{self._read_log()}"
                )
            # The line is printed once the port is bound and the market metadata is loaded.
            # Asking the port before it shows could reach another program on a fixed port.
            if not listening:
                found = _LISTENING.search(self._read_log())
                if found:
                    self.port = int(found.group(1))
                    listening = True
            if listening:
                waiting_for = self._not_ready()
                if waiting_for is None:
                    return
            if time.monotonic() > deadline:
                raise ShadowbookError(
                    f"shadowbook was not ready after {self.timeout:g} s (waiting for {waiting_for})\n"
                    f"command: {self._diagnostic_command()}\n{self._read_log()}"
                )
            time.sleep(0.02)

    def _not_ready(self) -> str | None:
        """What the server still lacks, or None when a bot can trade."""
        try:
            health = self.health()
        except (OSError, ValueError, ShadowbookError):
            return "GET /shadowbook/health"
        if health.get("status") != "ok":
            return "health status ok"
        if self.replay is not None and self.pace == "fast" and not health.get("feedEnded"):
            return "the end of the recording"
        try:
            mids = self.info({"type": "allMids"})
        except (OSError, ValueError, ShadowbookError):
            return "POST /info allMids"
        return None if mids else "market data"

    def stop(self) -> None:
        """Stops the server (SIGTERM, then SIGKILL after five seconds). Safe to call twice."""
        proc = self._proc
        if proc is not None and proc.poll() is None:
            proc.terminate()
            try:
                proc.wait(5)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()
        watchdog, self._watchdog = self._watchdog, None
        if watchdog is not None:
            try:
                assert watchdog.stdin is not None
                watchdog.stdin.write(b"q")  # "stopped normally": exit without signalling
                watchdog.stdin.close()
            except OSError:
                pass
            try:
                watchdog.wait(5)
            except subprocess.TimeoutExpired:
                watchdog.kill()
                watchdog.wait()
        if self._log_path is not None:
            self._log = self._read_log()
            try:
                os.unlink(self._log_path)
            except OSError:
                pass
            self._log_path = None
        _live.discard(self)

    def __enter__(self) -> "Server":
        return self.start()

    def __exit__(self, *exc: object) -> None:
        self.stop()

    # ---- what a test reads ----

    @property
    def running(self) -> bool:
        return self._proc is not None and self._proc.poll() is None

    @property
    def pid(self) -> int | None:
        return self._proc.pid if self._proc is not None else None

    @property
    def url(self) -> str:
        """Base URL for SDKs, in place of ``https://api.hyperliquid.xyz``."""
        if self.port == 0:
            raise ShadowbookError("the server has not started")
        return f"http://{_HOST}:{self.port}"

    @property
    def ws_url(self) -> str:
        return f"ws://{_HOST}:{self.port}/ws"

    @property
    def log(self) -> str:
        """What the server has printed so far (kept after ``stop()``)."""
        return self._read_log()

    def _read_log(self) -> str:
        if self._log_path is None:
            return self._log
        try:
            return Path(self._log_path).read_text(errors="replace")
        except OSError:
            return self._log

    def __repr__(self) -> str:
        state = "running" if self.running else "stopped"
        where = f"http://{_HOST}:{self.port}" if self.port else "not started"
        return f"<shadowbook.Server {where} {state}>"

    # ---- requests ----

    def _request(self, method: str, path: str, body: Any = None) -> Any:
        data = None if body is None else json.dumps(body).encode()
        request = urllib.request.Request(self.url + path, data=data, method=method)
        request.add_header("Content-Type", "application/json")
        if self._admin_token and path.startswith("/shadowbook/"):
            request.add_unredirected_header("Authorization", "Bearer " + self._admin_token)
        try:
            with _OPENER.open(request, timeout=10) as response:
                text = response.read()
        except urllib.error.HTTPError as e:
            detail = e.read().decode(errors="replace")
            raise ShadowbookError(f"{method} {path}: HTTP {e.code} {detail}") from e
        return json.loads(text) if text else None

    def health(self) -> dict[str, Any]:
        """``GET /shadowbook/health``."""
        return self._request("GET", "/shadowbook/health")

    def info(self, body: dict[str, Any]) -> Any:
        """``POST /info``, for example ``server.info({"type": "allMids"})``."""
        return self._request("POST", "/info", body)

    def admin(self, method: str, path: str, body: Any = None) -> Any:
        """A request to the admin API, for example
        ``server.admin("POST", f"/shadowbook/accounts/{address}/fund", {"amount": "500"})``.
        The routes are listed by ``shadowbook serve --help``.
        """
        if not path.startswith("/shadowbook/"):
            raise ShadowbookError("admin paths start with /shadowbook/")
        return self._request(method, path, body)

    @property
    def clock(self) -> StrategyClock:
        """The clock for a server started with pace="strategy"."""
        if self._clock is None:
            raise ShadowbookError('clock control requires pace="strategy"')
        return self._clock

    def clients(self, wallet: Any = None, **options: Any) -> Clients:
        """``Info`` and ``Exchange`` of the official Python SDK for this server; see
        :func:`shadowbook.clients`."""
        result = clients(self.url, wallet, **options)
        if self._clock is not None:
            from ._hl import _use_clock
            _use_clock(result.exchange, self._clock._nonce)
        return result


def serve(
    replay: str | os.PathLike[str] = "BTC",
    *,
    live: bool = False,
    pace: str = "fast",
    port: int = 0,
    args: Iterable[str] = (),
    timeout: float = 30.0,
    binary: str | os.PathLike[str] | None = None,
) -> Server:
    """A paper exchange on a free local port, as a context manager::

        with shadowbook.serve() as sb:
            Exchange(wallet, sb.url)

    By default it replays the bundled BTC recording, offline: no request leaves the machine.

    replay   a bundled recording (``"BTC"``, ``"ETH"``) or the path of your own
             (``shadowbook record``, or the ``*.all.jsonl`` format).
    live     mirror Hyperliquid mainnet's live market data instead (needs network; public
             reads only). ``replay`` and ``pace`` are then ignored.
    pace     ``"fast"`` (default): the whole recording is applied before the server is
             ready and the book rests at its last frame, so a test sees the same prices on
             every run. ``"recorded"``: the book moves in real time. ``"strategy"``: the
             book waits at the first frame until ``server.clock.advance()``.
    port     0 picks a free one.
    args     more ``shadowbook serve`` flags, e.g. ``["--starting-balance", "50000"]`` or
             ``["--default-source", "mainnet"]`` for ccxt. Nothing is written to disk
             unless you pass ``--data-dir`` or ``--record``.
    timeout  seconds to wait for the server to be ready.
    binary   path of the binary; default is the one installed with this package.

    The server stops when the block ends, when the interpreter exits, and (on macOS and
    Linux) when the Python process dies without a chance to clean up.
    """
    return Server(replay=replay, live=live, pace=pace, port=port, args=args, timeout=timeout, binary=binary)


@atexit.register
def _stop_all() -> None:
    for server in list(_live):
        server.stop()
