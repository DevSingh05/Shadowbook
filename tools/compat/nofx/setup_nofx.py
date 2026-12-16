#!/usr/bin/env python3
"""Configure a fresh nofx (patched, running via run.sh) to trade on Shadowbook.

Reads credentials from a JSON file (default .research/nofx/credentials.json):
  {"nofx_user_email", "nofx_user_password", "hl_private_key", "hl_address"}
Generate one with --generate (needs eth_account). Never prints secrets.

Steps: register/login, AI model "openai" -> mock LLM, Hyperliquid exchange entry
(wallet address = the key's own address, so nofx skips the agent-wallet checks),
a single-coin BTC strategy, a trader with a 3-minute scan interval; --start starts it.
"""
import argparse
import json
import os
import secrets
import sys
import urllib.error
import urllib.request

ap = argparse.ArgumentParser()
ap.add_argument("--api", default="http://127.0.0.1:18080/api")
ap.add_argument("--creds", default=os.path.join(os.path.dirname(__file__), "../../../.research/nofx/credentials.json"))
ap.add_argument("--llm-url", default="http://198.18.0.10:8000/v1")
ap.add_argument("--generate", action="store_true", help="create a new credentials file")
ap.add_argument("--start", action="store_true")
ap.add_argument("--unified", action="store_true",
                help="keep nofx's default unified account (start Shadowbook with --unified-accounts)")
a = ap.parse_args()

if a.generate:
    from eth_account import Account
    k = "0x" + secrets.token_hex(32)
    os.makedirs(os.path.dirname(a.creds), exist_ok=True)
    fd = os.open(a.creds, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    with os.fdopen(fd, "w") as f:
        json.dump({"nofx_user_email": "sb-test-%s@example.invalid" % secrets.token_hex(4),
                   "nofx_user_password": secrets.token_urlsafe(18) + "A1!",
                   "hl_private_key": k, "hl_address": Account.from_key(k).address}, f, indent=1)
c = json.load(open(a.creds))
TOK = None


def call(m, p, body=None):
    h = {"Content-Type": "application/json"}
    if TOK:
        h["Authorization"] = "Bearer " + TOK
    r = urllib.request.Request(a.api + p, data=None if body is None else json.dumps(body).encode(), method=m, headers=h)
    try:
        with urllib.request.urlopen(r, timeout=60) as x:
            return x.status, json.loads(x.read() or b"null")
    except urllib.error.HTTPError as e:
        return e.code, e.read().decode()[:800]


s, r = call("POST", "/login", {"email": c["nofx_user_email"], "password": c["nofx_user_password"]})
if s != 200:
    s, r = call("POST", "/register", {"email": c["nofx_user_email"], "password": c["nofx_user_password"], "lang": "en"})
    print("register", s)
TOK = r["token"]
print("login ok")

print("model", call("PUT", "/models", {"models": {"openai": {"enabled": True, "api_key": "mock-no-real-key",
      "custom_api_url": a.llm_url, "custom_model_name": "mock-trader"}}}))
model_id = next(m["id"] for m in call("GET", "/models")[1] if m["provider"] == "openai")

ex = [e for e in call("GET", "/exchanges")[1] if e.get("exchange_type") == "hyperliquid"]
if not ex:
    print("exchange", call("POST", "/exchanges", {"exchange_type": "hyperliquid", "account_name": "shadowbook-paper",
          "enabled": True, "api_key": c["hl_private_key"], "hyperliquid_wallet_addr": c["hl_address"],
          "hyperliquid_unified_account": a.unified, "hyperliquid_builder_approved": True,
          "testnet": False})[0])
    ex = [e for e in call("GET", "/exchanges")[1] if e.get("exchange_type") == "hyperliquid"]
ex_id = ex[0]["id"]
if not ex[0].get("hyperliquidBuilderApproved") or bool(ex[0].get("hyperliquidUnifiedAccount")) != a.unified:
    # nofx normally sets the builder flag after its wallet-connect flow sends
    # approveBuilderFee to real mainnet; Shadowbook does not need the approval.
    # The create call can store hyperliquid_unified_account=true even when false
    # was sent. Unified mode counts only Spot USDC as equity, which Shadowbook
    # reports only when started with --unified-accounts (then pass --unified).
    print("builder/unified flags", call("PUT", "/exchanges", {"exchanges": {ex_id: {"enabled": True,
          "api_key": c["hl_private_key"], "hyperliquid_wallet_addr": c["hl_address"],
          "hyperliquid_unified_account": a.unified, "hyperliquid_builder_approved": True}}})[0])

st = [x for x in call("GET", "/strategies")[1]["strategies"] if x["name"] == "shadowbook-btc"]
if not st:
    cfg = call("GET", "/strategies/default-config")[1]
    cs = cfg["ai_config"]["coin_source"] if "ai_config" in cfg else cfg["coin_source"]
    cs.update({"source_type": "static", "static_coins": ["BTCUSDT"]})
    print("strategy", call("POST", "/strategies", {"name": "shadowbook-btc", "lang": "en", "config": cfg})[0])
    st = [x for x in call("GET", "/strategies")[1]["strategies"] if x["name"] == "shadowbook-btc"]
st_id = st[0]["id"]

tr = [t for t in (call("GET", "/my-traders")[1] or []) if t.get("trader_name", t.get("name")) == "sb-nofx"]
if not tr:
    s, r = call("POST", "/traders", {"name": "sb-nofx", "ai_model_id": model_id, "exchange_id": ex_id,
                                     "strategy_id": st_id, "scan_interval_minutes": 3})
    print("trader", s, r if s != 200 else "")
    tr = [t for t in (call("GET", "/my-traders")[1] or []) if t.get("trader_name", t.get("name")) == "sb-nofx"]
tid = tr[0].get("trader_id") or tr[0].get("id")
print("trader id", tid)
print("preflight", json.dumps(call("GET", "/traders/%s/preflight" % tid)[1])[:1500])
if a.start:
    s, r = call("POST", "/traders/%s/start" % tid)
    if s != 200:
        print("start", s, r)
        s, r = call("POST", "/traders/%s/start?force=true" % tid)
    print("start", s, r)
