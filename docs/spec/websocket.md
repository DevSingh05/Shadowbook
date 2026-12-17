# WebSocket spec

Status: research notes, 2026-11-20. Sources: official docs (`for-developers/api/websocket/*`, `rate-limits-and-user-limits`), the official Python SDK, and live read-only sessions against `wss://api.hyperliquid.xyz/ws` on that date. Where docs and live disagree, live is stated and the difference is listed in section 10. Anything not observed live is marked **UNVERIFIED**. No signed request was sent, so `post` with `type:"action"` is documented from the docs only.

All server frames are JSON text frames with compact separators (no spaces). Every server frame is an object with a `channel` key; all but `pong` also have `data`.

## 1. Connection

| Item | Value |
|---|---|
| URL | `wss://api.hyperliquid.xyz/ws` (testnet `wss://api.hyperliquid-testnet.xyz/ws`). SDKs derive it from the HTTP base URL as `ws` + `base_url[4:]` + `/ws`, so the mirror must serve `/ws` on the same host and port as HTTP. |
| Greeting | None. The server sends nothing until the client does. (The Python SDK tolerates a text frame `Websocket connection established.`; mainnet did not send it.) |
| Handshake response headers | `access-control-allow-origin: *`, `vary: origin`, `vary: access-control-request-method`, `vary: access-control-request-headers`, `access-control-expose-headers: *`. Not needed by any SDK. |
| Frames from client | JSON text. Whitespace inside the JSON is accepted. |
| Auth | None. Any address can be subscribed to by anyone. |
| Protocol-level ping | Answered with a protocol pong (RTT ~170-250 ms), but it does **not** keep the connection alive. |

## 2. Heartbeat and idle timeout

Client sends `{"method":"ping"}`, server answers `{"channel":"pong"}` (no `data` key). Extra keys in the ping are ignored (`{"method":"ping","id":5}` gets a plain pong).

The server closes a connection 60 s after the last frame that counts as activity. Observed:

| Scenario | Closed at | What it shows |
|---|---|---|
| Connect, send nothing | 60.4 s | Timer starts at connect. |
| JSON ping at 30 s | 90.5 s | A pong resets the timer. |
| Protocol pings at 20 s and 40 s (answered) | 60.7 s | Protocol ping/pong does not reset it. |
| Subscribe to a silent user channel at 10 s (ack + empty snapshot sent) | 60.6 s | The ack and the on-subscribe snapshot do not reset it. |
| Same at 30 s | 60.5 s | Same. |
| `post` info request at 40 s (answered) | 60.5 s | A `post` response does not reset it. |
| Two `error` frames at 20 s and 40 s | 60.5 s | Error frames do not reset it. |
| `l2Book` subscription pushing every ~12 s | still open at 125 s | Streamed channel data resets it. |

Rule for the mirror: keep a per-connection deadline of 60 s, start it at accept, and push it out only when sending a `pong` or a streamed (non-snapshot) channel message.

Close: in 5 of 7 timeout runs the server sent a close frame with code `1000` and reason `Inactive`; in 2 of 7 the TCP connection dropped with no close frame. Send `1000` / `Inactive`.

Client intervals in the wild: Python SDK and Rust SDK ping every 50 s, Hummingbot every 30 s.

## 3. Client messages

```json
{"method":"subscribe","subscription":{...}}
{"method":"unsubscribe","subscription":{...}}
{"method":"ping"}
{"method":"post","id":<u64>,"request":{"type":"info"|"action","payload":{...}}}
```

Any other `method`, a missing field, a wrong type or text that is not JSON gets the parse error of section 8.

## 4. Subscribe, ack, unsubscribe

Ack, sent before any data for that subscription:

```json
{"channel":"subscriptionResponse","data":{"method":"subscribe","subscription":{"type":"trades","coin":"SOL"}}}
```

`data.subscription` is the subscription as the server normalised it, not an echo of the client's bytes:

| Sent | Echoed `subscription` |
|---|---|
| `{"type":"l2Book","coin":"SOL"}` | `{"type":"l2Book","coin":"SOL","nSigFigs":null,"mantissa":null,"fast":false}` |
| `{"type":"l2Book","coin":"HYPE","nSigFigs":5,"mantissa":5,"fast":true}` | same keys, same order as the row above |
| `{"type":"l2","c":"BTC"}` | `{"type":"l2","c":"BTC","s":null,"m":null}` |
| `{"type":"candle","coin":"SOL","interval":"1m"}` | `{"type":"candle","interval":"1m","coin":"SOL"}` (key order changes) |
| `{"type":"userFills","user":U}` | `{"type":"userFills","user":U,"aggregateByTime":false}` |
| `{"type":"clearinghouseState","user":U}` | `{"type":"clearinghouseState","dex":"","user":U}` |
| `{"type":"openOrders","user":U}` | `{"type":"openOrders","dex":"","user":U}` |
| `{"type":"twapStates","user":U}` | `{"type":"twapStates","dex":"","user":U}` |
| `{"type":"spotState","user":U}` | `{"type":"spotState","user":U,"ignorePortfolioMargin":false}` |
| `{"type":"user","user":U}` | `{"type":"userEvents","user":U}` (`user` is an accepted alias; Hummingbot uses it) |
| `{"type":"trades","coin":"ENA","extra":true}` | `{"type":"trades","coin":"ENA"}` (unknown keys dropped, no error) |
| user address in upper-case hex | lower-cased |
| `{"type":"allMids"}` | `{"type":"allMids"}` (no `dex` key added) |
| `{"type":"allMids","dex":"xyz"}` | `{"type":"allMids","dex":"xyz"}` |

Unsubscribe ack has the same shape with `"method":"unsubscribe"` and the normalised subscription. Matching is on the normalised subscription, so:

- `unsubscribe {"type":"l2Book","coin":"PURR/USDC"}` does **not** cancel a subscription made with `nSigFigs:3`; it returns `Already unsubscribed` and the stream continues.
- `unsubscribe {"type":"user",...}` cancels a `userEvents` subscription.
- `l2Book` with and without `fast:true` are two separate subscriptions on the same coin and can coexist; both arrive on channel `l2Book`.

Frames already in flight can arrive after the unsubscribe ack.

## 5. Channels

Legend for "Snapshot": **yes** = a data frame is sent immediately after the ack. **no** = the first data frame is the next regular push.

| Subscription `type` | Required | Optional | `channel` of data frames | Snapshot on subscribe | Push cadence observed |
|---|---|---|---|---|---|
| `allMids` | - | `dex` | `allMids` | no | every ~12 s, first frame up to 12 s after the ack |
| `l2Book` | `coin` | `nSigFigs`, `mantissa`, `fast` | `l2Book` | yes | ~12.3 s (`fast:false`), ~0.54 s (`fast:true`) |
| `l2` | `c` | `s`, `m` | `l2` | yes (`{"s":...}`) | diff every ~0.54 s |
| `trades` | `coin` | - | `trades` | yes, 30 most recent trades | one frame per block that has trades in the coin |
| `bbo` | `coin` | - | `bbo` | no | one frame per block in which best bid or ask changed |
| `candle` | `coin`, `interval` | - | `candle` | no | when the candle changes: 0.3-2 s apart on BTC `1m`, nothing while the coin is idle (40 s of silence observed on a quiet spot pair) |
| `activeAssetCtx` | `coin` | - | `activeAssetCtx` (perp) or `activeSpotAssetCtx` (spot) | yes | ~1 s, sent even when unchanged |
| `activeAssetData` | `user`, `coin` | - | `activeAssetData` | yes | ~5 s |
| `notification` | `user` | - | `notification` | no | on event |
| `webData3` | `user` | - | `webData3` | yes | ~5 s |
| `webData2` | - | - | - | **rejected on mainnet**, see 5.11 | - |
| `clearinghouseState` | `user` | `dex` | `clearinghouseState` | yes | ~5 s |
| `openOrders` | `user` | `dex` | `openOrders` | yes | on change, plus ~5 s repeats of the same content |
| `orderUpdates` | `user` | - | `orderUpdates` | no | on event |
| `userEvents` (alias `user`) | `user` | - | `user` | no | on event |
| `userFills` | `user` | `aggregateByTime` | `userFills` | yes, `isSnapshot:true` | on fill |
| `userFundings` | `user` | - | `userFundings` | yes, `isSnapshot:true` | hourly, after funding |
| `userNonFundingLedgerUpdates` | `user` | - | `userNonFundingLedgerUpdates` | yes, `isSnapshot:true` | on event |
| `userTwapSliceFills` | `user` | - | `userTwapSliceFills` | yes, `isSnapshot:true` | on fill |
| `userTwapHistory` | `user` | - | `userTwapHistory` | yes, `isSnapshot:true` | on event |
| `twapStates` | `user` | `dex` | `twapStates` | yes | ~5 s |
| `spotState` | `user` | `isPortfolioMargin` (echoed as `ignorePortfolioMargin`) | `spotState` | yes | ~5 s |
| `allDexsClearinghouseState` | `user` | - | `allDexsClearinghouseState` | yes | ~5 s |
| `fastAssetCtxs` | - | - | `fastAssetCtxs` | first frame is the snapshot (~0.15 s after ack) | ~1 s diffs |

Also documented, not probed (**UNVERIFIED** live): `pac`, `sac`, `allDexsAssetCtxs`, `outcomeMetaUpdates`.

