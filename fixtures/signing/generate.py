"""Regenerates the signing test vectors in this directory.

Runs fully offline. It imports ONLY the signing helpers of the official
hyperliquid-python-sdk (hyperliquid/utils/signing.py and types.py) and calls them
with fixed inputs. Actions are constructed exactly the way hyperliquid/exchange.py
constructs them (same key order), without instantiating Exchange (which would need
the network).

Usage:
    git clone https://github.com/hyperliquid-dex/hyperliquid-python-sdk
    python -m venv venv && venv/bin/pip install eth-account msgpack eth-utils
    PYTHONPATH=hyperliquid-python-sdk venv/bin/python generate.py <output-dir>

Generated against hyperliquid-python-sdk commit
2fdb18f9517675ea03695a0962bd19eece9c83f0 (v0.24.0), eth-account 0.14.0.
"""

import copy
import json
import os
import sys

import msgpack
from eth_account import Account
from eth_account.messages import encode_typed_data
from eth_utils import keccak, to_hex

from hyperliquid.utils import signing as s
from hyperliquid.utils.types import Cloid

SDK_COMMIT = "2fdb18f9517675ea03695a0962bd19eece9c83f0"

# Throwaway keys that are published in the official SDK test suites. Never fund them.
# python-sdk tests/signing_test.py
USER_KEY = "0x0123456789012345678901234567890123456789012345678901234567890123"
# rust-sdk src/signature/create_signature.rs
AGENT_KEY = "0xe908f86dbb4d55ac876378565aafeabc187f6690f046459397b17d9b9a19688e"

user = Account.from_key(USER_KEY)
agent = Account.from_key(AGENT_KEY)

VAULT = "0x1719884eb866cb12b2287399b15f7db5e7d775ea"  # from python-sdk tests
BUILDER = "0x8c967e73e7b15087c42a10d344cff4c96d877f1d"  # from python-sdk examples/basic_builder_fee.py
NONCE = 1795215440760


def pad32(h):
    return "0x" + h[2:].rjust(64, "0")


def digest_parts(data):
    msg = encode_typed_data(full_message=data)
    domain_separator = msg.header
    struct_hash = msg.body
    digest = keccak(b"\x19\x01" + domain_separator + struct_hash)
    return msg, to_hex(domain_separator), to_hex(struct_hash), to_hex(digest)


def sig_block(wallet, data, sig):
    msg, dom, struct, digest = digest_parts(data)
    recovered = Account.recover_message(msg, vrs=[sig["v"], sig["r"], sig["s"]])
    assert recovered == wallet.address, (recovered, wallet.address)
    return {
        "domainSeparator": dom,
        "structHash": struct,
        "signingDigest": digest,
        # exactly what the SDK puts on the wire: r and s are NOT zero padded
        "signature": sig,
        "r32": pad32(sig["r"]),
        "s32": pad32(sig["s"]),
        "v": sig["v"],
        "recoveredAddress": recovered,
        "recoveredAddressLower": recovered.lower(),
    }


def l1_vector(name, action, *, wallet=user, nonce=NONCE, vault=None, expires=None, note=None, origin="python-sdk"):
    packed = msgpack.packb(action)
    preimage = packed + nonce.to_bytes(8, "big")
    if vault is None:
        preimage += b"\x00"
    else:
        preimage += b"\x01" + bytes.fromhex(vault[2:])
    if expires is not None:
        preimage += b"\x00" + expires.to_bytes(8, "big")
    h = s.action_hash(action, vault, nonce, expires)
    assert h == keccak(preimage)
    out = {
        "name": name,
        "scheme": "l1",
        "origin": origin,
        "privateKey": wallet.key.hex() if wallet.key.hex().startswith("0x") else "0x" + wallet.key.hex(),
        "signerAddress": wallet.address,
        "action": action,
        "nonce": nonce,
        "vaultAddress": vault,
        "expiresAfter": expires,
        "actionMsgpack": to_hex(packed),
        "hashPreimage": to_hex(preimage),
        "actionHash": to_hex(h),
    }
    if note:
        out["note"] = note
    for net, is_mainnet in (("mainnet", True), ("testnet", False)):
        sig = s.sign_l1_action(wallet, action, vault, nonce, expires, is_mainnet)
        phantom = s.construct_phantom_agent(h, is_mainnet)
        data = s.l1_payload(phantom)
        rec = s.recover_agent_or_user_from_l1_action(action, sig, vault, nonce, expires, is_mainnet)
        assert rec == wallet.address
        blk = sig_block(wallet, data, sig)
        blk["source"] = phantom["source"]
        out[net] = blk
    return out


