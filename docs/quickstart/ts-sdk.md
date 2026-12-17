# Quickstart: TypeScript SDK (nktkas)

[@nktkas/hyperliquid](https://github.com/nktkas/hyperliquid) needs no patch: give both transports Shadowbook's URLs and `isTestnet: true`.

Verified 2026-11-21 with `@nktkas/hyperliquid` 0.33.3 and Node 24 against live mainnet data: `tools/compat/ts-sdk/flow.mjs` passes 31/31 steps (HTTP and websocket transports, orders, modify, cancel by oid and cloid, `scheduleCancel`, leverage, an IOC fill sent as a websocket `post`, a user-signed transfer, an agent wallet, fills and history, and seven subscriptions), and `subs.mjs` gets data on 25 of the SDK's 28 subscriptions. Re-run 2026-12-16 with the same versions: `flow.mjs` 31/31; `subs.mjs` 24 of 28 within its 6 s (`orderUpdates`, `userEvents`, `notification` and `outcomeMetaUpdates` send only on an event, and subs.mjs places no order). A 25-minute maker strategy on BTC, ETH and SOL with `InfoClient`, `ExchangeClient` and `SubscriptionClient` all on one `WebSocketTransport` (287 fills) got every fill on `userFills` and an `orderUpdates` frame for every filled order, and fills and fees summed to `accountValue` exactly.

## 1. Start Shadowbook

```sh
pip install shadowbook        # or: cargo install shadowbook, or a release binary (see the README)
shadowbook serve              # live mainnet data on http://127.0.0.1:3001
```

## 2. Point the SDK at it

`npm install @nktkas/hyperliquid viem` in your project; the snippets use top-level `await`, so save them as an ES module (`.mjs`, or `.mts` on Node 24).

```ts
import { ExchangeClient, HttpTransport, InfoClient, SubscriptionClient, WebSocketTransport } from "@nktkas/hyperliquid";
import { generatePrivateKey, privateKeyToAccount } from "viem/accounts";

const wallet = privateKeyToAccount(generatePrivateKey()); // throwaway paper key
const http = new HttpTransport({ isTestnet: true, apiUrl: "http://localhost:3001" });
const ws = new WebSocketTransport({ isTestnet: true, url: "ws://localhost:3001/ws" });

const info = new InfoClient({ transport: http });
const exchange = new ExchangeClient({ transport: http, wallet });
const subs = new SubscriptionClient({ transport: ws });
```

`isTestnet: true` makes the SDK sign for testnet, which Shadowbook expects by default. With `isTestnet: false`, start the server with `--default-source mainnet`. A new address gets 10000 USDC on its first signed action or balance read.

`InfoClient` and `ExchangeClient` also work over the `WebSocketTransport` (requests go as websocket `post` frames).

## 3. Trade

```ts
const mid = Number((await info.allMids())["BTC"]);
const r = await exchange.order({
  orders: [{ a: 0, b: true, p: String(Math.round(mid * 0.99)), s: "0.001", r: false, t: { limit: { tif: "Gtc" } } }],
  grouping: "na",
});
await subs.orderUpdates({ user: wallet.address }, (updates) => console.log(updates));
```

## Subscriptions

Served: everything. `outcomeMetaUpdates` is acknowledged and stays quiet on a live server (mainnet sent nothing on it in a 90 s probe); a replay answers it, `fastAssetCtxs` and `allDexsAssetCtxs` with an `Invalid subscription` error frame. `fastAssetCtxs` and `allDexsAssetCtxs` relay mainnet's own streams (see `docs/spec/websocket.md` 5.20). The TWAP channels (`twapStates`, `userTwapHistory`, `userTwapSliceFills`) snapshot and stream the account's TWAPs (`docs/spec/trading-rules.md`). `allMids` pushes on a shared 12 s clock as mainnet does, so the first frame can take up to 12 s.

## 4. Check it

From a checkout of the repository:

```sh
cd tools/compat/ts-sdk && npm install && node flow.mjs http://localhost:3001 && node subs.mjs http://localhost:3001
```