`isSnapshot` rule (live): the snapshot frame has `"isSnapshot":true` as the **first** key. Streaming frames **omit the key**; they do not send `false`. Applies to `userFills`, `userFundings`, `userNonFundingLedgerUpdates`, `userTwapSliceFills`, `userTwapHistory`.

Coin strings are case-sensitive and use the same naming as `/info`: perps `BTC`, builder-dex perps `xyz:XYZ100`, spot `PURR/USDC` or `@107`. `data.coin` echoes the string the client subscribed with (`@107` stays `@107`).

### 5.1 allMids

```json
{"channel":"allMids","data":{"mids":{"#114910":"0.5","#114911":"0.5","#114920":"0.130905", ...}}}
{"channel":"allMids","data":{"dex":"xyz","mids":{"xyz:AAOI":"...","xyz:AAPL":"...", ...}}}
```

- Without `dex`: no `dex` key in data; contains first-dex perps, spot (`@n`, `PURR/USDC`) and outcome (`#n`) mids, ~25 kB per frame.
- With `dex`: `dex` key first, then `mids` for that dex only.
- An unknown `dex` is acked and then never sends data (no error).
- Docs mark `allMids` deprecated in favour of `fastAssetCtxs`. Every SDK still uses it.

### 5.2 l2Book

```json
{"channel":"l2Book","data":{"coin":"BTC","time":1795215401900,"levels":[[{"px":"59122.0","sz":"5.61252","n":19}, ...],[{"px":"59123.0","sz":"0.5","n":2}, ...]]}}
{"channel":"l2Book","data":{"coin":"BTC","time":1795215695887,"levels":[[...5 bids...],[...5 asks...]],"fast":true}}
```

- `levels[0]` bids, best (highest) first; `levels[1]` asks, best (lowest) first. `px`, `sz` strings; `n` number of resting orders at the level.
- Every frame is a full snapshot of the visible range. Up to 20 levels per side by default, 5 per side with `fast:true`.
- `fast` key is present (as `true`, last key) only on frames of a `fast:true` subscription; absent otherwise.
- `time` is the block time of the state shown, ms.
- `nSigFigs` 2-5 or null, `mantissa` 1, 2 or 5 and only with `nSigFigs:5` (`mantissa:5` verified, `2` verified). Aggregated books are also 20 levels per side.
- `fast` is not in the docs. It is echoed in every ack, so it is a real parameter.

### 5.3 l2 (snapshot + diffs)

```json
{"channel":"l2","data":{"s":{"coin":"BTC","time":1795215401900,"levels":[[...20...],[...20...]]}}}
{"channel":"l2","data":{"u":{"c":"xyz:XYZ100","t":1795215807827,"l":[[{"p":"25366.0","s":"6.2046"}],[{"p":"25375.0","s":"3.6114"}]],"r":[[],[]]}}}
{"channel":"l2","data":{"c":"VZO7TgQxDEX/JfXI8jN2toRfoENT0VIgoFvtv+OVkDMuR2ducnyt..."}}
```

- First frame `{"s": WsBook}` with `n` per level. Later frames are exactly one of `{"u": diff}` or `{"c": "<base64>"}`; the server picks per frame (small diffs go out as `u`).
- `c` decodes as base64 then raw DEFLATE (no zlib header; `wbits=-15`) then JSON, giving the same object as `u`. Example decoded: `{"c":"ENA","t":1795215808889,"l":[[{"p":"0.099561","s":"9913.0"}],[{"p":"0.099614","s":"51234.0"},{"p":"0.099657","s":"2031.0"}]],"r":[[],[1,19]]}`.
- Apply: per side, delete the levels at indexes `r[side]` of the **previous** book (0 = best), then insert or overwrite each `l[side]` entry by price, then re-sort. A removal is always expressed through `r`; no zero-size entries were seen in `l`.
- Diffs carry no `n`. The book stays at 20 levels per side: levels that scroll out of range are removed through `r`, levels that scroll in arrive in `l`.
- Verified: replaying the diffs reproduces every `l2Book` frame of the same block time exactly (px and sz), for both `fast` and default.

### 5.4 trades

```json
{"channel":"trades","data":[{"coin":"SOL","side":"A","px":"69.347","sz":"0.66","time":1795215430866,"hash":"0xed0e27bc3d15fcefee8704493d3ed00202c100a1d8191bc190d6d30efc19d6da","tid":576622015178212,"users":["0xa7ee50426a609c0829c0b810e261e3f400e8345c","0x7b7f72a28fe109fa703eeed7984f2a8a68fedee2"]}]}
```

Key order: `coin, side, px, sz, time, hash, tid, users`.