def user_vector(name, action, sign_fn, types, primary_type, *, wallet=user, nonce, post_mutation=None, note=None):
    """action is the dict as built by exchange.py BEFORE signing; sign_fn mutates it like the SDK does."""
    out = {
        "name": name,
        "scheme": "userSigned",
        "origin": "python-sdk",
        "privateKey": USER_KEY,
        "signerAddress": wallet.address,
        "primaryType": primary_type,
        "eip712Types": types,
        "nonce": nonce,
        "vaultAddress": None,
        "expiresAfter": None,
    }
    if note:
        out["note"] = note
    for net, is_mainnet in (("mainnet", True), ("testnet", False)):
        a = copy.deepcopy(action)
        sig = sign_fn(wallet, a, is_mainnet)  # adds signatureChainId + hyperliquidChain
        data = s.user_signed_payload(primary_type, types, a)
        blk = sig_block(wallet, data, sig)
        rec = s.recover_user_from_user_signed_action(copy.deepcopy(a), sig, types, primary_type, is_mainnet)
        assert rec == wallet.address
        signed_message = {t["name"]: a[t["name"]] for t in types}
        wire = copy.deepcopy(a)
        if post_mutation:
            post_mutation(wire)
        blk["hyperliquidChain"] = a["hyperliquidChain"]
        blk["signatureChainId"] = a["signatureChainId"]
        blk["signedMessage"] = signed_message
        blk["action"] = wire  # exactly what is POSTed as "action"
        out[net] = blk
    return out


def order_wire(asset, is_buy, sz, px, order_type, reduce_only=False, cloid=None):
    req = {
        "coin": "x",
        "is_buy": is_buy,
        "sz": sz,
        "limit_px": px,
        "order_type": order_type,
        "reduce_only": reduce_only,
    }
    if cloid is not None:
        req["cloid"] = Cloid.from_str(cloid)
    return s.order_request_to_order_wire(req, asset)


GTC = {"limit": {"tif": "Gtc"}}
IOC = {"limit": {"tif": "Ioc"}}
ALO = {"limit": {"tif": "Alo"}}
CLOID1 = "0x00000000000000000000000000000001"
CLOID2 = "0x1234567890abcdef1234567890abcdef"

l1 = []

# --- vectors that reproduce the SDK's own unit tests (cross-checked below) ---
a = s.order_wires_to_order_action([order_wire(1, True, 100, 100, GTC)])
v = l1_vector("order_gtc_sdk_test", a, nonce=0, note="Reproduces python-sdk test_l1_action_signing_order_matches")
assert v["mainnet"]["signature"] == {
    "r": "0xd65369825a9df5d80099e513cce430311d7d26ddf477f5b3a33d2806b100d78e",
    "s": "0x2b54116ff64054968aa237c20ca9ff68000f977c93289157748a3162b6ea940e",
    "v": 28,
}
assert v["testnet"]["signature"]["r"] == "0x82b2ba28e76b3d761093aaded1b1cdad4960b3af30212b343fb2e6cdfa4e3d54"
l1.append(v)

a = s.order_wires_to_order_action([order_wire(1, True, 100, 100, GTC, cloid=CLOID1)])
v = l1_vector(
    "order_gtc_with_cloid_sdk_test",
    a,
    nonce=0,
    note="Reproduces python-sdk test_l1_action_signing_order_with_cloid_matches. mainnet r has a leading zero nibble: the wire r is 63 hex digits.",
)
assert v["mainnet"]["signature"]["r"] == "0x41ae18e8239a56cacbc5dad94d45d0b747e5da11ad564077fcac71277a946e3"
l1.append(v)

