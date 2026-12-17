"""Clients of the official ``hyperliquid-python-sdk`` pointed at a Shadowbook server."""

from __future__ import annotations

from typing import Any, NamedTuple


class Clients(NamedTuple):
    """What :func:`clients` returns. Unpacks as ``info, exchange, wallet, address``."""

    info: Any  # hyperliquid.info.Info
    exchange: Any  # hyperliquid.exchange.Exchange
    wallet: Any  # eth_account.signers.local.LocalAccount
    address: str  # the account to read: account_address if given, else the wallet's


def clients(
    url: str,
    wallet: Any = None,
    *,
    websocket: bool = False,
    account_address: str | None = None,
    **sdk_options: Any,
) -> Clients:
    """Builds ``Info`` and ``Exchange`` from the official Python SDK for the server at ``url``.

    ``wallet`` is a private key (hex string), an ``eth_account`` account, or ``None`` for a
    new throwaway key; Shadowbook gives a new address a paper account on first use.
    ``websocket=True`` makes ``info`` open the websocket so ``info.subscribe`` works; call
    ``info.disconnect_websocket()`` when done. ``account_address`` is the master account when
    ``wallet`` is an agent (API) wallet. Other keyword arguments (``perp_dexs``, ``meta``,
    ``spot_meta``, ``vault_address``, ``timeout``) go to both SDK constructors that take them.

    Needs the SDK: ``pip install "shadowbook[hyperliquid]"``.
    """
    try:
        from eth_account import Account
        from hyperliquid.exchange import Exchange
        from hyperliquid.info import Info
    except ImportError as e:
        raise ImportError(
            "shadowbook.clients() needs the official SDK: "
            'pip install "shadowbook[hyperliquid]" (or pip install hyperliquid-python-sdk)'
        ) from e

    if wallet is None:
        wallet = Account.create()
    elif isinstance(wallet, (str, bytes)):
        wallet = Account.from_key(wallet)
    exchange = Exchange(wallet, url, account_address=account_address, **sdk_options)
    if websocket:
        info_options = {k: v for k, v in sdk_options.items() if k != "vault_address"}
        info = Info(url, skip_ws=False, **info_options)
    else:
        info = exchange.info
    return Clients(info, exchange, wallet, account_address or wallet.address)