- `side`: `"B"` taker bought (hit the ask), `"A"` taker sold.
- `users`: `[buyer, seller]`, lower-case addresses. Taker is `users[0]` when `side=="B"`, else `users[1]`.
- `hash`: transaction hash of the taker's action, or 64 zeros for TWAP slice fills (docs: "TWAP fills have a hash of 0").
- `tid`: number, up to 50 bits (fits a JSON double). Docs: hash of `(buyer_oid, seller_oid)`; unique key is `(time, coin, tid)`.
- `time`: block time, ms.
- First frame after the ack: the 30 most recent trades, oldest first, with no marker that it is a snapshot. Stream frames contain only trades of one block and never repeat a snapshot trade.

### 5.5 bbo

```json
{"channel":"bbo","data":{"coin":"SOL","time":1795215431140,"bbo":[{"px":"69.332","sz":"13.0","n":1},{"px":"69.333","sz":"1015.35","n":2}]}}
```

`bbo` is `[bid, ask]`; either can be `null` on an empty side (docs; `null` not observed live, **UNVERIFIED**). Sent only on blocks where the pair changed: zero of 1676 consecutive BTC frames were identical to the previous one.

### 5.6 candle

```json
{"channel":"candle","data":{"t":1795215420000,"T":1795215479999,"s":"SOL","i":"1m","o":"69.345","c":"69.348","h":"69.35","l":"69.344","v":"12.57","n":10}}
```

`data` is a single object (the docs say `Candle[]`; live is an object). `t`/`T` open and close ms, `n` trade count as a number, prices and volume strings. Each frame is the current state of the in-progress candle. Intervals: `1m 3m 5m 15m 30m 1h 2h 4h 8h 12h 1d 3d 1w 1M`; any other value is a parse error. Two intervals on one coin are two subscriptions and both arrive on channel `candle`; route by `data.s` + `data.i`.

### 5.7 activeAssetCtx

```json
{"channel":"activeAssetCtx","data":{"coin":"SOL","ctx":{"funding":"-0.0000158768","openInterest":"4303586.4000000013","prevDayPx":"73.216","dayNtlVlm":"262549387.6117399931","premium":"-0.0005605591","oraclePx":"69.395","markPx":"69.347","midPx":"69.3475","impactPxs":["69.347","69.3561"],"dayBaseVlm":"3742437.8100000005"}}}
{"channel":"activeSpotAssetCtx","data":{"coin":"@107","ctx":{"prevDayPx":"67.1","dayNtlVlm":"140712479.0496501625","markPx":"61.566","midPx":"61.5655","circulatingSupply":"301492761.164275229","coin":"@107","totalSupply":"998706961.712272048","dayBaseVlm":"2244771.2499999995"}}}
```

A spot coin is subscribed with `type:"activeAssetCtx"` and answered on channel `activeSpotAssetCtx`. `ctx` has the same fields as the matching element of `metaAndAssetCtxs` / `spotMetaAndAssetCtxs`.

### 5.8 activeAssetData

```json
{"channel":"activeAssetData","data":{"user":"0x469f...d7d8","coin":"BTC","leverage":{"type":"cross","value":20},"maxTradeSzs":["0.33871","0.33871"],"availableToTrade":["1000.0","1000.0"],"markPx":"59047.0"}}
```

Perps only. A spot coin or unknown coin returns `Invalid subscription` (section 8). `leverage.value` is a number. Isolated leverage adds `rawUsd` as in the `activeAssetData` info response (**UNVERIFIED** on WS).

### 5.9 notification

```json
{"channel":"notification","data":{"notification":"Resting order filled: Bought 13001 BLUR at $0.007432"}}
```

Free text for the UI. No snapshot.

### 5.10 webData3

```json
{"channel":"webData3","data":{"userState":{"agentAddress":null,"agentValidUntil":null,"cumLedger":"100012020.9399999976","serverTime":1795215636614,"isVault":true,"user":"0x469f...d7d8"},"perpDexStates":[{"totalVaultEquity":"0.0","perpsAtOpenInterestCap":["CANTO","FTM", ...]},{"totalVaultEquity":"0.0"}, ...]}}
```

One `perpDexStates` entry per perp dex in `perpDexs` order. `perpsAtOpenInterestCap` and `leadingVaults` are omitted when empty.

### 5.11 webData2

Mainnet rejects it:

```json
{"channel":"error","data":"Error parsing JSON into valid websocket request: {\"method\":\"subscribe\",\"subscription\":{\"type\":\"webData2\",\"user\":\"0x469f...d7d8\"}}"}
```

Checked twice with different addresses. The Python and Rust SDKs still define `webData2`; a client that subscribes to it against mainnet gets only this error frame. The mirror should do the same. The old `webData2` shape is in the SDK types only (**UNVERIFIED**, cannot be captured any more).