a = s.order_wires_to_order_action(
    [order_wire(1, True, 100, 100, {"trigger": {"triggerPx": 103, "isMarket": True, "tpsl": "sl"}})]
)
v = l1_vector("order_trigger_sl_market_sdk_test", a, nonce=0, note="Reproduces python-sdk test_l1_action_signing_tpsl_order_matches")
assert v["mainnet"]["signature"]["r"] == "0x98343f2b5ae8e26bb2587daad3863bc70d8792b09af1841b6fdd530a2065a3f9"
l1.append(v)

a = {"type": "dummy", "num": s.float_to_int_for_hashing(1000)}
v = l1_vector("dummy_with_vault_sdk_test", a, nonce=0, vault=VAULT, note="Reproduces python-sdk test_l1_action_signing_matches_with_vault")
assert v["mainnet"]["signature"]["r"] == "0x3c548db75e479f8012acf3000ca3a6b05606bc2ec0c29c50c515066a326239"
l1.append(v)

a = {"type": "scheduleCancel"}
v = l1_vector("schedule_cancel_unset_sdk_test", a, nonce=0, note="Reproduces python-sdk test_schedule_cancel_action (no time)")
assert v["mainnet"]["signature"]["r"] == "0x6cdfb286702f5917e76cd9b3b8bf678fcc49aec194c02a73e6d4f16891195df9"
l1.append(v)

a = {"type": "scheduleCancel", "time": 123456789}
v = l1_vector("schedule_cancel_time_sdk_test", a, nonce=0, note="Reproduces python-sdk test_schedule_cancel_action (with time)")
assert v["mainnet"]["signature"]["r"] == "0x609cb20c737945d070716dcc696ba030e9976fcf5edad87afa7d877493109d55"
l1.append(v)

# --- realistic orders ---
l1.append(l1_vector("order_ioc_market_style", s.order_wires_to_order_action([order_wire(0, True, 0.001, 62083.0, IOC)]),
                    note="What market_open() sends: an aggressive Ioc limit. limit_px 62083.0 -> wire '62083'."))
l1.append(l1_vector("order_alo_sell_reduce_only", s.order_wires_to_order_action([order_wire(4, False, 0.0147, 1670.1, ALO, reduce_only=True)])))
l1.append(l1_vector("order_gtc_with_cloid", s.order_wires_to_order_action([order_wire(0, True, 0.001, 50000, GTC, cloid=CLOID2)])))
builder = {"b": BUILDER.lower(), "f": 10}
l1.append(l1_vector("order_with_builder", s.order_wires_to_order_action([order_wire(0, True, 0.001, 50000, GTC)], builder),
                    note="builder.f = 10 means 1 bp. SDK lowercases builder.b before signing."))
l1.append(l1_vector("order_with_builder_and_cloid", s.order_wires_to_order_action([order_wire(0, True, 0.001, 50000, GTC, cloid=CLOID2)], builder)))
l1.append(l1_vector("order_signed_by_agent", s.order_wires_to_order_action([order_wire(0, True, 0.001, 50000, GTC)]), wallet=agent,
                    note="Signed by an API (agent) wallet. Recovered address is the AGENT; the server must map it to its master account."))
