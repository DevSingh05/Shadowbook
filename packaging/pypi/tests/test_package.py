"""Tests of the installed package: run with pytest in an environment that has the wheel and
hyperliquid-python-sdk. Everything runs offline on the bundled recordings."""

from __future__ import annotations

import os
import signal
import subprocess
import sys
import textwrap
import time

import pytest

import shadowbook


def alive(pid: int) -> bool:
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    return True


def wait_gone(pid: int, seconds: float = 8.0) -> bool:
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        if not alive(pid):
            return True
        time.sleep(0.05)
    return False


def test_binary_and_package_versions_agree():
    out = subprocess.run([shadowbook.find_shadowbook_bin(), "--version"], capture_output=True, text=True, check=True)
    binary_version = out.stdout.split()[1]
    # 0.1.0.post1 is a Python-only fix on the 0.1.0 binary
    assert shadowbook.__version__.split(".post")[0] == binary_version
    module = subprocess.run([sys.executable, "-m", "shadowbook", "--version"], capture_output=True, text=True, check=True)
    assert module.stdout == out.stdout


def test_order_and_fill_through_the_official_sdk(shadowbook_clients):
    info, exchange, wallet, address = shadowbook_clients
    assert info.user_state(address)["marginSummary"]["accountValue"] == "10000.0"

    order = exchange.market_open("BTC", True, 0.001)
    assert order["status"] == "ok", order
    filled = order["response"]["data"]["statuses"][0]["filled"]
    assert filled["totalSz"] == "0.001"

    fills = info.user_fills(address)
    assert len(fills) == 1
    fill = fills[0]
    assert (fill["coin"], fill["side"], fill["sz"], fill["dir"]) == ("BTC", "B", "0.001", "Open Long")
    assert fill["oid"] == filled["oid"]
    assert float(fill["px"]) == float(filled["avgPx"])

    position = info.user_state(address)["assetPositions"][0]["position"]
    assert (position["coin"], position["szi"]) == ("BTC", "0.001")


def test_resting_order_and_cancel(shadowbook_clients):
    info, exchange, wallet, address = shadowbook_clients
    mid = float(info.all_mids()["BTC"])
    placed = exchange.order("BTC", True, 0.001, round(mid * 0.95), {"limit": {"tif": "Gtc"}})
    oid = placed["response"]["data"]["statuses"][0]["resting"]["oid"]
    assert [o["oid"] for o in info.open_orders(address)] == [oid]
    assert exchange.cancel("BTC", oid)["response"]["data"]["statuses"] == ["success"]
    assert info.open_orders(address) == []


def market_buy_price(server: shadowbook.Server) -> str:
    _, exchange, _, _ = server.clients()
    return exchange.market_open("BTC", True, 0.001)["response"]["data"]["statuses"][0]["filled"]["avgPx"]


def test_two_servers_at_once_fill_at_the_same_price(shadowbook_serve):
    a, b = shadowbook_serve(), shadowbook_serve()
    assert a.port != b.port and a.pid != b.pid
    assert a.running and b.running
    # separate exchanges: an account on one does not exist on the other
    _, exchange, _, address = a.clients()
    exchange.market_open("BTC", True, 0.001)
    assert a.health()["engine"]["accounts"] == 1
    assert b.health()["engine"]["accounts"] == 0
    # and the replay is deterministic: the same order fills at the same price on both
    assert market_buy_price(a) == market_buy_price(b)


def test_websocket_fill(shadowbook_server):
    info, exchange, wallet, address = shadowbook_server.clients(websocket=True)
    seen: list = []
    try:
        info.subscribe({"type": "userFills", "user": address}, lambda m: seen.extend(m["data"].get("fills", [])))
        exchange.market_open("BTC", True, 0.001)
        deadline = time.monotonic() + 10
        while not seen and time.monotonic() < deadline:
            time.sleep(0.05)
    finally:
        info.disconnect_websocket()
    assert seen and seen[0]["coin"] == "BTC"


@pytest.mark.shadowbook("ETH", args=["--starting-balance", "250"])
def test_marker_passes_options(shadowbook_server, shadowbook_url):
    assert shadowbook_url == shadowbook_server.url == f"http://127.0.0.1:{shadowbook_server.port}"
    assert shadowbook_server.health()["feed"]["coins"] == ["ETH"]
    info, exchange, wallet, address = shadowbook_server.clients()
    assert info.user_state(address)["marginSummary"]["accountValue"] == "250.0"
    assert "filled" in exchange.market_open("ETH", True, 0.01)["response"]["data"]["statuses"][0]


def test_context_manager_stops_the_server_even_on_an_error():
    with pytest.raises(ZeroDivisionError):
        with shadowbook.serve() as sb:
            pid = sb.pid
            assert alive(pid)
            1 / 0
    assert not alive(pid)
    assert not sb.running
    assert "listening" in sb.log


def test_a_server_that_cannot_start_says_why():
    with shadowbook.serve() as first:
        with pytest.raises(shadowbook.ShadowbookError) as error:
            shadowbook.serve(port=first.port, timeout=5).start()
        assert "exited with status" in str(error.value)
    with pytest.raises(shadowbook.ShadowbookError, match="not a file"):
        shadowbook.serve("no/such/recording.jsonl")


CHILD = """
import os, signal, sys, time
import shadowbook
server = shadowbook.serve().start()
print(server.pid, flush=True)
how = sys.argv[1]
if how == "exit":
    sys.exit(0)            # normal interpreter exit without stop()
if how == "os._exit":
    os._exit(3)            # no atexit handlers, no finalizers
if how == "sigkill":
    os.kill(os.getpid(), signal.SIGKILL)
if how == "sigterm":
    os.kill(os.getpid(), signal.SIGTERM)
"""


@pytest.mark.parametrize("how", ["exit", "os._exit", "sigkill", "sigterm"])
def test_no_orphan_when_the_python_process_dies(how):
    child = subprocess.run([sys.executable, "-c", CHILD, how], capture_output=True, text=True, timeout=60)
    pid = int(child.stdout.split()[0])
    assert wait_gone(pid), f"server {pid} outlived a parent that ended by {how}"


CRASHING_TESTS = """
import os

def test_fails(shadowbook_server):
    open(os.environ["PIDS"], "a").write(f"{shadowbook_server.pid}\\n")
    raise RuntimeError("boom")

def test_errors_in_the_sdk(shadowbook_clients, shadowbook_server):
    open(os.environ["PIDS"], "a").write(f"{shadowbook_server.pid}\\n")
    shadowbook_clients.exchange.market_open("NOPE", True, 1)

def test_hard_crash(shadowbook_server):
    open(os.environ["PIDS"], "a").write(f"{shadowbook_server.pid}\\n")
    os._exit(70)
"""


def test_no_orphan_after_failing_and_crashing_tests(tmp_path):
    (tmp_path / "test_crash.py").write_text(textwrap.dedent(CRASHING_TESTS))
    pids = tmp_path / "pids"
    run = subprocess.run(
        [sys.executable, "-m", "pytest", "-q", "-p", "no:cacheprovider", str(tmp_path / "test_crash.py")],
        capture_output=True,
        text=True,
        timeout=120,
        env={**os.environ, "PIDS": str(pids)},
        cwd=tmp_path,
    )
    assert run.returncode == 70, run.stdout + run.stderr  # the third test killed pytest itself
    started = [int(line) for line in pids.read_text().split()]
    assert len(started) == 3
    for pid in started:
        assert wait_gone(pid), f"server {pid} is still running\n{run.stdout}"