### 5.12 clearinghouseState

```json
{"channel":"clearinghouseState","data":{"dex":"","user":"0x469f...d7d8","clearinghouseState":{"marginSummary":{"accountValue":"1000.0","totalNtlPos":"0.0","totalRawUsd":"1000.0","totalMarginUsed":"0.0"},"crossMarginSummary":{"accountValue":"1000.0","totalNtlPos":"0.0","totalRawUsd":"1000.0","totalMarginUsed":"0.0"},"crossMaintenanceMarginUsed":"0.0","withdrawable":"1000.0","assetPositions":[],"time":1795215630580}}}
```

Inner `clearinghouseState` is the `/info` `clearinghouseState` response (see `fixtures/info/clearinghouseState.response.json`), same key order, including `time`. `dex` is `""` for the first dex. An unknown `dex` drops the connection (section 8).

`allDexsClearinghouseState`: `{"user":U,"clearinghouseStates":[["",{...}],["abcd",{...}], ...]}`, one `[dexName, state]` pair per dex.

### 5.13 openOrders

```json
{"channel":"openOrders","data":{"dex":"ALL_DEXS","user":"0x9aa5...58af","orders":[{"coin":"xyz:NVDA","side":"A","limitPx":"129.95","sz":"212.09","oid":612023286474,"timestamp":1795216398197,"triggerCondition":"N/A","isTrigger":false,"triggerPx":"0.0","children":[],"isPositionTpsl":false,"reduceOnly":false,"orderType":"Limit","origSz":"212.09","tif":"Alo","cloid":null}]}}
```

- Rows have the `frontendOpenOrders` shape (16 keys, `cloid` present and `null` when unset), **not** the shorter `/info` `openOrders` shape.
- Every frame is the full current list. Empty: `"orders":[]`.
- `dex:"ALL_DEXS"` is accepted and returns orders across all dexs.

### 5.14 orderUpdates

```json
{"channel":"orderUpdates","data":[{"order":{"coin":"xyz:NVDA","side":"A","limitPx":"129.94","sz":"235.389","oid":612023321959,"timestamp":1795216400258,"origSz":"235.389"},"status":"open","statusTimestamp":1795216400258}]}
{"channel":"orderUpdates","data":[{"order":{"coin":"@107","side":"B","limitPx":"61.342","sz":"163.02","oid":612019513221,"timestamp":1795215952008,"origSz":"163.02"},"status":"canceled","statusTimestamp":1795215953024}]}
```

- `data` is an array. No snapshot of existing orders on subscribe.
- `order` keys in order: `coin, side, limitPx, sz, oid, timestamp, origSz`, then `cloid` only when the order has one. Without a cloid the key is **absent**, not `null` (4 of 4 observed updates). With a cloid: `"cloid":"0x..."` (docs and SDK; not observed live, **UNVERIFIED**).
- `sz` is the remaining size at the time of the update; `status` takes the `orderStatus` values (`open`, `filled`, `canceled`, `triggered`, `rejected`, `marginCanceled`, ...); only `open` and `canceled` were observed.
- Readable for any address without auth.

### 5.15 userEvents (channel `user`)

Data frames use `"channel":"user"`. `data` is an object with exactly one key:

```json
{"channel":"user","data":{"fills":[{"coin":"ZRO","px":"1.1628","sz":"170.0","side":"A","time":1795215590769,"startPosition":"22163.8","dir":"Close Long","closedPnl":"-8.1447","hash":"0xf2e9...b873","oid":612015964476,"crossed":false,"fee":"0.0","tid":893387628130680,"feeToken":"USDC","twapId":null}]}}
{"channel":"user","data":{"funding":{"time":1795215600008,"coin":"BTC","usdc":"0.074131","szi":"-0.10023","fundingRate":"0.0000125","nSamples":null}}}
{"channel":"user","data":{"nonUserCancel":[{"coin":"MINA","oid":612015931787}]}}
```

- `fills`: array of fills, same row shape as 5.16.
- `funding`: one object per coin per funding event (177 separate frames for one account at the top of the hour).
- `nonUserCancel`: array of `{coin, oid}`.
- `liquidation`: `{lid, liquidator, liquidated_user, liquidated_ntl_pos, liquidated_account_value}` per docs; not observed, **UNVERIFIED**.
- No snapshot.

### 5.16 userFills

```json
{"channel":"userFills","data":{"isSnapshot":true,"user":"0x010461c1...703a","fills":[ ...up to N rows, oldest first... ]}}
{"channel":"userFills","data":{"user":"0x010461c1...703a","fills":[{"coin":"kFLOKI","px":"0.016154","sz":"987.0","side":"A","time":1795215567660,"startPosition":"1487906.0","dir":"Close Long","closedPnl":"-1.349229","hash":"0x033a...039d","oid":612015799376,"crossed":true,"fee":"0.002295","tid":668683271834815,"feeToken":"USDC","twapId":null}]}}
```