l1.append(l1_vector("order_with_vault_address", s.order_wires_to_order_action([order_wire(0, True, 0.001, 50000, GTC)]), vault=VAULT))
l1.append(l1_vector("order_with_expires_after", s.order_wires_to_order_action([order_wire(0, True, 0.001, 50000, GTC)]), expires=NONCE + 60_000))
l1.append(l1_vector("order_with_vault_and_expires_after", s.order_wires_to_order_action([order_wire(0, True, 0.001, 50000, GTC)]), vault=VAULT, expires=NONCE + 60_000))
l1.append(l1_vector(
    "order_bulk_normal_tpsl",
    s.order_wires_to_order_action(
        [
            order_wire(0, True, 0.001, 50000, GTC),
            order_wire(0, False, 0.001, 55000, {"trigger": {"triggerPx": 55000, "isMarket": True, "tpsl": "tp"}}, reduce_only=True),
            order_wire(0, False, 0.001, 45000, {"trigger": {"triggerPx": 45000, "isMarket": True, "tpsl": "sl"}}, reduce_only=True),
        ],
        grouping="normalTpsl",
    ),
    note="Parent + TP + SL bracket, as in python-sdk examples/basic_tpsl.py. Trigger key order on the wire is isMarket, triggerPx, tpsl.",
))
l1.append(l1_vector(
    "order_position_tpsl",
    s.order_wires_to_order_action(
        [order_wire(0, False, 0, 45000, {"trigger": {"triggerPx": 45000.5, "isMarket": False, "tpsl": "sl"}}, reduce_only=True)],
        grouping="positionTpsl",
    ),
    note="Position TP/SL: size 0 -> wire '0'.",
))

# --- cancels ---
l1.append(l1_vector("cancel", {"type": "cancel", "cancels": [{"a": 0, "o": 612015280901}]}))
l1.append(l1_vector("cancel_bulk", {"type": "cancel", "cancels": [{"a": 0, "o": 77738308}, {"a": 10000, "o": 77738309}, {"a": 110000, "o": 4294967296}]},
                    note="oids exercising msgpack uint32 / uint64 encodings; asset ids for perp, spot and builder-deployed perp."))
l1.append(l1_vector("cancel_by_cloid", {"type": "cancelByCloid", "cancels": [{"asset": 0, "cloid": Cloid.from_str(CLOID2).to_raw()}]},
                    note="Note the long key names asset/cloid here versus a/o in cancel."))

# --- modify ---
l1.append(l1_vector("batch_modify_by_oid", {"type": "batchModify", "modifies": [{"oid": 612015280901, "order": order_wire(0, True, 0.002, 50100, GTC)}]},
                    note="What python-sdk modify_order()/bulk_modify_orders_new() sends. The SDK never sends type 'modify'."))
l1.append(l1_vector("batch_modify_by_cloid", {"type": "batchModify", "modifies": [{"oid": Cloid.from_str(CLOID2).to_raw(), "order": order_wire(0, True, 0.002, 50100, GTC, cloid=CLOID2)}]},
                    note="oid may be a cloid hex string."))
l1.append(l1_vector("modify_single", {"type": "modify", "oid": 612015280901, "order": order_wire(0, True, 0.002, 50100, GTC)},
                    origin="docs", note="Shape taken from the docs (exchange-endpoint#modify-an-order); no official SDK emits it, so the key order type/oid/order is UNVERIFIED against the real server. The hash is what action_hash() yields for this key order."))

# --- account settings ---
l1.append(l1_vector("update_leverage_cross", {"type": "updateLeverage", "asset": 0, "isCross": True, "leverage": 20}))
l1.append(l1_vector("update_leverage_isolated", {"type": "updateLeverage", "asset": 4, "isCross": False, "leverage": 3}))
l1.append(l1_vector("update_isolated_margin_add", {"type": "updateIsolatedMargin", "asset": 0, "isBuy": True, "ntli": s.float_to_usd_int(1.5)},
                    note="ntli is USD * 1e6 as an integer (1.5 USD -> 1500000)."))
l1.append(l1_vector("update_isolated_margin_remove", {"type": "updateIsolatedMargin", "asset": 0, "isBuy": True, "ntli": s.float_to_usd_int(-2)},
                    note="Negative ntli removes margin; msgpack encodes it as a signed int."))
l1.append(l1_vector("schedule_cancel_time", {"type": "scheduleCancel", "time": NONCE + 10_000}))
l1.append(l1_vector("schedule_cancel_unset", {"type": "scheduleCancel"}))
l1.append(l1_vector("noop", {"type": "noop"}))
l1.append(l1_vector("set_referrer", {"type": "setReferrer", "code": "TESTCODE"}))

