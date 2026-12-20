# Client compatibility

What "change one URL and your existing bot works unmodified" actually requires, client by client.

Status: research notes, 2026-11-20. Every statement is from reading client source at the pinned commits below or from a live read-only request to `https://api.hyperliquid.xyz` on that date. Anything not checked directly is marked **UNVERIFIED**. No client was executed against a mirror; "works" below means "the source shows no obstacle", not "tested".

## 0. Sources and pins

| Client | Repo | Commit (date) | Version |
|---|---|---|---|
| Python SDK | hyperliquid-dex/hyperliquid-python-sdk | `2fdb18f` (2026-06-04) | - |
| Rust SDK | hyperliquid-dex/hyperliquid-rust-sdk | `aac7558` (2025-10-20) | 0.6.0 |
| nktkas TS SDK | nktkas/hyperliquid | `db80d59` (2026-08-02) | 0.33.3 |
| ccxt | ccxt/ccxt, `ts/src/hyperliquid.ts`, `ts/src/pro/hyperliquid.ts` | `d49e7aa` (2026-11-20) | - |
| Hummingbot | hummingbot/hummingbot, `connector/derivative/hyperliquid_perpetual/` | `3351ada` (2026-11-18) | - |
| nofx | NoFxAiOS/nofx (branch `dev`), `trader/hyperliquid/` | `65e9037` (2026-11-04) | - |
| go-hyperliquid (nofx's SDK) | sonirico/go-hyperliquid | tag `v0.36.0` (`1d712cd`) | 0.36.0 |

nofx is AGPL: behaviour is described here, no code is copied. nofx does not talk to Hyperliquid directly for trading; it goes through the third-party Go SDK `sonirico/go-hyperliquid` (pinned in nofx `go.mod:20`), so that SDK is documented too.

File references are `path:line` relative to each repo root at the pinned commit.

## 1. Headline findings

1. **Only three of six clients take a URL at all.** Python SDK, nktkas and ccxt accept an arbitrary base URL. The Rust SDK takes an enum with exactly three values (mainnet, testnet, `http://localhost:3001`). Hummingbot and nofx hardcode the hostnames and need a source patch or DNS+TLS interception.
2. **A custom URL silently changes what gets signed.** The Python SDK, the Rust SDK, go-hyperliquid and Hummingbot decide "mainnet vs testnet" by comparing the base URL to the literal mainnet URL. Pointed at a mirror they sign as **testnet** (`source: "b"`, `hyperliquidChain: "Testnet"`). nktkas and ccxt use a separate flag and keep signing as **mainnet** (`"a"`, `"Mainnet"`). Shadowbook must accept both on the same listener and cannot tell them apart from the request body for L1 actions.
3. **`http://localhost:3001` is the de-facto local URL.** It is a named constant in the Python SDK, the Rust SDK and go-hyperliquid. It is the only non-production URL the Rust SDK can reach. Shadowbook's default bind should be `127.0.0.1:3001`.
4. **Three clients attach a builder fee to every order** (ccxt, Hummingbot, nofx), and ccxt sends two unsolicited signed actions (`approveBuilderFee`, `setReferrer`) the first time credentials are used. A mirror that rejects builders the way mainnet does for unapproved ones breaks nofx outright.
5. **Agent (API) wallets are checked client-side** through `/info extraAgents` by nofx and Hummingbot before any order is sent. A mirror needs a way to register an agent without the Hyperliquid web UI.
6. **Strictly typed clients fail on missing fields**, not on wrong values: go-hyperliquid panics/errs if `meta.marginTables` is absent; the Rust SDK fails deserialization if `position.cumFunding`, `position.maxLeverage`, `fill.feeToken`, `fill.tid` etc. are absent; Hummingbot does `markPx.split('.')[1]` and crashes on a price string with no decimal point.

## 2. Per-client detail

Legend for signing: **L1 action** = phantom-agent EIP-712 over `keccak(msgpack(action) ‖ nonce ‖ vault ‖ expiresAfter)`, domain `{name:"Exchange", version:"1", chainId:1337, verifyingContract:0x0}`, message `{source, connectionId}`. **User-signed action** = EIP-712 over the action fields themselves, domain `{name:"HyperliquidSignTransaction", version:"1", chainId:<signatureChainId>, verifyingContract:0x0}`, with `hyperliquidChain` in the message.

### 2.1 hyperliquid-python-sdk

**URL configuration.** Constructor argument. `Info(base_url=None, skip_ws=False, ...)` and `Exchange(wallet, base_url=None, ...)`; `None` falls back to `MAINNET_API_URL` (`hyperliquid/api.py:14`). Constants (`hyperliquid/utils/constants.py:1-3`): `MAINNET_API_URL = "https://api.hyperliquid.xyz"`, `TESTNET_API_URL = "https://api.hyperliquid-testnet.xyz"`, `LOCAL_API_URL = "http://localhost:3001"`. Requests go to `base_url + "/info"` and `base_url + "/exchange"` (`api.py:21-22`), so a trailing slash on the base URL produces `//info`. A path prefix works.

**WebSocket URL.** Derived, not configurable: `"ws" + base_url[len("http"):] + "/ws"` (`websocket_manager.py:84`). `http://` becomes `ws://`, `https://` becomes `wss://`. The mirror must serve WS at `/ws` on the same host and port as HTTP.

**Mainnet vs testnet for signing.** String equality with the mainnet constant, evaluated at every call: `self.base_url == MAINNET_API_URL` (`exchange.py:181`, `236`, `324`, `352`, `381`, `403`, ... every action). Any other URL, including `LOCAL_API_URL`, signs with `source: "b"` (`utils/signing.py:188-189`) and, for user-signed actions, `hyperliquidChain: "Testnet"`, `signatureChainId: "0x66eee"` (`utils/signing.py:250-251`).

**Startup (constructing `Info`), `info.py:28-71`:**
- Opens the WebSocket immediately unless `skip_ws=True` (`info.py:31-33`). `Exchange` builds its internal `Info` with `skip_ws=True` (`exchange.py:98`).
- `POST /info {"type":"spotMeta"}` (`info.py:35-36`) - reads `tokens[].index`, `tokens[].name`, `tokens[].szDecimals`, `universe[].index`, `universe[].name`, `universe[].tokens` (two-element list) (`info.py:42-56`).
- `POST /info {"type":"meta","dex":""}` (`info.py:66-70`, `289`) - reads `universe[].name`, `universe[].szDecimals` (`info.py:73-78`).
- Only if `perp_dexs` is passed: `{"type":"perpDexs"}` and then `meta` per dex; builder dex offset is `110000 + i*10000` over `perpDexs()[1:]` (`info.py:58-64`).

So constructing `Info` + `Exchange` costs 4 info calls (2x `spotMeta`, 2x `meta`) before anything else.

**Trading loop.**
- `order` / `bulk_orders` -> action `{"type":"order","orders":[...],"grouping":"na"[,"builder":{b,f}]}` (`exchange.py:140-188`, `utils/signing.py:505-527`). Order wire key order is `a,b,p,s,r,t` then `c` only when a cloid is set.
- `market_open` -> `{"type":"allMids","dex":<dex>}` to get a mid (`exchange.py:119-123`), then an IOC limit at 5% slippage rounded to 5 significant figures and `6 - szDecimals` decimals (`exchange.py:130-132`).
- `market_close` -> `{"type":"clearinghouseState","user":..,"dex":..}` (`exchange.py:138`), reads `assetPositions[].position.coin` and `.szi`, then as `market_open` with `reduce_only`.
- `modify_order` sends `batchModify`, not `modify` (`exchange.py:215-243`).
- `cancel` -> `cancel`; `cancel_by_cloid` -> `cancelByCloid` (`exchange.py:300-359`).
- Full method list in the matrix (section 3).

**POST body shape.** Always sends all five keys, with explicit nulls: `{"action","nonce","signature","vaultAddress": null,"expiresAfter": null}` (`exchange.py:101-110`). The mirror must treat `null` and absent identically for `vaultAddress` and `expiresAfter`.

**Signature encoding.** `{"r": to_hex(signed["r"]), "s": to_hex(signed["s"]), "v": signed["v"]}` (`utils/signing.py:452-455`; Hummingbot has the same code at `hyperliquid_perpetual_auth.py:131`). `to_hex` of an integer does not zero-pad (eth-utils behaviour, **UNVERIFIED** by run here), so `r`/`s` can be shorter than 66 characters. The mirror must left-pad.

**WebSocket behaviour** (`websocket_manager.py`):
- Sends `{"method":"ping"}` every 50 s (`:93-98`); expects `{"channel":"pong"}` (`:43-44`).
- Tolerates a plain-text first frame `Websocket connection established.` (`:108-110`). Live mainnet did not send that frame in my test on 2026-11-20; the mirror need not send it.
- Routes incoming messages by a computed identifier, which reads fields the mirror must therefore include: `l2Book` -> `data.coin`; `trades` -> `data[0].coin`; `userFills`, `userFundings`, `userNonFundingLedgerUpdates`, `webData2` -> `data.user`; `candle` -> `data.s`, `data.i`; `bbo`, `activeAssetCtx`, `activeSpotAssetCtx` -> `data.coin`; `activeAssetData` -> `data.coin`, `data.user` (`:42-74`). Identifiers are lower-cased, so the casing of `data.user` does not matter, but it must be present.
- Channel name for the `userEvents` subscription is `user` (`:55-56`).
- A message whose identifier has no subscriber is printed to stdout, not fatal (`:121-122`). `subscriptionResponse` and `error` frames fall through `ws_msg_to_identifier` returning `None` and are ignored (`:117-119`).
- No reconnect logic.

**Error handling.** HTTP 4xx with a non-JSON body raises `ClientError(status, None, text, ...)`; with a JSON body it reads `err["code"]`, `err["msg"]`, `err.get("data")` (`api.py:30-42`). Live mainnet answers malformed info requests with `422` and the text/plain body `Failed to deserialize the JSON body into the target type` (verified live). 5xx raises `ServerError`.

**TLS / hostname.** `requests` and `websocket-client` with defaults. `http://localhost` works; no hostname pinning.

**Breaks against a mirror.**
- Signs as testnet (above).
- The bundled `examples/example_utils.py:setup` (the entry point of every example) aborts if `float(marginSummary.accountValue) == 0 and len(spot balances) == 0` (`examples/example_utils.py:23-30`), and its error path does `info.base_url.split(".", 1)[1]`, which raises `IndexError` for `http://localhost:3001`. An unfunded paper account therefore produces a confusing crash. Mitigation: fund new addresses by default.
- EVM examples (`evm_erc20.py`, `evm_block_indexer.py`, `basic_evm_use_big_blocks.py`) talk to HyperEVM RPC, not the API (**UNVERIFIED**, not read in detail). Out of scope.

### 2.2 hyperliquid-rust-sdk

**URL configuration.** Not a URL: an enum. `BaseUrl::{Localhost, Testnet, Mainnet}` mapping to `http://localhost:3001`, `https://api.hyperliquid-testnet.xyz`, `https://api.hyperliquid.xyz` (`src/helpers.rs:73-88`, `src/consts.rs:1-3`). `InfoClient::new(client: Option<reqwest::Client>, base_url: Option<BaseUrl>)` (`src/info/info_client.rs:107`) and `ExchangeClient::new(client, wallet, base_url: Option<BaseUrl>, meta, vault_address)` (`src/exchange/exchange_client.rs:103-109`). `get_url` is `pub(crate)`; the `HttpClient { client, base_url: String }` fields are `pub` (`src/req.rs:14-17`) and `InfoClient.http_client` / `ExchangeClient.http_client` are `pub`, so a caller can overwrite `client.http_client.base_url` after construction, but that is a code change beyond a URL and construction has already hit the enum URL.

A caller may inject a custom `reqwest::Client`, which allows DNS overrides (`resolve()`), proxies and extra root certificates without touching the SDK.

**WebSocket URL.** Derived: `format!("ws{}/ws", &base_url[4..])` (`src/info/info_client.rs:140`).

**Mainnet vs testnet.** `is_mainnet()` is `base_url == BaseUrl::Mainnet.get_url()` (`src/req.rs:72-74`). `Localhost` signs `source: "b"` (`src/signature/create_signature.rs:13`) and `hyperliquidChain: "Testnet"` (`exchange_client.rs:198-202` and each user-signed action). User-signed actions use `signature_chain_id: 421614` serialized as hex `"0x66eee"` (`exchange_client.rs:206`, `src/exchange/actions.rs:23-34`).

Reference vectors for one connection id signed both ways are in `src/signature/create_signature.rs:44-60` (key `e908f8...688e`, connection id `0xde6c40...06eb`).

**Startup (`ExchangeClient::new`).** `{"type":"meta"}` if no meta passed (`exchange_client.rs:117`), then `{"type":"spotMeta"}` (`:125-128`). `InfoClient::new` makes no request.

**Trading loop.**
- `order` / `bulk_order` -> `order` with `grouping: "na"` (`exchange_client.rs:465-538`).
- `market_open` / `market_close` call `calculate_slippage_price`, which **returns `Err(GenericRequest("Invalid base URL"))` unless the base URL is exactly mainnet or testnet** (`exchange_client.rs:369-373`, `417-421`). With `BaseUrl::Localhost` market orders through the SDK helper do not work at all; this is an SDK limitation, not something a mirror can fix. On mainnet/testnet they issue `meta`, `allMids`, and (`market_close`) `clearinghouseState`.
- `cancel`, `cancelByCloid`, `batchModify`, `updateLeverage`, `updateIsolatedMargin`, `scheduleCancel`, `setReferrer`, `approveBuilderFee`, `approveAgent`, `usdSend`, `spotSend`, `withdraw3`, `vaultTransfer`, `sendAsset`, `evmUserModify`, `claimRewards` (`exchange_client.rs:66-85` enum `Actions`).
- `class_transfer` sends the legacy action `{"type":"spotUser","classTransfer":{...}}` signed as an L1 action (`exchange_client.rs:219-240`), not `usdClassTransfer`.

**POST body.** `{"action","signature":{"r","s","v"},"nonce","vaultAddress": <addr|null>}` (`exchange_client.rs:53-61`); no `expiresAfter` key at all. `r`/`s` are alloy `U256` values serialized by serde (hex, **UNVERIFIED** whether zero-padded), `v` is the number `27 + parity` (`:42-51`).

**Response parsing is strict** (serde, missing required field = whole call fails):
- `/exchange` response must be `{"status":"ok","response":{"type":<string>,"data"?:{"statuses":[...]}}}` or `{"status":"err","response":<string>}` (`src/exchange/exchange_responses.rs:27-45`). Each status must be one of the bare strings `"success"`, `"waitingForFill"`, `"waitingForTrigger"`, or the single-key objects `{"error":<string>}`, `{"resting":{"oid"}}`, `{"filled":{"totalSz","avgPx","oid"}}`. Any other status string or shape is a deserialization error.
- `clearinghouseState` (`src/info/response_structs.rs:11-18`, `src/info/sub_structs.rs:22-52`): requires `assetPositions`, `crossMarginSummary`, `marginSummary`, `withdrawable`; each position requires `coin`, `leverage{type,value}`, `marginUsed`, `positionValue`, `returnOnEquity`, `szi`, `unrealizedPnl`, **`maxLeverage`**, **`cumFunding{allTime,sinceOpen,sinceChange}`**; `entryPx`, `liquidationPx`, `leverage.rawUsd` nullable/optional. Margin summaries require `accountValue`, `totalMarginUsed`, `totalNtlPos`, `totalRawUsd`.
- `openOrders` rows require `coin, limitPx, oid, side, sz, timestamp`; `cloid` optional (`response_structs.rs:36-46`).
- `userFills` rows require `closedPnl, coin, crossed, dir, hash, oid, px, side, startPosition, sz, time, fee, tid, feeToken`; `twapId` optional (`response_structs.rs:48-66`).
- `orderStatus`: `status` required, `order` optional (`response_structs.rs:126-132`); when present `order.order` requires `coin, side, limitPx, sz, oid, timestamp, triggerCondition, isTrigger, triggerPx, isPositionTpsl, reduceOnly, orderType, origSz`, with `tif`, `cloid` nullable (`sub_structs.rs:122-148`).
- `l2Book`: `coin`, `levels` (array of arrays of `{n,px,sz}`), `time` (`response_structs.rs:85-91`).
- `spotClearinghouseState.balances[]` requires `coin, hold, total, entryNtl` (`sub_structs.rs:113-120`).
- `userFees` requires `activeReferralDiscount, dailyUserVlm[], feeSchedule{add,cross,referralDiscount,tiers{mm[],vip[]}}, userAddRate, userCrossRate` (`response_structs.rs:25-33`, `sub_structs.rs:74-111`).
- HTTP 4xx: tries to parse `{data: string, code: u16, msg: string}`, falls back to raw text (`src/req.rs:6-46`).

**WebSocket** (`src/ws/ws_manager.rs`): ping `{"method":"ping"}` every 50 s (`:110`, `:195-210`). Incoming frames that do not start with `{` are ignored (`:309-311`). Frames are deserialized into an enum tagged by `channel` with camelCase variant names (`:73-96`): `allMids, trades, l2Book, user, userFills, candle, subscriptionResponse, orderUpdates, userFundings, userNonFundingLedgerUpdates, notification, webData2, activeAssetCtx, activeAssetData, activeSpotAssetCtx, bbo, pong` (plus `noData`, `hyperliquidError`). There is **no `error` variant**: a `{"channel":"error",...}` frame, or any channel not in this list, is a parse error that is logged and dropped (`:312-313`, `:131`). Subscriptions are matched by re-serializing a `Subscription` from fields of the message (`:229-300`), so `data.user` must parse as an address and `data.coin` must equal the subscribed coin string exactly.

**TLS / hostname.** `reqwest` default client; `tokio-tungstenite` with `native-tls` (`Cargo.toml`). `http://localhost:3001` and `ws://localhost:3001/ws` are the built-in local targets.

### 2.3 nktkas/hyperliquid (TypeScript)

**URL configuration.** Constructor options on the transports.
- `new HttpTransport({ apiUrl, rpcUrl, isTestnet, timeout, fetchOptions })` (`src/transport/http/mod.ts:33-60`, `150-156`). `apiUrl` serves `info` and `exchange`; `rpcUrl` serves `explorer` and defaults to `https://rpc.hyperliquid.xyz` (`:63-69`, `:192`). Endpoint URL is built by appending `info`/`exchange` to the base path, so path prefixes and query strings on the base are preserved (`:260-266`).
- `new WebSocketTransport({ url, isTestnet, timeout, reconnect, keepAlive, resubscribe })` (`src/transport/websocket/mod.ts:34-69`, `122-128`). The WS URL is a **separate** option; default `wss://api.hyperliquid.xyz/ws`.

So a bot using both transports must change two URLs (three if it uses explorer methods).

**Mainnet vs testnet.** Independent of the URL: `transport.isTestnet` (default `false`) (`http/mod.ts:151`). L1 actions use `source: isTestnet ? "b" : "a"` (`src/signing/_l1.ts:167`); user-signed actions use `hyperliquidChain: isTestnet ? "Testnet" : "Mainnet"` (`src/api/exchange/_methods/_base/execute.ts:120`). With only `apiUrl` changed, nktkas signs as **mainnet**.

**`signatureChainId` differs from every other client.** It is taken from `config.signatureChainId` if set, otherwise from the wallet's chain id (`execute.ts:163-172`); for a viem local account or an ethers wallet with no provider that is `"0x1"` (`src/signing/_abstractWallet.ts:116-120`, `158-162`, `268-271`). The official SDKs and ccxt use `0x66eee`. The mirror must build the EIP-712 domain from the `signatureChainId` in the action, never from a constant.

**Signature encoding.** `r` and `s` are fixed 32-byte hex slices; `v` is normalized to 27/28 (`_abstractWallet.ts:68-80`).

**Startup.** None. No request is made until the caller invokes a method.

**Requests.** 80 `info` methods, 58 `exchange` methods, 28 subscriptions exist (`src/api/info/_methods/`, `src/api/exchange/_methods/`, `src/api/subscription/_methods/`). All are caller-driven; the ones a trading bot realistically uses are in the matrix.

**HTTP response requirements** (`http/mod.ts:206-228`): the request fails with `HttpRequestError` unless the status is 2xx **and the response `Content-Type` header contains `application/json`**. Live mainnet sends exactly `application/json` (verified). A mirror that omits the header or sends `text/plain` breaks every nktkas HTTP call. Default request timeout 10 s.

**Exchange response handling** (`_base/errors.ts:14-91`): throws `ApiRequestError` when `status === "err"`, or any element of `response.data.statuses` is an object with a string `error`, or `response.data.status.error` is a string. Otherwise returns the body untouched; no schema validation of responses was found on the paths read (**UNVERIFIED** for all 80 info methods).

**WebSocket requirements** (stricter than any other client):
- **`subscribe` and `unsubscribe` are awaited.** The promise resolves only when a `{"channel":"subscriptionResponse","data":{"method","subscription"}}` frame arrives whose `data` is a superset of the request, compared key by key with hex strings case-insensitive (`_dispatcher.ts:225-227`, `291-305`, `_id.ts:48-72`). No echo within 10 s rejects with "Request timed out". The mirror must echo every subscription, and may add normalized defaults (live does; see section 5) but must not drop or rename keys the client sent.
- Errors are matched from `{"channel":"error","data":"<text>"}` by a trailing `id=<n>`, or by an embedded JSON object in the text, or by the prefixes `Already subscribed`, `Invalid subscription`, `Already unsubscribed` followed by the subscription JSON (`_dispatcher.ts:241-275`). To be compatible the mirror's error strings must embed the same JSON the way mainnet does.
- Keepalive: sends the literal `{"method":"ping"}` every 30 s and **forces a reconnect if no `{"channel":"pong"}` arrives within 10 s** (`_keepAlive.ts:39-54`).
- `post` over WebSocket is supported: `{"method":"post","id":<n>,"request":{"type":"info"|"action","payload":...}}`; response `{"channel":"post","data":{"id","response":{"type":"info"|"action"|"error","payload":...}}}`; for `info` the client unwraps `payload.data` (`_dispatcher.ts:62-66`, `229-239`).
- Events are dispatched by `channel` name with `data` as detail (`_events.ts:141-160`). Non-JSON frames are ignored.
- Auto-resubscribes after reconnect by default (`mod.ts:137-142`).

**Other hosts.** `rpc.hyperliquid.xyz` for explorer methods (block/tx details). Not needed for trading.

**TLS / hostname.** Platform `fetch` and `WebSocket`; `http://`/`ws://` URLs accepted.

### 2.4 ccxt (`hyperliquid`)

**URL configuration.** Standard ccxt `urls` map. Defaults (`ts/src/hyperliquid.ts:141-151`): `hostname: 'hyperliquid.xyz'`, `urls.api.public = urls.api.private = 'https://api.{hostname}'`, `urls.test.* = 'https://api.hyperliquid-testnet.xyz'`. Request URL is `implodeHostname(urls.api[public|private]) + '/' + path` (`:5341-5360`). WebSocket (`ts/src/pro/hyperliquid.ts:45-56`): `urls.api.ws.public = 'wss://api.hyperliquid.xyz/ws'`.

Ways to redirect:
- Override `urls.api.public` and `urls.api.private` (and `urls.api.ws.public` for ccxt.pro) in the constructor config or by assignment after construction. This is the generic ccxt mechanism; it was **not executed** here (**UNVERIFIED** by run, standard ccxt behaviour).
- `hostname` only replaces the domain inside `https://api.{hostname}`, so it cannot express `http://localhost:3001`.
- Do **not** use `setSandboxMode(true)`: it swaps in the testnet URLs and sets `options.sandboxMode` (`:366-369`).

That is two or three values to change (public, private, ws), not one.

**Mainnet vs testnet.** `options.sandboxMode` only (`:1753`, `:1926-1928`, `:2058`, `:2104`, `:4356`, `:4573`). With overridden URLs and sandbox off, ccxt signs as **mainnet** (`source: "a"`, `hyperliquidChain: "Mainnet"`, `signatureChainId: "0x66eee"`).

**Startup (`loadMarkets`).**
- `fetchCurrencies` -> `{"type":"spotMeta"}` (`:453-461`). **If credentials are set it first calls `initializeClient()`** (`:454-456`).
- `fetchMarkets` with default `options.fetchMarkets.types = ['spot','swap','hip3']` (`:251-257`, `:540-560`):
  - `{"type":"metaAndAssetCtxs"}` (`:725`)
  - `{"type":"spotMetaAndAssetCtxs"}` (`:835`)
  - `{"type":"perpDexs"}` (`:572-574`), then `{"type":"metaAndAssetCtxs","dex":<name>}` for up to 10 dexes (`:602-638`). Reads `perpDexs[i].name` with index 0 being `null`; offset `110000 + (i-1)*10000` (`:593-601`); reads `meta.collateralToken` (`:648`).

**`initializeClient()` (`:1959-1966`), run once before `fetchCurrencies`, every `createOrder(s)`, `cancelOrders`, `editOrders`, `cancelAllOrdersAfter`, TWAP calls:**
1. `handleBuilderFeeApproval` -> signed **`approveBuilderFee`** for builder `0x6530512A6c89C7cfCEbC3BA7fcD9aDa5f30827a6` with `maxFeeRate "0.01%"` (or `"0%"` when `options.builderFee` is false) (`:1968-1988`, `:1924-1957`). On success sets `options.approvedBuilderFee`; on any exception sets `options.builderFee = false`.
2. `setRef` -> signed **`setReferrer`** with code `CCXT1` (`:1898-1922`); failure ignored.
3. `isUnifiedEnabled` -> `{"type":"userAbstraction","user":..}` (`:2001-2043`); the response is expected to be a **bare JSON string** and is compared to `"unifiedAccount"`. Live returns e.g. `"default"` (verified).

If the approval succeeded, every subsequent order action carries `"builder":{"b":"0x6530...27a6" (lower-cased),"f":10}` (or `f:0`) (`:2500-2509`). A mirror may either accept the approval (and then must accept the builder on orders) or return `status:"err"` (ccxt then omits the builder). Both paths are handled client-side.

**Trading loop.**
- `fetchBalance` -> `clearinghouseState` or, for spot/unified, `spotClearinghouseState` (`:1156-1170`).
- `fetchPositions` -> `clearinghouseState` (`:3967-3975`).
- `createOrder(s)` -> `order` (`:2278-2316`, `:2395-2522`). Market orders require the caller to pass a price; ccxt applies 5% slippage itself and sends IOC (`:2346-2351`). Status handling: bare string `"waitingForTrigger"` is special-cased (`:2308`); otherwise reads `resting.oid` / `filled.{oid,totalSz,avgPx}` (`:3578-3641`).
- `cancelOrder(s)` -> `cancel` or, with `clientOrderId`, `cancelByCloid` (`:2697-2705`).
- `editOrder(s)` -> `batchModify` (`:2972`).
- `fetchOpenOrders` -> `frontendOpenOrders` by default, `openOrders` optional (`:3216-3219`).
- `fetchOrder` -> `orderStatus` (`:3431`); `{"status":"unknownOid"}` is mapped to `OrderNotFound` (`:5307-5308`).
- `fetchOrders` / closed / canceled -> `historicalOrders` (`:3347`).
- `fetchMyTrades` -> `userFills`, or `userFillsByTime` when `since` is given (`:3706-3709`).
- `fetchOrderBook` -> `l2Book` (`:1259`); `fetchOHLCV` -> `candleSnapshot` (`:1558`); `fetchTickers` / `fetchFundingRates` / `fetchOpenInterests` -> `metaAndAssetCtxs` (`:1384`); `fetchFundingRateHistory` -> `fundingHistory` (`:3146`); `fetchFundingHistory` -> `userFunding` (`:5110`); `fetchTradingFee` -> `userFees` (`:4671`); `fetchLedger` / deposits / withdrawals -> `userNonFundingLedgerUpdates` (`:4785`, `:4886`, `:4961`); `fetchStatus` / `fetchTime` -> `exchangeStatus` (`:409`, `:436`).
- `setLeverage` / `setMarginMode` -> `updateLeverage` (`:4152`, `:4206`); `addMargin` / `reduceMargin` -> `updateIsolatedMargin` (`:4279`); `transfer` -> `usdClassTransfer`, `usdSend`, `sendAsset`, `subAccountTransfer`, `vaultTransfer` variants (`:4351-4520`); `withdraw` -> `withdraw3` (`:4587`).

**POST body.** `{"action","nonce","signature"}` plus `vaultAddress` / `expiresAfter` only when set (`:2511-2520`, `:2240-2246`). `approveBuilderFee` sends `vaultAddress: undefined`, which JSON-serializes to absent in JS and may serialize to `null` in the Python/PHP transpiles (**UNVERIFIED**).

**Error strings ccxt matches by substring** (`:196-217`); a mirror that wants ccxt to raise the right exception class must reproduce these prefixes verbatim: `Price must be divisible by tick size.`, `Order must have minimum value of $10`, `Insufficient margin to place order.`, `Reduce only order would increase position.`, `Post only order would have immediately matched,`, `Order could not immediately match against any resting orders.`, `Invalid TP/SL price.`, `No liquidity available for market order.`, `Order was never placed, already canceled, or filled.`, `User or API Wallet `, `Order has invalid size`, `Order price cannot be more than 80% away from the reference price`, `Order has zero size.`, `Insufficient spot balance asset`, `Insufficient balance for withdrawal`, `Insufficient balance for token transfer`, `Too many cumulative requests sent`. Error text is pulled from `response` when `status:"err"`, from a top-level `error`, from the first `statuses[i].error`, or from `data.status.error` (`:5288-5340`).

**ccxt.pro WebSocket** (`ts/src/pro/hyperliquid.ts`):
- Subscriptions: `l2Book` (`:249`), `activeAssetCtx` (`:366`), `allMids` (`:422`), `userFills` (`:502`, `:568`), `trades` (`:827`), `candle` (`:998`), `orderUpdates` (`:1495`), and the newer **`clearinghouseState`** (`:1368-1378`) and `spotState` streams for `watchPositions` / `watchBalance` (`:1109-1150`).
- Channels handled: `pong, trades, l2Book, candle, orderUpdates, userFills, allMids, activeAssetCtx, activeSpotAssetCtx, post, subscriptionResponse, clearinghouseState, spotState` (`:1931-1945`). Unknown channels are matched by substring against that list, then dropped.
- `subscriptionResponse` with `method:"unsubscribe"` drives unsubscribe completion; it reads `data.subscription.type` (`:1856-1910`), with a 10 s timeout (`:58`).
- Orders over WS: `createOrderWs`, `editOrderWs`, `cancelOrderWs` wrap the signed payload as `{"method":"post","id":n,"request":{"type":"action","payload":<exchange body>}}` (`:1984-1997`).
- Ping `{"method":"ping"}` with `keepAlive: 20000` (`:60-63`, `:1962-1966`); expects `{"channel":"pong"}`.

**Other hosts.** None in the exchange class.

### 2.5 Hummingbot (`hyperliquid_perpetual`)

**URL configuration: hardcoded, needs a patch.** Module constants (`hyperliquid_perpetual_constants.py:30-36`): `PERPETUAL_BASE_URL = "https://api.hyperliquid.xyz"`, `TESTNET_BASE_URL`, `PERPETUAL_WS_URL = "wss://api.hyperliquid.xyz/ws"`, `TESTNET_WS_URL`. Selection is by connector domain only: `domain == "hyperliquid_perpetual"` -> mainnet, anything else -> testnet (`hyperliquid_perpetual_web_utils.py:32-39`). The only other domain is `hyperliquid_perpetual_testnet` (`hyperliquid_perpetual_utils.py:130-131`). There is no config key, environment variable or constructor argument for a URL.

**Mainnet vs testnet for signing.** Substring test on the request URL: `CONSTANTS.PERPETUAL_BASE_URL in base_url` (`hyperliquid_perpetual_auth.py:193`, `213`, `241`). Consequences:
- If `PERPETUAL_BASE_URL` and `PERPETUAL_WS_URL` are patched to the mirror and the mainnet connector is used, the test is true and Hummingbot signs as **mainnet** (`"a"`).
- If instead the testnet constants are patched and the testnet connector is used, it signs as **testnet** (`"b"`) and also omits the builder field.

**Signing differences from the official SDK.** `action_hash` has no `expiresAfter` handling (`auth.py:110-122`). Hummingbot never sends user-signed actions.

**Startup.** Lines are in `hyperliquid_perpetual_derivative.py` unless noted. The orchestration order lives in Hummingbot base classes that were not in the sparse checkout, so the exact ordering is **UNVERIFIED**; the request set is verified.
- Network check: `{"type":"meta"}` (`:143-144`).
- Trading rules and symbol map: `{"type":"metaAndAssetCtxs"}` (`:184-191`, `:396-398`, `:415-419`). Reads `[0].universe[].name`, `.szDecimals`, `.isDelisted`; `[1][i].markPx` (`:992-1001`, `:1037-1043`). **Price tick is computed as `10 ** -len(markPx.split('.')[1])` (`:1043`, `:1070`): a `markPx` without a decimal point raises `IndexError` and the trading rule for that market is skipped.** Live mainnet had no dotless `markPx` across 235 perps (verified), so the mirror must keep Hyperliquid's `"59053.0"` style formatting.
- HIP-3 markets (`enable_hip3_markets=True` by default, `:57`): `{"type":"allPerpMetas"}` (`:375-378`), then `{"type":"metaAndAssetCtxs","dex":<name>}` per dex (`:326-328`). Live `allPerpMetas` is a list of `{universe, marginTables, collateralToken}` objects with the main dex first (verified, 11 entries). Dex names are inferred from the `dex:` prefix of coin names (`:244-256`).
- Builder fee: mainnet, non-vault only -> `{"type":"maxBuilderFee","user":<address>,"builder":"0x10BA451e6439Efc6a17dc20d21121Aa838100705"}` (`:741-763`), result passed through `int(...)`. Live returns a bare number, `0` when unapproved (verified). Called at `start_network` when trading is required (`:146-149`) and again lazily before the first order (`:689`).
- Key authority (`_verify_key_authority`, `:1192-1243`, called from `_update_balances`): in `arb_wallet` mode the private key must derive to the configured address, checked offline both here and in the auth constructor (`auth.py:60-71`). In `api_wallet` mode -> `{"type":"extraAgents","user":<account>}`; if the response is a list and the key's address is not in `[].address`, **connect fails with `ValueError`**. A non-list response or request failure only logs a warning.
- Balances: `{"type":"clearinghouseState","user":..}` (`:1253-1256`), then `{"type":"userAbstraction","user":..}` (`:1295-1302`); if the mode is `unifiedAccount` or `portfolioMargin`, `{"type":"spotClearinghouseState","user":..}` and the `USDC` row's `total`/`hold` (`:1266-1282`); otherwise `crossMarginSummary.accountValue` and `withdrawable` (`:1286-1287`).
- Positions: `clearinghouseState`, plus one per HIP-3 dex with `"dex"` (`:1312-1338`). Reads `assetPositions[].position.{coin, szi, unrealizedPnl, entryPx, leverage.value}` and passes each through `Decimal(...)` (`:1343-1362`): `entryPx` must be a non-null numeric string for every listed position.
- Order book snapshot: `{"type":"l2Book","coin":<symbol>}` (`hyperliquid_perpetual_api_order_book_data_source.py:128-137`).
- Funding info: `metaAndAssetCtxs` (optionally with `dex`), reading `oraclePx`, `markPx`, `funding` (`..._order_book_data_source.py:54-76`, `:298-301`).
- Public WS (`..._order_book_data_source.py:161-200`): per trading pair, three subscribes: `{"type":"trades","coin"}`, `{"type":"l2Book","coin"}`, `{"type":"activeAssetCtx","coin"}`.
- Private WS (`hyperliquid_perpetual_user_stream_data_source.py:73-102`), a second connection: `{"type":"orderUpdates","user":<address>}` and **`{"type":"user","user":<address>}`**. Note the type is `user`, not the documented `userEvents`. Live mainnet accepts `user` as an alias and echoes it back as `userEvents` (verified, section 5). The mirror must accept both.

**Trading loop.**
- Place: `order` with one order, `grouping:"na"`, always with a cloid (`0x` + md5 of the Hummingbot order id, `:601-603`, `:674-686`), and on mainnet a `builder` field `{"b":"0x10ba...0705","f":min(approved, 10)}` - present even when `f` is 0 (`:713-727`). Order wire key order: `a,b,p,s,r,t,c` (`web_utils.py:130-139`). Market orders are IOC limits at +/-5% of mid (`:604-606`, `:641-643`).
  - Response handling (`:697-705`): `status == "err"` -> error with `response` string; else `response.data.statuses[0]`; `"error" in status` -> error; else `(status.get("resting") or status.get("filled"))["oid"]`. **A bare-string status (`"waitingForFill"`, `"waitingForTrigger"`) would raise here**; only `resting`/`filled`/`error` objects are survivable.
- Cancel: always `cancelByCloid` with `{"asset","cloid"}` (`:526-542`, `auth.py:203-221`). Response (`:544-575`): `status:"err"` or non-dict `response` -> error; `statuses[0]` must be the string `"success"` or `{"error":..}`. The error text is tested for the substring `Order was never placed, already canceled, or filled` to decide the order is gone (`constants.py:153`, `:197-198`).
- Leverage: `updateLeverage {asset,isCross,leverage}`; needs `status == "ok"` (`:1397-1442`).
- Status polling (`:484-490`): `userFills` when there are open orders (`:765-785`; reads `oid, tid, px, sz, fee, time, dir`, and `dir.split(" ")[0] == "Open"`, `:793-810`); `orderStatus` by numeric `oid`, or by cloid string if no exchange id yet (`:838-864`), reading `order.status`, `order.order.oid`, `order.order.timestamp`, `order.order.cloid`; plus the balance and position calls above.
  - **Unknown-order detection relies on the response shape:** for `{"status":"unknownOid"}` the code does `order_update["order"]` and gets `KeyError('order')`; "order not found" is then recognised because the string `"order"` occurs in the exception text (`constants.py:152`, `:194-195`). The mirror must therefore omit the `order` key entirely for unknown orders, exactly as mainnet does (verified live).
  - `order.status` is looked up in a fixed map (`constants.py:95-110`): `open, resting, filled, canceled, rejected, badAloPxRejected, minTradeNtlRejected, reduceOnlyCanceled, reduceOnlyRejected, perpMarginRejected, selfTradeCanceled, siblingFilledCanceled, delistedCanceled, liquidatedCanceled`. Any other status string raises `KeyError`.
- Funding payments every 120 s: `{"type":"userFunding","user":..,"startTime":..}`, reading `[].delta.coin`, `.delta.usdc`, `.delta.fundingRate`, `[].time` (`:140-141`, `:1444-1466`).
- WS consumption: `orderUpdates` -> list of `{order:{coin,oid,cloid,...}, status, statusTimestamp}` (`:958-980`); `user` channel -> `data.fills[]` with `coin, oid, tid, px, sz, fee, time, dir` (`:905-908`, `:916-953`). Public: `l2Book` -> `data.coin`, `data.time`, `data.levels[0|1][].{px,sz}`; `trades` -> `data[].{coin,side,px,sz,time,hash}` with `side == "A"` meaning sell; `activeAssetCtx` -> `data.coin`, `data.ctx.{oraclePx,markPx,funding}` (`..._order_book_data_source.py:221-296`).
- A WS frame with a top-level `error` key raises (`..._user_stream_data_source.py:124-129`). Mainnet's error frames use `channel:"error"` + `data`, which does not trip this.

**WebSocket keepalive.** Two mechanisms: aiohttp protocol-level heartbeat every 30 s with `autoping=False` (`core/web_assistant/connections/ws_connection.py:39-45`; Hummingbot answers server PING frames itself, `:122-123`), and an application `{"method":"ping"}` every 30 s (`..._user_stream_data_source.py:136-143`). The mirror must answer WebSocket protocol PING frames with PONG (any standard server does) and should answer the JSON ping.

**TLS / hostname.** aiohttp defaults. After patching the constants to `http://`/`ws://` nothing else blocks plaintext.

**Other hosts.** Hummingbot's candles feed and rate oracle for Hyperliquid live outside this connector and were not checked out (**UNVERIFIED**; they are expected to have their own hardcoded mainnet URLs and to be read-only market data).

### 2.6 nofx (via sonirico/go-hyperliquid v0.36.0)

**URL configuration: hardcoded, needs a patch.** `NewHyperliquidTrader(privateKeyHex, walletAddr, testnet bool, unifiedAccount bool)` picks `hyperliquid.MainnetAPIURL` or `TestnetAPIURL` from the boolean (`trader/hyperliquid/trader.go:101-115`). There is no URL field in config, no environment variable (searched for `os.Getenv` with HYPER/HL/API_URL/BASE_URL patterns: none). The struct has an `apiURL` field commented as "overridden by local HTTP tests only" (`trader.go:32`), used by `apiBaseURL()` (`authorization.go:17-25`).

Further hardcoded URLs that bypass that field:
- `trader/hyperliquid/trader_orders.go:435-437`, `:603` (raw `openOrders` for xyz dex), `:698-700`, `:840-842`, `:1008-1010` (xyz dex order/trigger/cancel paths).
- `trader/hyperliquid/trader_sync.go:66` (xyz `meta`, mainnet only).
- `api/handler_hyperliquid_wallet.go:23-24` (wallet-connect relay: `/exchange` and `/info`, mainnet only).
- Market data, deliberately mainnet: `provider/hyperliquid/coins.go:18`, `provider/hyperliquid/kline.go:15-16`, `planning/market/client.go:32`.
- `cmd/e2e_builder_fee/main.go:36`.

The underlying Go SDK is fine: `hyperliquid.NewExchange(ctx, privateKey, baseURL, ...)` accepts any URL and defines `LocalAPIURL = "http://localhost:3001"` (go-hyperliquid `client.go:17-21`, `exchange.go:32-61`).

**Mainnet vs testnet for signing.** go-hyperliquid: `e.client.baseURL == MainnetAPIURL` (`exchange.go:160` and ~40 sites in `exchange_others.go`). nofx's own xyz-dex order paths sign with `isMainnet := !t.isTestnet` (`trader/hyperliquid/trader_orders.go:684-687`, `:824-827`, `:992`), i.e. from the config flag, not the URL: a URL-patched nofx signs core-perp orders as testnet and xyz-dex orders as mainnet in the same process. So: patched to a custom URL -> signs **testnet** (`"b"`); reached through DNS interception with the URL untouched -> signs **mainnet** (`"a"`).

**Startup (constructing a trader), `trader.go:101-225`:**
1. go-hyperliquid `NewInfo` (`info.go:26-64`): `{"type":"meta"}` then `{"type":"spotMeta"}`; **either failure panics** (nofx recovers it into an error, `client_init.go:15-22`).
   - `meta` parsing (`info.go:157-201`) **requires `marginTables`**: it unmarshals `meta["marginTables"]` as an array of `[id, {description, marginTiers}]` pairs and type-asserts `description` to a string. A missing `marginTables` key is an unmarshal error; a table without a string `description` is a panic. Live `meta` has keys `universe, marginTables, collateralToken` (verified); e.g. `[50, {"description":"","marginTiers":[{"lowerBound":"0.0","maxLeverage":50}]}]`.
   - Reads `universe[].name, szDecimals, maxLeverage, marginTableId, onlyIsolated, isDelisted` (go-hyperliquid `types.go:48-55`).
2. `exchange.Info().Meta(ctx)` again (`trader.go:172`).
3. If the signing key's address differs from the wallet address: `clearinghouseState` for the **agent** address; construction fails if `crossMarginSummary.accountValue` parses above 100 (`trader.go:179-208`). A paper mirror that auto-funds every unknown address with more than 100 USDC would trip this for agent keys.

**Before every open** (`trader_orders.go:63-133` and the short/close equivalents):
1. `CheckTradingAuthorization` (`authorization.go:29-70`): skipped when agent address == wallet address. Otherwise `POST {baseURL}/info {"type":"extraAgents","user":<wallet>}`, requires HTTP 200 and a JSON array of `{address, validUntil}`; the agent must be present with `validUntil > now` in **milliseconds**, else no order is sent.
2. `SetLeverage` -> `updateLeverage {type, asset, isCross:true, leverage}` (`trader_positions.go:158-170`; go-hyperliquid `exchange_others.go:17-40`). The Go SDK decodes the 200 body into a `UserState` and ignores `status`; nofx wraps the HTTP client so that any `/exchange` 200 whose `status` is not `"ok"` becomes an error (`action_transport.go:17-42`). That wrapper matches `req.URL.Path == "/exchange"` exactly, so the mirror should be mounted at the root path.
3. `CancelAllOrders` -> `{"type":"openOrders","user":..}` then one `cancel` per matching order (`trader_orders.go:516-545`).
4. `GetMarketPrice` -> `{"type":"allMids"}`, reads the coin's key (`trader_account.go:403-427`); xyz assets use `{"type":"allMids","dex":"xyz"}` (`:430-445`).
5. `order`: IOC limit at mid x 1.01 (buy) or x 0.99 (sell), rounded to 5 significant figures and `6 - szDecimals` decimals (`trader_orders.go:23-26`, `trader.go:276-321`), **always with builder `{"b":"0x891dc6f05ad47a3c1a05da55e7a7517971faaf0d","f":50}`** (`trader.go:73-76`, `trader_orders.go:30-31`).
   - Receipt handling (`trader_orders.go:30-42`; go-hyperliquid `api.go:27-65`, `exchange_orders.go:36-40`, `:154-178`): on `status:"ok"` the SDK **requires `response.data` to exist**, decodes `data.statuses[]` into `{resting?, filled?, error?}` objects, turns any `error` into a Go error, and nofx then requires `resting` or `filled` to be non-null. A bare-string status such as `"waitingForTrigger"` cannot be decoded into that struct (**UNVERIFIED** whether mainnet ever returns one for nofx's standalone trigger orders with `grouping:"na"`).
   - An error containing `builder fee has not been approved` (case-insensitive) is reported to the user as a wallet-authorization problem (`trader_orders.go:48-60`).

**Stop-loss / take-profit** (`trader_orders.go:1081-1180`): separate `order` actions with `t: {"trigger":{"triggerPx","isMarket":true,"tpsl":"sl"|"tp"}}`, `r: true`, same builder. Classification of existing orders reads `frontendOpenOrders` rows: `coin, side ("A"/"B"), limitPx, sz, oid, reduceOnly, isTrigger, triggerPx, orderType` with `orderType` matched by substring `take profit` / `stop`, case-insensitive (`trader_account.go:653-696`).

**Reading state.**
- Balance (`trader_account.go:20-227`): `spotClearinghouseState` (USDC row `total`, `hold`), `clearinghouseState` (`crossMarginSummary.accountValue`, `.totalMarginUsed`, `assetPositions[].position.unrealizedPnl`), and `{"type":"clearinghouseState","user":..,"dex":"xyz"}` (`:336-350`). A failure of the `dex:"xyz"` variant is logged and ignored (`trader_account.go:135-139`), but a valid empty state is cleaner.
- Positions (`trader_positions.go:11-80`): `clearinghouseState` -> `assetPositions[].position.{coin, szi, entryPx, liquidationPx, positionValue, unrealizedPnl, leverage.value, marginUsed}`; `entryPx`/`liquidationPx` may be null.
- Fills (`trader_account.go:573-650`, `order_sync.go:18-60`): `{"type":"userFills","user":..}` on a timer, looking back 7 days; rows decode into `closedPnl, coin, crossed, dir, hash, oid, px, side, startPosition, sz, time, fee, feeToken, builderFee?, tid` (go-hyperliquid `types.go:382-398`); `dir` is parsed to derive open/close and `tid` is the dedup key.
- Order status: `orderStatus` by oid (`trader_account.go:490-515`) or by cloid (`execution.go:261-276`), requiring `status == "order"` and `order.order.{oid,coin,cloid}`.
- Newer execution path (`execution.go:27-114`): `clearinghouseState` (`marginSummary.accountValue`, `withdrawable`, positions), `openOrders` (with `dex`), and **`userFees`** reading `userCrossRate` and `userAddRate` as decimals; any failure aborts the trade.
- Order book: `l2Book` (`trader_account.go:700-703`).

**WebSocket.** nofx does not open a Hyperliquid WebSocket (no `NewWebsocketClient` call outside tests). go-hyperliquid's WS client, if used by other bots, derives the URL from the base URL (`https`->`wss`, `http`->`ws`) and forces path `/ws` only for upstream hosts (go-hyperliquid `ws.go:76-98`).

**Other hosts nofx calls.** Real Hyperliquid mainnet for candles, `allMids`, `meta`, `metaAndAssetCtxs`, `perpDexs`, `perpCategories`, `l2Book` in its market-data providers (hardcoded, read-only, harmless for a mirror because the data is the same); Binance, OKX, Bitget public APIs (`planning/market/client.go:32`); LLM providers. The wallet-connect flow in the web UI relays `approveAgent` / `approveBuilderFee` to real mainnet (`api/handler_hyperliquid_wallet.go:23-24`) and so cannot provision an agent on a mirror.

**TLS / hostname.** Go `net/http` default transport (honours `HTTPS_PROXY`, system roots). Plain `http://` works once the URL is patched.

## 3. Compatibility matrix

Cell legend: **S** = sent automatically at startup/connect; **L** = sent by the client's own trading/polling loop or by the helper every bot uses (market order, close, balance, positions); **a** = method exists, only sent if the caller invokes it; **-** = not present. For nofx the column covers nofx's own usage; go-hyperliquid exposes more (noted where relevant).

### 3.1 `POST /info`

| `type` | Python SDK | Rust SDK | nktkas | ccxt | Hummingbot | nofx |
|---|---|---|---|---|---|---|
| `meta` | S | S | a | - | S | S |
| `spotMeta` | S | S | a | S | - | S |
| `metaAndAssetCtxs` (+`dex`) | a | a | a | S, L | S, L | S (market data, hardcoded mainnet) |
| `spotMetaAndAssetCtxs` | a | a | a | S | - | - |
| `perpDexs` | S only with `perp_dexs` | - | a | S | - | L (xyz dex only) |
| `allPerpMetas` | - | - | a | - | S | - |
| `allMids` (+`dex`) | L | L (mainnet/testnet only) | a | - | - | L |
| `clearinghouseState` (+`dex`) | L | L | a | L | S, L | S, L |
| `spotClearinghouseState` | a (examples: S) | a | a | L (spot/unified) | L (unified only) | L |
| `openOrders` (+`dex`) | a | a | a | a | - | L |
| `frontendOpenOrders` | a | - | a | L | - | L |
| `orderStatus` (oid or cloid) | a | a (oid only) | a | L | L | L |
| `userFills` | a | a | a | L | L | L |
| `userFillsByTime` | a | - | a | L (with `since`) | - | - |
| `historicalOrders` | a | a | a | a | - | - |
| `userFees` | a | a | a | a | - | L |
| `userFunding` | a | a | a | a | L (120 s) | - |
| `fundingHistory` | a | a | a | a | - | - |
| `l2Book` | a | a | a | L | S | L |
| `recentTrades` | - | a | a | - | - | - |
| `candleSnapshot` | a | a | a | L | - | L (hardcoded mainnet) |
| `userAbstraction` | a | - | a | S | S, L | - |
| `extraAgents` | a | - | a | - | S (`api_wallet` mode) | L (agent != wallet) |
| `maxBuilderFee` | - | - | a | - | S (mainnet) | wallet UI only |
| `exchangeStatus` | - | - | a | a | - | - |
| `userNonFundingLedgerUpdates` | a | - | a | a | - | - |
| `referral` | a | a | a | - | - | - |
| `activeAssetData` | - | a | a | - | - | - |
| `userRateLimit`, `userRole`, `portfolio`, `subAccounts`, `userVaultEquities` | a | - | a | - | - | - |
| `batchClearinghouseStates` | - | a | - | - | - | - |

### 3.2 `POST /exchange`

| Action `type` | Python SDK | Rust SDK | nktkas | ccxt | Hummingbot | nofx |
|---|---|---|---|---|---|---|
| `order` | L | L | L | L | L | L |
| ... with `builder` | optional | optional | optional | **automatic** after approval | **automatic** on mainnet (`f` may be 0) | **always** (`f: 50`) |
| ... trigger (`t.trigger`) | a | a | a | a | - | L (SL/TP) |
| `cancel` | L | L | L | L | - | L |
| `cancelByCloid` | a | a | a | L (with clientOrderId) | L (only cancel path) | L (execution path) |
| `batchModify` | L (`modify_order`) | a | a | L (`editOrder`) | - | - |
| `modify` | - | - | a | - | - | - |
| `updateLeverage` | a | a | a | a | L | L (before every open) |
| `updateIsolatedMargin` | a | a | a | a | - | - |
| `scheduleCancel` | a | a | a | a | - | - |
| `approveBuilderFee` (user-signed) | a | a | a | **S (automatic)** | - | wallet UI -> real mainnet |
| `setReferrer` | a | a | a | **S (automatic)** | - | - |
| `approveAgent` (user-signed) | a | a | a | - | - | wallet UI -> real mainnet |
| `usdClassTransfer` (user-signed) | a | - (`spotUser` L1 instead) | a | a | - | - |
| `usdSend`, `spotSend`, `withdraw3` (user-signed) | a | a | a | a | - | - |
| `twapOrder`, `twapCancel` | - | - | a | a | - | - |
| `vaultTransfer`, `subAccountTransfer`, `createSubAccount`, `sendAsset` | a | partial | a | a | - | - |
| `noop` | a | - | a | - | - | - |

### 3.3 WebSocket

| Message | Python SDK | Rust SDK | nktkas | ccxt.pro | Hummingbot | nofx |
|---|---|---|---|---|---|---|
| connects at startup | yes unless `skip_ws` | on first subscribe | on transport construction | on first `watch*` | yes (2 connections) | never |
| `{"method":"ping"}` -> `{"channel":"pong"}` | 50 s | 50 s | 30 s, **reconnects if no pong in 10 s** | 20 s | 30 s (+ protocol ping) | - |
| needs `subscriptionResponse` echo | no (ignored) | no (ignored) | **yes (awaited, 10 s)** | for unsubscribe | no | - |
| `l2Book` | a | a | a | L | S | - |
| `trades` | a | a | a | a | S | - |
| `activeAssetCtx` / `activeSpotAssetCtx` | a | a | a | a | S | - |
| `allMids` | a | a | a | a | - | - |
| `bbo` | a | a | a | - | - | - |
| `candle` | a | a | a | a | - | - |
| `orderUpdates` | a | a | a | L | S | - |
| `userEvents` (channel `user`) | a | a | a | - | S, **subscribed as `type:"user"`** | - |
| `userFills` | a | a | a | L | - | - |
| `userFundings`, `userNonFundingLedgerUpdates` | a | a | a | - | - | - |
| `webData2` | a | a | - (`webData3`) | - | - | - |
| `notification` | - | a | a | - | - | - |
| `activeAssetData` | a | a | a | - | - | - |
| `clearinghouseState`, `spotState` (streams) | - | - | a | L (`watchPositions`, `watchBalance`) | - | - |
| `openOrders` (stream) | - | - | a | - | - | - |
| `{"method":"post"}` info/action | - | - | a | a (`*Ws` order methods) | - | - |

### 3.4 Configuration and signing

| | Python SDK | Rust SDK | nktkas | ccxt | Hummingbot | nofx |
|---|---|---|---|---|---|---|
| HTTP URL set by | constructor arg | enum (3 values) | constructor option | `urls.api.public`/`.private` | **hardcoded** | **hardcoded** |
| WS URL | derived (`/ws`) | derived (`/ws`) | separate option | separate `urls.api.ws.public` | **hardcoded** | n/a |
| `http://localhost:3001` reachable unmodified | yes | yes (`BaseUrl::Localhost`), port fixed | yes | yes | no | no |
| mainnet flag derived from | URL == mainnet | URL == mainnet | `isTestnet` option | `sandboxMode` option | mainnet URL constant in request URL | URL == mainnet (SDK) |
| L1 `source` when pointed at a mirror | `b` | `b` | `a` | `a` | `a` if mainnet constants patched | `b` if patched, `a` via DNS |
| `hyperliquidChain` on mirror | Testnet | Testnet | Mainnet | Mainnet | n/a | Testnet / Mainnet as above |
| `signatureChainId` | `0x66eee` | `0x66eee` | wallet chain id, default `0x1` | `0x66eee` | n/a | `0x66eee` seen for `approveAgent` (go-hyperliquid `exchange_others.go:862`); other actions **UNVERIFIED** |
| sends `expiresAfter` | always (null) | never | when set | when set | never | when set |
| sends `vaultAddress` | always (null) | always (null) | when set | when set | always (null) | when set |

## 4. Minimum surface

"Start, place an order, see the fill, read positions" against a mirror, in priority order. P0 = the client cannot get past this point without it. P1 = needed for the stated flow. P2 = called in the loop; an error is logged or degrades a feature but does not stop the flow (as far as the source shows).

### 4.1 nofx

Precondition: URL redirected (section 5, blocker B3).

| Pri | Surface | Exact requirement |
|---|---|---|
| P0 | `info meta` | `universe[]` with `name, szDecimals, maxLeverage` and **`marginTables`** as `[[id, {description: string, marginTiers: [{lowerBound, maxLeverage}]}], ...]`. Missing `marginTables` fails construction. |
| P0 | `info spotMeta` | Valid JSON with `universe[]` and `tokens[]` (may mirror mainnet verbatim). |
| P0 | Signature recovery for `source:"b"` **and** `"a"` | Patched nofx signs testnet; DNS-redirected nofx signs mainnet. |
| P0 | Builder field accepted | `order` with `builder {b:"0x891dc6...faaf0d", f:50}` must succeed without a prior `approveBuilderFee`, or nofx cannot place any order. |
| P0 | Agent authorisation, one of: (a) trader configured with wallet address == key address (check skipped); (b) `info extraAgents` returns `[{address, name, validUntil}]` containing the agent with `validUntil` in ms and in the future | Otherwise `CheckTradingAuthorization` blocks every open. |
| P1 | `info clearinghouseState` (no dex) | `marginSummary`, `crossMarginSummary` (`accountValue, totalMarginUsed, totalNtlPos, totalRawUsd`), `withdrawable`, `assetPositions[].position.{coin, szi, entryPx, liquidationPx, positionValue, unrealizedPnl, marginUsed, leverage{type,value}}`. Agent address must report <= 100 account value. |
| P2 | `info clearinghouseState` with `dex:"xyz"` | Valid empty state (errors are tolerated). |
| P1 | `info spotClearinghouseState` | `{"balances":[{coin,total,hold,...}]}`; empty list is fine in non-unified mode. |
| P1 | `exchange updateLeverage` | 200 with `{"status":"ok","response":{"type":"default"}}`. |
| P1 | `info openOrders` | Array of `{coin, oid, side, limitPx, sz, timestamp, ...}`; `[]` when none. |
| P1 | `exchange cancel` | `{"status":"ok","response":{"type":"cancel","data":{"statuses":["success"]}}}`. |
| P1 | `info allMids` | Object keyed by coin with decimal-string mids. |
| P1 | `exchange order` (IOC limit) | `{"status":"ok","response":{"type":"order","data":{"statuses":[{"filled":{"totalSz","avgPx","oid"}}]}}}` or `{"resting":{"oid"}}` / `{"error":"..."}`. `response.data` must be present on every ok. |
| P1 | `info userFills` | Rows with `coin, px, sz, side, time, dir, closedPnl, fee, feeToken, tid, oid, hash, startPosition, crossed`. This is how nofx "sees" the fill. |
| P2 | `exchange order` (trigger, reduce-only) | For SL/TP; must answer with a `resting` object, not a bare string. |
| P2 | `info frontendOpenOrders` | Adds `orderType` ("Stop Market", "Take Profit Market", "Limit"), `isTrigger`, `triggerPx`, `reduceOnly`. |
| P2 | `info orderStatus` | `{"status":"order","order":{"order":{...,"cloid"},"status","statusTimestamp"}}` / `{"status":"unknownOid"}`. |
| P2 | `info userFees` | `userCrossRate`, `userAddRate` decimal strings (required by the newer execution path). |
| P2 | `exchange cancelByCloid`, `info l2Book` | Execution path and grid features. |

Not needed: any WebSocket; `metaAndAssetCtxs`, candles (nofx fetches those from real mainnet regardless).

### 4.2 Hummingbot

Precondition: constants patched (section 5, blocker B2). Assumes the mainnet connector with patched constants, `arb_wallet` mode, HIP-3 left at its default.

| Pri | Surface | Exact requirement |
|---|---|---|
| P0 | `info meta` | Any 200 JSON (network check). |
| P0 | `info metaAndAssetCtxs` | `[{"universe":[{name, szDecimals, maxLeverage, isDelisted?}]}, [{markPx, oraclePx, funding, openInterest, ...}]]`, same length and order; **every `markPx` must contain a `.`**. |
| P0 | `info allPerpMetas` | List of `{universe, marginTables, collateralToken}`; a non-list makes HIP-3 silently empty, which is acceptable. Then `metaAndAssetCtxs` with `dex` per discovered dex. |
| P0 | WS `/ws`, public connection | Accept `subscribe` for `trades`, `l2Book`, `activeAssetCtx`; push `l2Book` `{coin, time, levels:[[{px,sz,n}],[...]]}`; answer protocol PINGs. |
| P0 | `info l2Book` | Same shape as the WS `data`. |
| P0 | WS private connection | Accept `{"type":"orderUpdates","user"}` and **`{"type":"user","user"}`** (alias of `userEvents`). |
| P0 | Signature recovery for `source:"a"`, action hashed in received key order (`a,b,p,s,r,t,c`), no `expiresAfter` | See blocker B1. |
| P1 | `info clearinghouseState` | `crossMarginSummary.accountValue`, `withdrawable`, `assetPositions[].position.{coin, szi, unrealizedPnl, entryPx (non-null), leverage.value}`. Also with `dex`. |
| P1 | `info userAbstraction` | Bare JSON string, e.g. `"default"`. |
| P1 | `info maxBuilderFee` | Bare JSON integer, e.g. `0`. |
| P1 | `exchange order` with `builder {b, f:0}` and cloid | Statuses must be `{"resting":{"oid"}}`, `{"filled":{"totalSz","avgPx","oid"}}` or `{"error":"..."}`. |
| P1 | WS `orderUpdates` push | `[{"order":{"coin","side","limitPx","sz","oid","timestamp","origSz","cloid"},"status":"open"|"filled"|"canceled"|...,"statusTimestamp"}]`, `status` drawn from the map in section 2.5. |
| P1 | WS `user` push | `{"channel":"user","data":{"fills":[{coin, px, sz, side, time, dir, closedPnl, fee, feeToken, tid, oid, hash, startPosition, crossed}]}}`; `dir` must start with `Open` or `Close`. |
| P1 | `info userFills` | REST fallback for the same fill rows. |
| P1 | `info orderStatus` (oid and cloid) | As nofx; unknown must be exactly `{"status":"unknownOid"}` with **no** `order` key. |
| P2 | `exchange cancelByCloid` | `"success"` or `{"error":"Order was never placed, already canceled, or filled. ..."}`; that exact sentence fragment is matched. |
| P2 | `exchange updateLeverage` | `status:"ok"`. |
| P2 | `info userFunding` | Array (may be empty) of `{time, hash, delta:{type:"funding", coin, usdc, szi, fundingRate}}`. |
| P2 | WS `trades`, `activeAssetCtx` pushes | `trades`: `[{coin, side, px, sz, time, hash, tid}]`; `activeAssetCtx`: `{coin, ctx:{markPx, oraclePx, funding, openInterest}}`. |
| P2 | `info extraAgents` | Only in `api_wallet` mode: list containing the agent address. |
| P2 | `info spotClearinghouseState` | Only if `userAbstraction` reports `unifiedAccount`/`portfolioMargin`. |

## 5. Live observations used above (mainnet, 2026-11-20)

Read-only, public, generic User-Agent, HLP vault address `0xdfc24b077bc1425ad1dea75bcb6f8158e10df303` and `0x000...0001` for user-scoped queries.

- All `/info` success responses carry `Content-Type: application/json`. Malformed or unknown `type` -> HTTP `422`, `text/plain; charset=utf-8`, body `Failed to deserialize the JSON body into the target type`.
- `userAbstraction` -> `"default"` (bare string). `maxBuilderFee` -> `0` (bare number). `extraAgents` -> `[]`.
- `exchangeStatus` -> `{"specialStatuses":null,"time":1795215616848}`: `time` is a JSON **number**. (A ccxt source comment shows it as a string; ccxt parses either.)
- `orderStatus` for an unknown oid or cloid -> `{"status":"unknownOid"}`.
- `clearinghouseState` top-level keys in live order: `marginSummary, crossMarginSummary, crossMaintenanceMarginUsed, withdrawable, assetPositions, time`.
- `spotClearinghouseState.balances[]` keys: `coin, token, total, hold, entryNtl`.
- `meta` keys: `universe, marginTables, collateralToken`; universe row keys seen: `name, szDecimals, maxLeverage, marginTableId, onlyIsolated, isDelisted, marginMode`. 56 of 235 perps had `midPx: null` in `metaAndAssetCtxs` (delisted markets); clients must and do tolerate null `midPx`.
- `allMids` includes outcome-market keys of the form `"#114910"` alongside perp names and `@n` spot keys.
- `perpDexs` -> `[null, {"name":"xyz","fullName","deployer","oracleUpdater":null,"feeRecipient","assetToStreamingOiCap":[[coin, cap], ...]}, ...]`.
- WebSocket:
  - No text greeting frame was received after connect.
  - `{"method":"ping"}` -> `{"channel":"pong"}`.
  - `subscribe {"type":"user","user":A}` -> `subscriptionResponse` echoing `{"type":"userEvents","user":A}`. A following `subscribe {"type":"userEvents","user":A}` -> `{"channel":"error","data":"Already subscribed: {\"type\":\"userEvents\",\"user\":\"0x...\"}"}`. So `user` is a server-side alias.
  - The echo is normalized with defaults added: `l2Book` -> `{"type":"l2Book","coin":"BTC","nSigFigs":null,"mantissa":null,"fast":false}`; `userFills` -> adds `"aggregateByTime":false`; `clearinghouseState` -> adds `"dex":""` (key order as shown).
  - `subscriptionResponse` precedes the first data frame; `userFills` then sends `{"isSnapshot":true,"user":A,"fills":[]}`; `orderUpdates` sent nothing until there was an update.
  - Duplicate unsubscribe -> `error` `Already unsubscribed: {...}`. Unknown subscription type -> `error` `Error parsing JSON into valid websocket request: <the full request JSON>`.
  - `post` info: request `{"method":"post","id":7,"request":{"type":"info","payload":{"type":"exchangeStatus"}}}` -> `{"channel":"post","data":{"id":7,"response":{"type":"info","payload":{"type":"exchangeStatus","data":{...}}}}}`.
  - `clearinghouseState` stream frame: `{"channel":"clearinghouseState","data":{"dex":"","user":A,"clearinghouseState":{...}}}`, pushed repeatedly.

No signed request was sent anywhere. `/exchange` response shapes in this document come from client source and comments only and are **UNVERIFIED** against live.

## 6. Blockers: where "change one URL" is not literally true

Ordered by how many users they affect.

**B1. The mirror cannot know which chain the client signed for.**
Python SDK, Rust SDK (Localhost), go-hyperliquid and anything built on them sign `source:"b"` / `"Testnet"` when the URL is not the mainnet literal; nktkas, ccxt and patched-mainnet Hummingbot sign `"a"` / `"Mainnet"`. For L1 actions `source` is not in the request body, so a single recovery attempt yields a wrong but well-formed address half the time.
*Smallest workaround (server-side, no client change):* recover twice (`a` and `b`) and accept whichever recovered address is a known account or registered agent; if both or neither are known, apply a documented default. For user-signed actions read `hyperliquidChain` and `signatureChainId` from the action and accept both chains and any chain id. Reject nothing on chain grounds. This must be in the first release or the official Python SDK does not work.
Related: the action must be re-hashed from msgpack in the **key order the client sent** (order-wire key order differs: `a,b,p,s,r,t[,c]`; Hummingbot always sends `c`), `r`/`s` must be accepted without zero padding, and `vaultAddress`/`expiresAfter` must be accepted as null or absent. Hummingbot never includes `expiresAfter` in the hash.

**B2. Hummingbot has no URL setting.**
*Smallest workaround:* a four-line patch to `hyperliquid_perpetual_constants.py` (`PERPETUAL_BASE_URL`, `PERPETUAL_WS_URL`, and optionally the two testnet constants), applied by `sed` in a derived Docker image. Shadowbook should ship that patch/Dockerfile. No-patch alternative: map `api.hyperliquid.xyz` to the mirror in the container's hosts file and have the mirror terminate TLS with a certificate from a CA added to the container trust store; signing then stays mainnet. That is heavier and also hijacks any other use of the host in that container.

**B3. nofx has no URL setting and hardcodes the host in at least eight places.**
*Smallest workaround:* patch `trader/hyperliquid/trader.go:112-115` so the trader's `apiURL` comes from an environment variable; that covers the SDK client, the authorization check and the direct account-info helper. xyz-dex paths (`trader_orders.go:435`, `:603`, `:698`, `:840`, `:1008`, `trader_sync.go:66`) need the same change only if HIP-3 assets are traded. Leave the market-data providers on real mainnet. Because nofx is AGPL, Shadowbook should publish this as a documented patch or upstream PR (an env override), not vendor modified nofx code. No-patch alternative: hosts-file + trusted CA as in B2, with Docker `extra_hosts`.

**B4. Rust SDK only reaches `http://localhost:3001`, and its market-order helpers refuse non-production URLs.**
`BaseUrl` is a closed enum; `market_open`/`market_close` return `Invalid base URL` for `Localhost`.
*Smallest workaround:* default Shadowbook to `127.0.0.1:3001` so `BaseUrl::Localhost` works (changing an enum variant is the Rust equivalent of changing the URL); document that market helpers need an explicit IOC `order` or a one-line assignment to the public `http_client.base_url` field plus an upstream fix. For remote mirrors: inject a `reqwest::Client` with a DNS override and trusted CA.

**B5. Builder fees are attached without the user asking.**
nofx always; Hummingbot on mainnet (possibly with `f:0`); ccxt after its automatic `approveBuilderFee`. Mainnet rejects unapproved builders with an error containing `Builder fee has not been approved` (string taken from nofx's matcher; **UNVERIFIED** live).
*Smallest workaround:* default policy "accept any builder, charge the stated fee to the paper account" (or charge nothing), with `approveBuilderFee` accepted as a no-op and `maxBuilderFee` answering with a number. Make strict mainnet behaviour opt-in.

**B6. ccxt sends two signed actions nobody asked for.**
`approveBuilderFee` (user-signed, Mainnet, `0x66eee`) and `setReferrer` (`CCXT1`) on first authenticated use.
*Smallest workaround:* implement both as accepted no-ops returning `{"status":"ok","response":{"type":"default"}}`. Returning `status:"err"` is also survivable (ccxt swallows both errors and drops the builder).

**B7. Agent wallets cannot be approved through the usual UI.**
nofx and Hummingbot (`api_wallet` mode) verify the agent via `extraAgents` before trading; the real approval is a user-signed `approveAgent` normally produced by app.hyperliquid.xyz or nofx's own wallet flow, both of which talk to real mainnet.
*Smallest workaround:* support `approveAgent` on `/exchange` (the Python SDK's `approve_agent()` can send it to the mirror), plus an out-of-band way to register an agent (CLI/config), and serve `extraAgents` with a future `validUntil` in ms. Simplest user advice: on the mirror, use one key and set the account address to that key's own address; both clients skip the check.

**B8. The WebSocket URL is a second setting for ccxt and nktkas** (and nktkas has a third, `rpcUrl`, for explorer calls that a mirror will not serve).
*Workaround:* none server-side; document the two-line config. Serve WS at `/ws` on the same origin so derived-URL clients need nothing.

**B9. Unfunded accounts and startup guards.**
The Python SDK examples abort on zero equity (and crash formatting the message for a dotless host); nofx refuses an agent address holding more than 100 USDC.
*Workaround:* auto-create accounts with a default paper balance on first sight of an address in a **signed** request or via explicit funding, but report zero for addresses that have only ever appeared as a query subject, or make the default funding rule configurable. This interacts with B1 (an unknown recovered address) and needs a deliberate design.

**B10. Response-header and path strictness.**
nktkas rejects any response without `Content-Type: application/json`. nofx's status-checking transport only engages when the path is exactly `/exchange`. The Python SDK concatenates paths, so users must not add a trailing slash.
*Workaround:* always send `application/json` on 2xx, mount at the root path, and tolerate `//info` and `//exchange`.

**B11. Things a mirror cannot offer.**
Deposits and withdrawals through the Arbitrum bridge, HyperEVM RPC (`rpc.hyperliquid.xyz`), explorer endpoints, real builder/referral state, sub-account and vault history. `withdraw3`, `usdSend`, `spotSend` and friends should return a clear `status:"err"` string or be simulated ledger-only; no studied client calls them automatically.

## 7. Open questions

1. When both `a` and `b` recover to unknown addresses (first request from a new bot), which one becomes the account? Options: require pre-registration; trust `vaultAddress`/an account hint; prefer `b` for non-mainnet hosts. Needs a decision before B1 can be implemented.
2. What does mainnet return in `statuses[]` for a standalone trigger order with `grouping:"na"` - `{"resting":{"oid"}}` or the bare string `"waitingForTrigger"`? nofx (via go-hyperliquid) and Hummingbot can only handle the object form. Needs a signed test on testnet or a primary-source capture.
3. Exact mainnet error strings for: unapproved builder, unknown agent/user (`User or API Wallet 0x... does not exist.` per a ccxt comment), bad nonce, cancel of an unknown order. Clients match these by substring.
4. Does the base Hummingbot connector framework issue any request not visible in the connector directory (time sync, rate oracle, candles) that would hit the patched host? The sparse checkout excluded those modules.
5. Is `Info(... perp_dexs=[...])`-style HIP-3 support in scope for v1? Hummingbot and ccxt both enumerate builder dexes at startup by default; answering `perpDexs` with `[null]` and `allPerpMetas` with only the main dex would cut the surface considerably but hides HIP-3 markets.
6. Should the mirror emit the `Websocket connection established.` text frame? Live did not on 2026-11-20; the Python SDK still special-cases it.

## Python test server and failure recovery (main, after 0.1.1)

The Python package passes a recording file or directory through to `serve --replay`.
The admin health check and calls to `Server.admin` use an explicitly supplied
`--admin-token`. A server started for a test ignores an ambient token.

In strategy mode, clients created by `Server.clients()` use an exchange-time
nonce source shared by clients of that server. The next nonce is the greater
of the current exchange timestamp and one more than the last nonce. SDK 0.24.x
reads the timestamp inside the signing method, so only timestamp-reading
methods on that instance use the private source. The module and other clients
retain their own time. The signed wire request and server nonce validation are
unchanged. See `packaging/pypi/tests/test_package.py`.

The admin-only `/shadowbook/chaos/once` rule matches a client ID in an HTTP
order batch after the existing HTTP refusal and rate-limit checks. `refuse`
returns 502 before dispatch. `lostReply` dispatches normally and substitutes
502 for the reply. In both cases the rule is claimed once. The failure applies
to the HTTP batch, never to an individual leg within it. Websocket actions
and unrelated requests leave the rule alone. See `crates/sb-server/tests/chaos.rs`.