- Fill row keys in order: `coin, px, sz, side, time, startPosition, dir, closedPnl, hash, oid, crossed, fee, tid, feeToken, twapId`. `twapId` is always present (`null` for ordinary fills). `builderFee` (right after `fee`), `cloid` and `liquidation` (between `tid` and `feeToken`) appear only when applicable, as in `/info` `userFills` (that order seen live on `/info`; on WS **UNVERIFIED**).
- Snapshot: recent fills oldest first. An active account returned 30 rows, quieter accounts 2 and 6; the cap looks like 30 but the selection rule is **UNVERIFIED**. An account with no fills gets `"fills":[]`.
- The snapshot frame is sent even when empty. Streaming frames have no `isSnapshot` key.
- `aggregateByTime:true` is accepted and echoed.

### 5.17 userFundings

```json
{"channel":"userFundings","data":{"isSnapshot":true,"user":U,"fundings":[{"time":1795212000074,"coin":"ZETA","usdc":"-0.147223","szi":"434929.8","fundingRate":"0.0000125","nSamples":null}, ...]}}
{"channel":"userFundings","data":{"user":U,"fundings":[ ...one row per coin... ]}}
```

Snapshot held 100 rows for an active account, 9 for a quiet one, `[]` for an unused address. One streaming frame at the top of the hour carried all 177 coins of that account. `nSamples` is present and `null`.

### 5.18 userNonFundingLedgerUpdates

```json
{"channel":"userNonFundingLedgerUpdates","data":{"isSnapshot":true,"user":U,"nonFundingLedgerUpdates":[{"time":1743346768761,"hash":"0xfcd9...e1ad","delta":{"type":"vaultDeposit","vault":"0x0104...703a","usdc":"14523232.8222349994"}}, ...]}}
{"channel":"userNonFundingLedgerUpdates","data":{"user":U,"nonFundingLedgerUpdates":[]}}
```

- Rows are `{time, hash, delta}` with `delta.type`-tagged bodies, same as `/info` `userNonFundingLedgerUpdates`. Types seen live: `vaultDeposit`, `vaultWithdraw`, `vaultCreate`, `send`, `borrowLend`, `spotTransfer`. `send` and `borrowLend` are not in the docs' type list.
- Snapshot capped at 100 rows (observed 100, 39).
- A streaming frame with an empty array was observed (sent together with the hourly `userFundings` frame). Clients must tolerate `[]`.

### 5.19 userTwapSliceFills, userTwapHistory, twapStates, spotState

```json
{"channel":"userTwapSliceFills","data":{"isSnapshot":true,"user":U,"twapSliceFills":[]}}
{"channel":"userTwapHistory","data":{"isSnapshot":true,"user":U,"history":[]}}
{"channel":"twapStates","data":{"dex":"","user":U,"states":[]}}
{"channel":"spotState","data":{"user":U,"spotState":{"balances":[]}}}
```

Non-empty rows per docs (**UNVERIFIED** live): `twapSliceFills[i] = {"fill": <fill row>, "twapId": <number>}`; `history[i] = {"state":{...},"status":{"status","description"},"time"}`; `states[i] = [twapId, TwapState]`.

### 5.20 fastAssetCtxs

`{"channel":"fastAssetCtxs","data":"<base64>"}`; `data` is a string, decoded like `l2`'s `c`. First frame is the full map (`{"BTC":{"markPx":"...","midPx":"..."}, ...}`, ~25 kB encoded), later frames only coins and fields that changed.

Shadowbook relays this channel rather than rebuilding it: the first local subscriber opens one upstream connection subscribed to `fastAssetCtxs` (no request weight, unlike a `metaAndAssetCtxs` read per dex per second), and each local subscription gets the full map, then each second the fields that changed since what it was last sent. Checked against mainnet on 2026-11-21 side by side for 8 s: same 1,834 coins in the snapshot, same delta sizes, identical state at the end. Differences: the first frame on a cold start comes after the upstream connect (~0.8 s, against ~0.15 s), and pushes ride a 250 ms tick (1.0-1.25 s apart). A replay has no upstream, so there the subscription gets `Invalid subscription`.

`allDexsAssetCtxs` (`{"ctxs":[[dex, [ctx, ...]], ...]}`, `""` first, about 126 kB) sends the full state each time, about every 12-30 s, with no deltas. Shadowbook relays it the same way and forwards each upstream frame verbatim, the latest one at once on subscribe. Checked side by side on 2026-11-21: byte-identical frames, about 0.4 s behind mainnet.