# --- user-signed actions ---
us = []
AGENT_TYPES = [
    {"name": "hyperliquidChain", "type": "string"},
    {"name": "agentAddress", "type": "address"},
    {"name": "agentName", "type": "string"},
    {"name": "nonce", "type": "uint64"},
]
BUILDER_TYPES = [
    {"name": "hyperliquidChain", "type": "string"},
    {"name": "maxFeeRate", "type": "string"},
    {"name": "builder", "type": "address"},
    {"name": "nonce", "type": "uint64"},
]

us.append(user_vector(
    "approve_agent_named",
    {"type": "approveAgent", "agentAddress": agent.address, "agentName": "shadowbook", "nonce": NONCE},
    s.sign_agent, AGENT_TYPES, "HyperliquidTransaction:ApproveAgent", nonce=NONCE,
    note="agentAddress is sent checksummed by the SDK (account.address).",
))
us.append(user_vector(
    "approve_agent_unnamed",
    {"type": "approveAgent", "agentAddress": agent.address, "agentName": "", "nonce": NONCE},
    s.sign_agent, AGENT_TYPES, "HyperliquidTransaction:ApproveAgent", nonce=NONCE,
    post_mutation=lambda a: a.pop("agentName"),
    note="python-sdk approve_agent(name=None): signed with agentName '' and then the agentName key is DELETED from the posted action. The server must treat a missing agentName as the empty string when verifying.",
))
us.append(user_vector(
    "approve_agent_named_valid_until",
    {"type": "approveAgent", "agentAddress": agent.address, "agentName": "shadowbook valid_until 1800000000000", "nonce": NONCE},
    s.sign_agent, AGENT_TYPES, "HyperliquidTransaction:ApproveAgent", nonce=NONCE,
    note="Expiry is encoded inside agentName per docs ('valid_until {timestamp}' appended after the name).",
))
us.append(user_vector(
    "approve_builder_fee",
    {"maxFeeRate": "0.001%", "builder": BUILDER, "nonce": NONCE, "type": "approveBuilderFee"},
    s.sign_approve_builder_fee, BUILDER_TYPES, "HyperliquidTransaction:ApproveBuilderFee", nonce=NONCE,
))
us.append(user_vector(
    "usd_class_transfer_to_perp",
    {"type": "usdClassTransfer", "amount": str(100.0), "toPerp": True, "nonce": NONCE},
    s.sign_usd_class_transfer_action, s.USD_CLASS_TRANSFER_SIGN_TYPES, "HyperliquidTransaction:UsdClassTransfer", nonce=NONCE,
    note="python-sdk uses str(amount) for a float, so 100.0 is sent as '100.0' (NOT normalised like order px/sz).",
))
us.append(user_vector(
    "usd_class_transfer_to_spot_subaccount",
    {"type": "usdClassTransfer", "amount": str(25.5) + f" subaccount:{VAULT}", "toPerp": False, "nonce": NONCE},
    s.sign_usd_class_transfer_action, s.USD_CLASS_TRANSFER_SIGN_TYPES, "HyperliquidTransaction:UsdClassTransfer", nonce=NONCE,
    note="With vault_address set the SDK appends ' subaccount:<addr>' to amount and posts vaultAddress null.",
))
v = user_vector(
    "usd_send_sdk_test",
    {"destination": "0x5e9ee1089755c3435139848e47e6635505d5a13a", "amount": "1", "time": 1687816341423, "type": "usdSend"},
    s.sign_usd_transfer_action, s.USD_SEND_SIGN_TYPES, "HyperliquidTransaction:UsdSend", nonce=1687816341423,
    note="Reproduces python-sdk test_sign_usd_transfer_action (testnet).",
)
assert v["testnet"]["signature"]["r"] == "0x637b37dd731507cdd24f46532ca8ba6eec616952c56218baeff04144e4a77073"
us.append(v)
v = user_vector(
    "withdraw3_sdk_test",
    {"destination": "0x5e9ee1089755c3435139848e47e6635505d5a13a", "amount": "1", "time": 1687816341423, "type": "withdraw3"},
    s.sign_withdraw_from_bridge_action, s.WITHDRAW_SIGN_TYPES, "HyperliquidTransaction:Withdraw", nonce=1687816341423,
    note="Reproduces python-sdk test_sign_withdraw_from_bridge_action (testnet). Primary type is 'Withdraw', action type is 'withdraw3'.",
)
assert v["testnet"]["signature"]["r"] == "0x8363524c799e90ce9bc41022f7c39b4e9bdba786e5f9c72b20e43e1462c37cf9"
us.append(v)


