# Quickstart: nofx

[nofx](https://github.com/NoFxAiOS/nofx) hardcodes Hyperliquid's API host, so it needs a 3-line patch that reads the URL from `NOFX_HYPERLIQUID_API_URL`, plus two settings in its own database. Shadowbook ships the patch file and a Docker setup that does all of it, with a scripted stand-in LLM so no model key is needed.

**Not re-run for this page.** The steps below are the ones from the 2026-11-21 compat run in [docs/compat/nofx.md](../compat/nofx.md) (nofx `65e9037b`): three traders over about two hours, 1275 requests, all answered with HTTP 200, take-profit, stop-loss and manual close all exercised. nofx is AGPL; nothing from it is vendored here, only a patch to apply to your own checkout.

You need Docker (Docker Desktop on macOS), Python 3 and `eth-account` (`uv run --with eth-account ...` works too).

## 1. Start Shadowbook

```sh
git clone https://github.com/DevSingh05/Shadowbook && cd Shadowbook   # the patch and run.sh below are in the repository
pip install shadowbook           # or: cargo install shadowbook, a release binary, or tools/install.sh to build from source
shadowbook serve                 # live data on http://127.0.0.1:3001, default --default-source testnet
```

Keep the default `--default-source testnet`: once its URL is not the mainnet constant, nofx's Go SDK signs as testnet.

## 2. Build, start and configure nofx

```sh
tools/compat/nofx/run.sh build   # clone nofx @65e9037b, apply the URL patch, build the backend image
tools/compat/nofx/run.sh up      # write nofx secrets to .research/nofx/.env, start the containers
tools/compat/nofx/run.sh setup   # throwaway key, user, mock model, Hyperliquid exchange, BTC strategy, start the trader
```

`setup` sets the two nofx-side flags it needs: `hyperliquid_builder_approved: true` (nofx's preflight refuses to start without it) and `hyperliquid_unified_account: false`. To keep nofx's default unified mode instead, start Shadowbook with `shadowbook serve --unified-accounts`: new accounts are then unified and nofx finds its USDC on the spot side, as on mainnet.

## 3. Watch it

```sh
docker logs -f sbnofx-backend    # nofx's AI cycles
shadowbook scope --live          # the trades as Shadowbook records them
```

The nofx UI is at http://127.0.0.1:13000 and its API at http://127.0.0.1:18080/api. To force the stop-loss, push the mark price through Shadowbook's admin API:

```sh
curl -XPOST 127.0.0.1:3001/shadowbook/mark -H 'content-type: application/json' -d '{"coin":"BTC","markPx":"55900"}'
```

Stop with `tools/compat/nofx/run.sh down`.

## Your own nofx

1. Apply `tools/compat/nofx/nofx-hyperliquid-url.patch` to your nofx checkout (`git apply`).
2. Run the backend with `NOFX_HYPERLIQUID_API_URL=http://127.0.0.1:3001` (natively) or `http://host.docker.internal:3001` (from a container).
3. Make sure the exchange entry has `hyperliquid_builder_approved: true` and `hyperliquid_unified_account: false`; check with `GET /api/exchanges` and fix with `PUT /api/exchanges`.

Shadowbook funds the address with 10000 USDC on nofx's first balance read, so no admin call is needed. Limits from the compat run: HIP-3 (`xyz` dex) paths in nofx still hardcode mainnet, so trade core perps only; nofx's own throttle blocks AI closes in the first 90 minutes unless PnL is far from entry. Details and the full request table: [docs/compat/nofx.md](../compat/nofx.md).