## 6. `post` requests

```json
{"method":"post","id":123,"request":{"type":"info","payload":{"type":"l2Book","coin":"ETH","nSigFigs":2,"mantissa":null}}}
```

Response, always on channel `post`:

```json
{"channel":"post","data":{"id":123,"response":{"type":"info","payload":{"type":"l2Book","data":{"coin":"ETH","time":1795215538740,"levels":[[...],[...]]}}}}}
{"channel":"post","data":{"id":131,"response":{"type":"info","payload":{"type":"openOrders","data":[]}}}}
{"channel":"post","data":{"id":126,"response":{"type":"error","payload":"500 Internal Server Error"}}}
```

| Item | Live behaviour |
|---|---|
| `id` | Required unsigned integer. `18446744073709551615` (u64 max) is accepted and echoed as a number. Missing, string, negative or fractional `id` gives the parse error of section 8, with no `post` response. |
| Reuse of an `id` | Allowed; the server does not track ids. |
| info success | `response.type:"info"`, `response.payload = {"type": <request payload type>, "data": <exactly the HTTP /info body>}`. |
| info with an unknown `payload.type`, a missing required field (`l2Book` without `coin`), a malformed address, or `payload:{}` | Parse error frame on channel `error` (section 8). No `post` response, so a client waiting on the id times out. Over HTTP the same request is a 422. |
| info that fails server-side (unknown coin, unknown dex) | `response.type:"error"`, `payload` is the string `"500 Internal Server Error"`. Docs: the string mirrors the HTTP status and description. |
| `request.type:"explorer"` | Parse error frame. |
| Keep-alive | A `post` response does not reset the idle timer (section 2). |
| action (**UNVERIFIED**, docs only) | Request payload is the HTTP `/exchange` body: `{"action":{...},"nonce":...,"signature":{"r","s","v"},"vaultAddress":...}`. Success: `response.type:"action"`, `payload` is the HTTP `/exchange` body, e.g. `{"status":"ok","response":{"type":"order","data":{"statuses":[{"resting":{"oid":88383}}]}}}`. Failures that HTTP reports with a non-200 status come back as `response.type:"error"` with a string payload; failures that HTTP reports as 200 `{"status":"err","response":"..."}` presumably come back inside `type:"action"` (inferred from the nktkas and ccxt handlers, see `client-compat.md`). |

Clients that use it: nktkas `WebSocketTransport` (info and action; unwraps `payload.data` for info) and ccxt.pro `createOrderWs` / `editOrderWs` / `cancelOrderWs`.

## 7. Limits

Docs (`rate-limits-and-user-limits`), per IP:

| Limit | Value | Live |
|---|---|---|
| WebSocket connections | 10 | not tested |
| New connections per minute | 30 | not tested |
| Subscriptions | 1000 | not tested |
| Unique users across user-specific subscriptions | 10 | **Not enforced in two tests**: 13 distinct users on one connection (12 `userTwapSliceFills` + 1 `orderUpdates`, then 12 `orderUpdates` + 1 `clearinghouseState`) were all acked and served. |
| Messages sent to the server per minute, all connections | 2000 | not tested |
| Simultaneous in-flight `post` messages | 100 | not tested |

The error text and close behaviour when a documented limit is exceeded are **UNVERIFIED**. `post` info requests presumably also draw on the 1200/min REST weight budget (**UNVERIFIED**).

## 8. Errors

Three behaviours exist. A client cannot tell which subscription an error frame refers to except by parsing the string.

### 8.1 Error frame, connection stays open

`{"channel":"error","data":"<string>"}`

| Trigger | `data` |
|---|---|
| Not JSON, wrong shape, unknown `method`, unknown subscription `type`, missing required field, bad address length, unsupported candle interval, `subscription` not an object, any malformed `post` | `Error parsing JSON into valid websocket request: ` + the client's frame text verbatim |
| Subscribe to something already subscribed | `Already subscribed: ` + normalised subscription JSON |
| Unsubscribe from something not subscribed | `Already unsubscribed: ` + normalised subscription JSON |
| `activeAssetCtx` with an unknown or wrong-case coin; `activeAssetData` with a spot or unknown coin | `Invalid subscription ` + subscription JSON (no colon) |

Exact frames:

```json
{"channel":"error","data":"Error parsing JSON into valid websocket request: {\"method\":\"subscribe\",\"subscription\":{\"type\":\"notAChannel\"}}"}
{"channel":"error","data":"Error parsing JSON into valid websocket request: not json at all"}
{"channel":"error","data":"Already subscribed: {\"type\":\"trades\",\"coin\":\"ENA\"}"}
{"channel":"error","data":"Already subscribed: {\"type\":\"l2Book\",\"coin\":\"BTC\",\"nSigFigs\":null,\"mantissa\":null,\"fast\":true}"}
{"channel":"error","data":"Already unsubscribed: {\"type\":\"trades\",\"coin\":\"DOGE\"}"}
{"channel":"error","data":"Invalid subscription {\"type\":\"activeAssetCtx\",\"coin\":\"btc\"}"}
```