# a non-SDK signatureChainId (what browser wallets on Arbitrum send), signed through the same SDK primitives
def sign_agent_arbitrum(wallet, action, is_mainnet):
    action["signatureChainId"] = "0xa4b1"
    action["hyperliquidChain"] = "Mainnet" if is_mainnet else "Testnet"
    return s.sign_inner(wallet, s.user_signed_payload("HyperliquidTransaction:ApproveAgent", AGENT_TYPES, action))


us.append(user_vector(
    "approve_agent_signature_chain_arbitrum",
    {"type": "approveAgent", "agentAddress": agent.address.lower(), "agentName": "shadowbook", "nonce": NONCE},
    sign_agent_arbitrum, AGENT_TYPES, "HyperliquidTransaction:ApproveAgent", nonce=NONCE,
    note="signatureChainId 0xa4b1 (42161) instead of the SDK's 0x66eee (421614): the EIP-712 domain chainId must be read from the action. Built with the SDK's user_signed_payload/sign_inner.",
))

# --- float_to_wire ---
ftw_ok = [0, -0.0, 1, 100, 100.0, 1670.1, 0.0147, 62083.0, 0.00001231, 1e-8, 123456.0, 0.1 + 0.2, 1234.5, 0.5, 1e7, 87654321.12345678, 3.0e-5, 45000.5, -1.5]
ftw_err = [0.000000001234, 1.000000001, 0.123456789]
ftw = {"ok": [], "raises": []}
for x in ftw_ok:
    ftw["ok"].append({"input": repr(float(x)), "wire": s.float_to_wire(x)})
for x in ftw_err:
    try:
        s.float_to_wire(x)
        raise AssertionError(x)
    except ValueError as e:
        ftw["raises"].append({"input": repr(float(x)), "error": str(e.args[0])})

meta = {
    "generator": "fixtures/signing/generate.py",
    "sdk": "hyperliquid-python-sdk",
    "sdkCommit": SDK_COMMIT,
    "keys": {
        "user": {"privateKey": USER_KEY, "address": user.address, "source": "python-sdk tests/signing_test.py"},
        "agent": {"privateKey": AGENT_KEY, "address": agent.address, "source": "rust-sdk src/signature/create_signature.rs tests"},
    },
    "l1Domain": s.l1_payload({"source": "a", "connectionId": b""})["domain"],
    "l1Types": s.l1_payload({"source": "a", "connectionId": b""})["types"],
    "userSignedDomainTemplate": {"name": "HyperliquidSignTransaction", "version": "1", "chainId": "int(action.signatureChainId, 16)", "verifyingContract": "0x0000000000000000000000000000000000000000"},
}

out_dir = sys.argv[1] if len(sys.argv) > 1 else os.path.dirname(os.path.abspath(__file__))
for fname, payload in (
    ("l1_actions.json", {"meta": meta, "vectors": l1}),
    ("user_signed_actions.json", {"meta": meta, "vectors": us}),
    ("float_to_wire.json", {"meta": {k: meta[k] for k in ("generator", "sdk", "sdkCommit")}, **ftw}),
):
    with open(os.path.join(out_dir, fname), "w") as f:
        json.dump(payload, f, indent=2)
        f.write("\n")
    print("wrote", fname, len(payload.get("vectors", payload.get("ok"))))