The JSON inside `Already ...` and `Invalid subscription` is the server's normalised form (defaults filled, address lower-cased, `user` shown as `userEvents`). The text inside the parse error is the client's own bytes, including its whitespace.

### 8.2 Connection dropped with no frame

The TCP connection closes about 150 ms after the request, with no error frame and no close frame (client sees an abnormal closure, 1006). All other subscriptions on that connection are lost.

| Trigger (all verified) |
|---|
| `l2Book`, `l2`, `trades`, `bbo` or `candle` with an unknown coin (`NOTACOIN`); wrong case (`btc`) verified on `bbo` |
| `l2Book` with `nSigFigs` outside 2-5 (`1`, `9`) |
| `l2Book` with `mantissa` but `nSigFigs` not 5; `l2Book` with `nSigFigs:5,"mantissa":3` |
| `clearinghouseState` with an unknown `dex` |

This looks like a server-side panic rather than a designed response, so it may change. The mirror should reproduce it (drop without a frame) because the visible effect on SDK clients is a reconnect loop, and a friendlier error frame would hide bugs that mainnet would expose.

### 8.3 Acked, then silence

`allMids` with an unknown `dex` is acked and never sends data.

## 9. What SDK clients require (cross-reference)

Detailed per-client notes are in `client-compat.md` section 3.3. The points that constrain this spec:

- Python SDK routes by `channel` plus `data.coin` / `data.user` (lower-cased) / `data.s`+`data.i`; ignores `subscriptionResponse`, `error`, `pong`.
- Rust SDK deserializes into an enum by `channel`; an unknown channel or a `channel:"error"` frame is logged and dropped. It requires the row fields listed in `client-compat.md`.
- Hummingbot subscribes with `type:"user"` and expects `channel:"user"` with `data.fills[]`.
- All of them expect `l2Book` `data.levels[0|1][].{px,sz}` as strings and `trades` `data[].side` in `A`/`B`.

## 10. Docs vs live

| Topic | Docs | Live (wins) |
|---|---|---|
| `l2Book` cadence | "pushed on each block that is at least 0.5 since last push" | Default subscription pushed every ~12.3 s. The 0.5 s cadence applies to `fast:true` (5 levels) and to `l2` diffs. |
| `l2Book` `fast` parameter | not mentioned | exists, echoed in every ack |
| `candle` data | `Candle[]` | single object |
| Streaming `isSnapshot` | `isSnapshot: false` on streaming updates | key omitted |
| `webData2` | not listed (only `webData3`) | rejected with a parse error; SDKs still define it |
| `userEvents` alias | not mentioned | `type:"user"` accepted, echoed as `userEvents` |
| Idle timeout | "close any connection if it hasn't sent a message to it in the last 60 seconds" | Acks, on-subscribe snapshots, `post` responses and error frames do not count; only pongs and streamed data do. |
| 10 unique users limit | stated | not enforced at 13 |
| Bad coin on a market subscription | not described | connection dropped without a frame |
| `orderUpdates.order.cloid` | `cloid: string \| undefined` | key absent when unset (consistent), while `openOrders` rows send `"cloid":null` |
| `openOrders` channel rows | `Array<Order>` | `frontendOpenOrders` row shape |
| `clearinghouseState` inner object | 5 fields listed | also has `time` |
| `activeAssetData` | 5 fields listed | also has `markPx` |
| Perp `ctx` in `activeAssetCtx` | 7 fields | also `premium`, `impactPxs`, `dayBaseVlm` |
| Fill rows | `twapId` not listed | always present, `null` for ordinary fills |
| Funding rows | 5 fields | also `nSamples` (`null`) |
| Ledger `delta.type` list | 12 types | also `send`, `borrowLend` |
| `spotState` option | `isPortfolioMargin` | ack echoes `ignorePortfolioMargin` |

## 11. Open items

- `post` action responses and their error forms: docs only.
- Messages and behaviour when the connection, subscription, message-rate or in-flight `post` limits are exceeded.
- `liquidation` user event, non-empty TWAP rows, `cloid` in `orderUpdates`, `null` side in `bbo`: shapes from docs, not seen live.
- How many rows the `userFills` snapshot holds and how they are selected.
- Whether the ~12 s default `l2Book` cadence is permanent or a load-dependent throttle. It was identical across three captures 7 minutes apart and across both front-end server versions seen (`nginx/1.22.1`, `nginx/1.30.3`).
