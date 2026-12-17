# `POST /info` — request types, response shapes, errors

Scope: the read-only info endpoint as Shadowbook must reproduce it. Companion to `exchange.md` (signed actions) and `client-compat.md` (which clients call what).

## 0. Sources and conventions

| Tag | Meaning |
|---|---|
| [LIVE] | Observed on `https://api.hyperliquid.xyz/info` (mainnet) on 2026-11-20. Fixture named in each section. |
| [DOCS] | hyperliquid.gitbook.io/hyperliquid-docs (info-endpoint, info-endpoint/perpetuals, info-endpoint/spot, asset-ids, tick-and-lot-size, rate-limits-and-user-limits). |
| [SDK] | hyperliquid-python-sdk `hyperliquid/info.py`, hyperliquid-rust-sdk `src/info/`. |
| UNVERIFIED | Not observed live. Do not treat as fact. |

Where docs and live disagree, live wins and the difference is listed in section 9.

Fixtures live in `fixtures/info/`. Each case is `<name>.request.json` + `<name>.response.json`. `_index.json` says which responses were trimmed (and how); `_errors.json` holds 87 malformed-input probes; `_headers.json` holds raw header sets. Fixture files are pretty-printed; **the wire body is compact JSON with no whitespace**.

Type notation: `str-num` = decimal number sent as a JSON string; `int` = JSON number; `ms` = integer Unix milliseconds; `addr` = `0x` + 40 lowercase hex; `?` = key may be absent; `|null` = key present, value may be null.

Probe addresses used: "empty" = `0x00000000000000000000000000000000000000ff` (never active).

## 1. Transport

### 1.1 Request

- `POST /info`, body is one JSON object with a string `type`. HTTP/1.1 only (curl with ALPN negotiated 1.1) [LIVE].
- `Content-Type: application/json` is mandatory; `application/json; charset=utf-8` is accepted [LIVE].
- Unknown extra keys are ignored (`{"type":"exchangeStatus","foo":1}` -> 200) [LIVE].
- Bytes after the first complete JSON value are ignored (`{"type":"exchangeStatus"} x` -> 200) [LIVE].

### 1.2 Response headers (success, [LIVE], `_headers.json`)

```
HTTP/1.1 200 OK
Content-Type: application/json
Content-Length: <n>
Connection: keep-alive
Server: nginx/1.22.1            (also seen: nginx/1.30.3; two backend pools)
Date: <RFC 1123>
access-control-expose-headers: *
access-control-allow-origin: *
vary: origin
vary: access-control-request-method
vary: access-control-request-headers
X-Cache: Miss from cloudfront   ("Error from cloudfront" on every 4xx/5xx)
Via / X-Amz-Cf-Pop / X-Amz-Cf-Id   (CloudFront; not needed)
```

- `Content-Type` is exactly `application/json` (no charset) for 200 and for 500.
- No compression: `Accept-Encoding: gzip, br` still returns an identity body with `Content-Length` (17743 bytes for `meta`) [LIVE]. A mirror must not require clients to accept gzip, and should not gzip unless asked.
- No rate-limit headers of any kind on normal responses.
- `access-control-allow-origin` is `*` whether or not `Origin` is sent; it is not echoed.

### 1.3 CORS preflight [LIVE]

`OPTIONS /info` with `Origin`, `Access-Control-Request-Method: POST`, `Access-Control-Request-Headers: content-type` -> `200`, empty body, `Content-Length: 0`, and:

```
allow: POST
access-control-allow-origin: *
access-control-allow-methods: *
access-control-allow-headers: *
vary: origin / access-control-request-method / access-control-request-headers
```

(no `access-control-expose-headers` on the preflight; no `access-control-max-age`).

### 1.4 Error classes

Every malformed request falls into one of these. Per-type sections refer to them by code.

| Code | Status | Content-Type | Body (exact, no trailing newline) | Trigger |
|---|---|---|---|---|
| E400 | 400 | `text/plain; charset=utf-8` | `Failed to parse the request body as JSON` | Body is not JSON (`{bad`) or is empty |
| E415 | 415 | `text/plain; charset=utf-8` | ``Expected request with `Content-Type: application/json` `` (backticks are in the body, no trailing space) | Content-Type missing or not JSON |
| E422 | 422 | `text/plain; charset=utf-8` | `Failed to deserialize the JSON body into the target type` | Valid JSON that does not fit a request type: unknown/missing/wrong-case `type`, missing required field, wrong JSON type, malformed address, unsupported candle interval, body is `null` or an array |
| E500 | 500 | `application/json` | `null` (4 bytes) | Well-typed request the node cannot serve: unknown coin, unknown dex, invalid `nSigFigs`/`mantissa`, reversed candle range |
| E405 | 405 | none | empty, `Content-Length: 0`, header `allow: POST` | `GET`/`PUT` on `/info` |
| E404 | 404 | none | empty, `Content-Length: 0` | Any other path, including `/info/` (trailing slash) and `/` |

Notes for the Rust implementation:

- The three text bodies are axum's `Json` extractor rejection prefixes, but **without** the `: <serde detail>` suffix that current axum appends by default. Emit the bare strings; do not rely on the default rejection response. (The axum attribution is an inference from the strings, not something the server states.)
- E500 really is a 500 with a JSON `null` body. Clients that call `response.json()` on any status get `None`; the Python SDK raises `ServerError` on >= 500.
- 429 behaviour (status text, body, headers) is UNVERIFIED; it was deliberately not provoked.

### 1.5 Deserialization quirks [LIVE]

| Request | Result | Action for Shadowbook |
|---|---|---|
| `{"type":5}` | 200, body is `metaAndAssetCtxs` | Numeric `type` appears to select a variant by position. Do not replicate; return E422. |
| `{"type":0}` | 200, body is `portfolio` of a default (zero) user | Same. |
| `{"type":"5"}`, `{"type":true}`, `{"type":null}`, `{"type":"AllMids"}` | E422 | `type` is case-sensitive camelCase. |
| `{"user":"0x..ff"}` (no type) | E422 | |
| `{"type":"portfolio"}` (no user) | 200, all-zero portfolio | `user` is optional for `portfolio` only. Low value; E422 is an acceptable deviation. |
| `{"type":"userFunding","user":..}` (no startTime) | 200 `[]` | `startTime` is optional for `userFunding` but required for `userFillsByTime` and `fundingHistory`. |

### 1.6 Address parsing (every `user` / `builder` field) [LIVE]

| Input | Result |
|---|---|
| `0x` + 40 hex, any letter case (checksummed, all-upper, all-lower) | accepted |
| 40 hex without `0x` | accepted |
| `0X` prefix | E422 |
| wrong length (`0x1234`, 42 hex), non-hex chars, number, `null`, missing | E422 |

Addresses in responses are always lowercase with `0x`.

### 1.7 Number formatting in responses [LIVE]

- Prices, sizes, USD amounts, rates are JSON **strings**. They always contain a decimal point: integers render as `"59122.0"`, zero as `"0.0"`. Trailing zeros are otherwise stripped (`"0.070209"`, `"1.10865"`).
- Values that went through float arithmetic show binary noise: `"3220538.2477540001"`, `"2232458.0499999998"` (candle `v`), `"39685702172.8099975586"`. Clients parse these as floats; Shadowbook should not try to reproduce the noise, only the `".0"` rule.
- `oid`, `tid`, timestamps, `n`, `szDecimals`, `maxLeverage`, `leverage.value`, token and asset indexes, `nRequests*` are JSON **numbers**. `oid` exceeds 2^32 (612015164504); `tid` exceeds 2^50 (1123004788813399) but stays below 2^53.
- Object key order is stable and is listed in each shape below. Rust: use structs or an order-preserving map, not `HashMap`.

## 2. Rate-limit weights [DOCS]

Per IP, REST shares 1200 weight per minute (info + exchange together).

| Weight | Types |
|---|---|
| 2 | `l2Book`, `allMids`, `clearinghouseState`, `orderStatus`, `spotClearinghouseState`, `exchangeStatus` |
| 60 | `userRole` |
| 20 | every other documented info type |
| +1 per 20 items returned | `historicalOrders`, `userFills`, `userFillsByTime`, `fundingHistory`, `userFunding` (also `recentTrades`, `nonUserFundingUpdates`, twap and staking history types) |
| +1 per 60 items returned | `candleSnapshot` |

Address-based limits do not apply to info requests [DOCS]. The weights were not measured live.

## 3. Assets, names, precision

### 3.1 Asset index rules [DOCS, cross-checked against LIVE meta]

| Market | Asset id | Coin string used by info |
|---|---|---|
| Perp, first dex | position in `meta.universe` (BTC = 0, ETH = 1) | bare name, case-sensitive: `BTC`, `kPEPE` |
| Perp, builder dex (HIP-3) | `100000 + perp_dex_index * 10000 + position in that dex's universe` | `{dex}:{NAME}`, e.g. `xyz:XYZ100` |
| Spot | `10000 + spotMeta.universe[i].index` | `PURR/USDC` for index 0 only; `@{index}` for every other pair (`@107` = HYPE/USDC) |
| Outcome | `100000000 + encoding`, `encoding = 10 * outcome + side` | `#{encoding}` (token name `+{encoding}`) |

- `perp_dex_index` is the position in the `perpDexs` array (position 0 is `null` = first dex). Mainnet at capture: xyz=1 (110000), flx=2, vntl=3, hyna=4, km=5, abcd=6, cash=7, para=8, mkts=9, io=10 (200000). The Python SDK computes the same thing as `110000 + i * 10000` over `perpDexs()[1:]`.
- Delisted perps stay in `universe` (with `isDelisted: true`) so positions never shift. A mirror must keep them.
- **Spot `index` is not the array position.** `spotMeta.universe` has 354 entries with indexes up to 1192. Always use the `index` field. Same for `tokens[].index` (519 tokens, max index 1338).
- Spot id and token id differ: HYPE is token 150, pair `@107`, asset 10107.
- `l2Book` with `HYPE/USDC`, `btc`, or `@999999` is E500. Only the exact strings above work.

### 3.2 `szDecimals` and tick rules [DOCS]

- Size: at most `szDecimals` decimal places. Perp `szDecimals` is in `meta.universe[]`; spot uses the **base token's** `szDecimals` from `spotMeta.tokens[]`.
- Price: at most 5 significant figures **and** at most `MAX_DECIMALS - szDecimals` decimal places, `MAX_DECIMALS` = 6 for perps (including HIP-3), 8 for spot. Integer prices are always valid regardless of significant figures.
- Examples: perp `1234.5` valid, `1234.56` invalid; `0.001234` valid, `0.0012345` invalid; with `szDecimals = 1`, `0.01234` valid, `0.012345` invalid.

Live cross-check: BTC `szDecimals` 5 -> book prices are integers (`"59122.0"`); ATOM `szDecimals` 2 -> `"1.2403"`; PURR/USDC (base `szDecimals` 0) -> `"0.070209"`.

These rules bind **order and book prices only**. Derived prices break them (next section).

### 3.3 How mark, oracle, mid and impact prices appear [LIVE]

| Price | Where | Type | Notes |
|---|---|---|---|
| Mark | `metaAndAssetCtxs[1][i].markPx`; `spotMetaAndAssetCtxs[1][j].markPx` | `str-num`, never null | Not tick-rounded (SOL `"69.3393"`). Present for delisted assets. |
| Oracle | `metaAndAssetCtxs[1][i].oraclePx` | `str-num`, never null | Perps only; spot ctxs have no oracle. Not tick-rounded (`"1624.04"`, `"0.190725"`). |
| Mid | `…ctxs[].midPx`; `allMids` values | `str-num\|null` in ctxs; always a string in `allMids` | Half-tick values occur (`"59160.5"`, `"13.3815"`). In ctxs it is `null` when the book has no two-sided market. In `allMids` the same asset instead shows the mark price (MATIC: ctx `midPx: null`, `markPx: "0.37621"`, `allMids.MATIC: "0.37621"`; `@71`: `"1.0"`). |
| Impact | `metaAndAssetCtxs[1][i].impactPxs` | `[bid, ask]` of `str-num`, or `null` | Perps only. `null` together with `midPx: null` and `premium: null` on empty books. Not tick-rounded (`"13.3938"`). |
| Premium / funding | `premium` (`str-num\|null`), `funding` (`str-num`, `"0.0"` when delisted) | | |
| Previous day | `prevDayPx` | `str-num` | `"0.0"` for never-traded spot pairs. |

`activeAssetData` also returns a `markPx` (not in scope; seen in passing).

## 4. Market-data types

### 4.1 `meta`

Request: `{"type":"meta"}` or `{"type":"meta","dex":"<name>"}`. `dex` optional string; `""` = first dex (byte-identical to omitting it).

Response (object, key order as shown):

```
{ "universe": [ Asset ], "marginTables": [ [int id, MarginTable] ], "collateralToken": int }
Asset       = { "szDecimals": int, "name": str, "maxLeverage": int, "marginTableId": int,
                "onlyIsolated"?: true, "isDelisted"?: true, "marginMode"?: "strictIsolated"|"noCross",
                "growthMode"?: "enabled", "lastFeeScaleChangeTime"?: str, "deployerFeeScale"?: str-num }
MarginTable = { "description": str, "marginTiers": [ { "lowerBound": str-num, "maxLeverage": int } ] }
```

- Optional keys are **absent** when not applicable, never `false`/`null`. First dex: 235 assets; 178 have only the four base keys, 48 add `isDelisted`, 9 add `onlyIsolated` + `marginMode:"strictIsolated"`.
- `growthMode`, `lastFeeScaleChangeTime` (naive ISO string, `"2025-11-23T17:37:10.033211662"` or `"1970-01-01T00:00:00"`), `deployerFeeScale` appear only on HIP-3 dexes.
- `collateralToken` is a spot token index: 0 = USDC. HIP-3 dexes use others (flx/vntl/km 360 = USDH, hyna 235 = USDE, cash 268 = USDT0).
- `marginTableId` below 50 means a single tier at that leverage with no table entry; ids 50+ are listed in `marginTables`.

| Case | Result |
|---|---|
| No user parameter | n/a |
| `dex` unknown (`"nopedex"`) | E500 |
| `dex` not a string (`1`) | E422 |

Weight 20. Fixtures: `meta`, `meta__dex_xyz`.

### 4.2 `metaAndAssetCtxs`

Request: `{"type":"metaAndAssetCtxs"}`, optional `dex` as in `meta`.

Response: a 2-element array `[ Meta, [ Ctx ] ]`. `Meta` is exactly the `meta` response. `Ctx[i]` belongs to `universe[i]` (same length, index-aligned, delisted included).

```
Ctx = { "funding": str-num, "openInterest": str-num, "prevDayPx": str-num, "dayNtlVlm": str-num,
        "premium": str-num|null, "oraclePx": str-num, "markPx": str-num, "midPx": str-num|null,
        "impactPxs": [str-num, str-num]|null, "dayBaseVlm": str-num }
```

All ten keys are always present. `openInterest` is in base units.

Unknown dex -> E500. Weight 20. Fixtures: `metaAndAssetCtxs`, `metaAndAssetCtxs__dex_xyz`.

### 4.3 `allMids`

Request: `{"type":"allMids"}`, optional `dex`.

Response: one flat object `{ "<coin>": str-num, ... }`, keys in byte-wise sorted order (`#…` < `@…` < upper-case < lower-case, so `kPEPE` is last).

- Default dex: 1428 keys = 235 perps + `PURR/USDC` + 570 `@n` spot pairs + 622 `#n` outcome coins. Both `PURR` (perp) and `PURR/USDC` (spot) are present.
- `dex:"xyz"`: only that dex's 147 `xyz:*` keys; no spot.
- Values are never null (falls back to mark, see 3.3).

| Case | Result |
|---|---|
| `dex` unknown | **200 with body `null`** (not E500, unlike `meta`) |
| `dex: ""` | same as omitted |

Weight 2. Fixtures: `allMids`, `allMids__dex_xyz`, `allMids__unknown_dex`.

### 4.4 `l2Book`

Request:

| Field | Type | Notes |
|---|---|---|
| `coin` | string, required | Any coin string from 3.1. No `dex` parameter; HIP-3 uses the prefixed name. |
| `nSigFigs` | `2`\|`3`\|`4`\|`5`\|`null`, optional | Aggregate levels to that many significant figures. `null` or absent = full precision. |
| `mantissa` | `2`\|`5`\|`null`, optional | Only with `nSigFigs: 5`. Bucket = mantissa x the 5-sig-fig step. |

Response:

```
{ "coin": str, "time": ms, "levels": [ [ Level ], [ Level ] ] }
Level = { "px": str-num, "sz": str-num, "n": int }
```

- `levels[0]` = bids, best (highest) first. `levels[1]` = asks, best (lowest) first. `n` = number of resting orders in the level.
- **At most 20 levels per side.** Thinner books return fewer (an outcome book returned 19/20); an empty book returns `"levels":[[],[]]` with status 200 (delisted `MATIC`).
- `coin` echoes the request string.
- Aggregation (BTC near 59160): `nSigFigs` 5 -> step 1, 4 -> 10, 3 -> 100, 2 -> 1000; `nSigFigs:5, mantissa:2` -> step 2; `mantissa:5` -> step 5. Bids round down, asks round up (`nSigFigs:2`: best bid `"59000.0"`, best ask `"60000.0"`). `sz` and `n` are summed. Still capped at 20 buckets per side, so coarser settings reach deeper.

| Malformed | Result |
|---|---|
| `coin` missing, or a number | E422 |
| `coin` unknown, wrong case, `HYPE/USDC`, `@999999` | E500 |
| `nSigFigs` 0, 1 or 6 | E500 |
| `nSigFigs` as string `"5"` | E422 |
| `mantissa: 1` (with `nSigFigs: 5`) | E500 (docs say 1 is accepted) |
| `mantissa: 3`; `mantissa` with `nSigFigs: 4`; `mantissa` without `nSigFigs` | E500 |
| `mantissa: null` | accepted |

Weight 2. Fixtures: `l2Book`, `l2Book__nSigFigs_{2,3,4,5,null}`, `l2Book__nSigFigs_5_mantissa_{2,5}`, `l2Book__spot_PURR`, `l2Book__spot_at107`, `l2Book__hip3_xyz`, `l2Book__delisted_empty`; errors `bad_l2_*`, `l2_spot_named`, `l2Book_nsig5_m1` in `_errors.json`.

### 4.5 `candleSnapshot`

Request (note the nested `req`):

```json
{"type":"candleSnapshot","req":{"coin":"BTC","interval":"1h","startTime":1795197416596,"endTime":1795215416596}}
```

| Field | Type | Notes |
|---|---|---|
| `req.coin` | string, required | Perp, `xyz:NAME`, `@n`, `PURR/USDC` |
| `req.interval` | string, required | `1m 3m 5m 15m 30m 1h 2h 4h 8h 12h 1d 3d 1w 1M` [DOCS] |
| `req.startTime` | int ms, required | |
| `req.endTime` | int ms, optional | Defaults to now |

Response: array, oldest first.

```
{ "t": ms open, "T": ms close (= next t - 1), "s": coin, "i": interval,
  "o": str-num, "c": str-num, "h": str-num, "l": str-num, "v": str-num (base volume), "n": int (trades) }
```

- The bucket containing `startTime` is included (first `t` can be earlier than `startTime`). The current, still-forming bucket is included.
- `1M` buckets are fixed 30-day windows aligned to the epoch, not calendar months (consecutive `t` differ by exactly 2592000000) [LIVE].
- History cap: `startTime: 0` on `1m` returned 5053 candles, the most recent ones (docs say 5000). Treat "about 5000 most recent" as the contract.
- `startTime` in the future -> 200 `[]`.

| Malformed | Result |
|---|---|
| Flat body without `req` | E422 |
| Unsupported interval (`"7m"`) | E422 |
| `startTime` as string | E422 |
| Unknown coin | E500 |
| `startTime > endTime` | E500 |

Weight 20 + 1 per 60 candles. Fixtures: `candleSnapshot`, `candleSnapshot__no_endTime`, `candleSnapshot__spot_at107`, `candleSnapshot__hip3_xyz`.

### 4.6 `fundingHistory`

Request: `{"type":"fundingHistory","coin":"BTC","startTime":<ms>,"endTime"?:<ms>}`. `coin` may be a HIP-3 name.

Response: array, oldest first: `{ "coin": str, "fundingRate": str-num, "premium": str-num, "time": ms }`. One row per hourly funding; `time` is a few ms past the hour.

- Page cap 500 rows; paginate by passing the last `time` as the next `startTime` [DOCS, LIVE: `startTime: 0` returned exactly 500].
- `startTime > endTime` -> 200 `[]` (unlike candles).

| Malformed | Result |
|---|---|
| `startTime` missing | E422 |
| Unknown coin, or a spot coin (`@107`) | E500 |

Weight 20 + 1 per 20 rows. Fixtures: `fundingHistory`, `fundingHistory__startTime_0`, `fundingHistory__hip3_xyz`.

### 4.7 `predictedFundings`

Request: `{"type":"predictedFundings"}`. First dex only [DOCS]; a `dex` field is ignored [LIVE].

Response: array of `[coin, [ [venue, VenueInfo|null] ]]`, one entry per first-dex perp (235), each with three venues in the order `BinPerp`, `HlPerp`, `BybitPerp`.

```
VenueInfo = { "fundingRate": str-num, "nextFundingTime": ms, "fundingIntervalHours"?: int }
```

`VenueInfo` is `null` when the venue does not list the coin; `fundingIntervalHours` can be absent (21 of 705 entries).

Weight 20. Fixture: `predictedFundings`.

### 4.8 `spotMeta`

Request: `{"type":"spotMeta"}`. Extra fields ignored.

```
{ "universe": [ Pair ], "tokens": [ Token ] }
Pair  = { "tokens": [int base, int quote], "name": str, "index": int, "isCanonical": bool }
Token = { "name": str, "szDecimals": int, "weiDecimals": int, "index": int, "tokenId": str (0x + 32 hex),
          "isCanonical": bool, "evmContract": { "address": addr, "evm_extra_wei_decimals": int }|null,
          "fullName": str|null, "deployerTradingFeeShare": str-num, "deployerLabel"?: str }
```

- `evm_extra_wei_decimals` is snake_case on the wire and can be negative.
- `fullName` may contain non-ASCII (emoji) and is sent as raw UTF-8.
- Quote token is not always USDC: 337 pairs quote token 0, others quote 360 (USDH), 268 (USDT0), 235 (USDE).

Weight 20. Fixture: `spotMeta`.

### 4.9 `spotMetaAndAssetCtxs`

Request: `{"type":"spotMetaAndAssetCtxs"}`.

Response: `[ SpotMeta, [ SpotCtx ] ]`.

```
SpotCtx = { "prevDayPx": str-num, "dayNtlVlm": str-num, "markPx": str-num, "midPx": str-num|null,
            "circulatingSupply": str-num, "coin": str, "totalSupply": str-num, "dayBaseVlm": str-num }
```

**The ctx array is not aligned with `universe`.** 1193 ctxs versus 354 universe pairs: ctxs also cover pairs missing from `universe` (`@71`) and 622 `#n` outcome coins. Join on `ctx.coin == pair.name`, never by position.

Weight 20. Fixture: `spotMetaAndAssetCtxs`.

### 4.10 `perpDexs`

Request: `{"type":"perpDexs"}`.

Response: array; element 0 is JSON `null` (the first dex), then one object per builder dex in index order.

```
{ "name": str, "fullName": str, "deployer": addr, "oracleUpdater": addr|null, "feeRecipient": addr|null,
  "assetToStreamingOiCap": [[coin, str-num]], "subDeployers": [[permission str, [addr]]],
  "assetToFundingMultiplier": [[coin, str-num]], "assetToFundingInterestRate": [[coin, str-num]],
  "assetToFundingClamp": [] }
```

All ten keys always present; lists may be empty. The array position is the `perp_dex_index` of 3.1.

Weight 20. Fixture: `perpDexs`.

### 4.11 `allPerpMetas`

Request: `{"type":"allPerpMetas"}`.

Response: array of `meta` objects (4.1), one per `perpDexs` position; element 0 equals `{"type":"meta"}` exactly. 11 elements, 89 KB at capture. (The docs example shows an extra level of nesting and omits `marginTables`/`collateralToken`; live is a flat array of full meta objects.)

Weight 20. Fixture: `allPerpMetas`.

### 4.12 `exchangeStatus`

Request: `{"type":"exchangeStatus"}`.

Response: `{"specialStatuses":null,"time":1795215418559}`. `time` is the server clock in ms. A non-null `specialStatuses` was never observed; its shape is UNVERIFIED.

Weight 2. Fixture: `exchangeStatus`.

## 5. Account types

Shared rules for every type below: `user` is required (E422 if missing or malformed, see 1.6) except where noted; an address with no activity gets a **200** with an empty or zeroed body, never a 404.

### 5.1 `clearinghouseState`

Request: `{"type":"clearinghouseState","user":addr,"dex"?:str}`.

```
{ "marginSummary": Summary, "crossMarginSummary": Summary, "crossMaintenanceMarginUsed": str-num,
  "withdrawable": str-num, "assetPositions": [ { "type": "oneWay", "position": Position } ], "time": ms }
Summary  = { "accountValue": str-num, "totalNtlPos": str-num, "totalRawUsd": str-num, "totalMarginUsed": str-num }
Position = { "coin": str, "szi": str-num (signed), "leverage": Leverage, "entryPx": str-num,
             "positionValue": str-num, "unrealizedPnl": str-num, "returnOnEquity": str-num,
             "liquidationPx": str-num|null, "marginUsed": str-num, "maxLeverage": int,
             "cumFunding": { "allTime": str-num, "sinceOpen": str-num, "sinceChange": str-num } }
Leverage = { "type": "cross", "value": int }
         | { "type": "isolated", "value": int, "rawUsd": str-num }      [DOCS; no isolated position captured live]
```

- Only non-zero positions are listed. `liquidationPx` is `null` when no liquidation price exists.
- `withdrawable` can be below `accountValue` with no positions (open orders reserve margin).
- State is per dex: with `dex:"xyz"` the summary and positions cover that dex only. A populated HIP-3 state was not captured; shape assumed identical with `coin: "xyz:…"` (UNVERIFIED).
- An account in `unifiedAccount` abstraction mode returned all-zero perp state while holding 439k USDC in `spotClearinghouseState` [LIVE]. Collateral for such users is reported on the spot side.

| Case | Result |
|---|---|
| No activity | 200, every amount `"0.0"`, `"assetPositions":[]`, `time` set (309 bytes) |
| Unknown `dex` | E500 |

Weight 2. Fixtures: `clearinghouseState`, `clearinghouseState__empty`, `clearinghouseState__dex_xyz_empty`.

### 5.2 `spotClearinghouseState`

Request: `{"type":"spotClearinghouseState","user":addr}`.

```
{ "balances": [ { "coin": str, "token": int, "total": str-num, "hold": str-num, "entryNtl": str-num } ],
  "tokenToAvailableAfterMaintenance"?: [ [int token, str-num] ] }
```

`tokenToAvailableAfterMaintenance` is absent for most users (present on 3 of 8 probed, all of which looked like unified/portfolio-margin accounts). `coin` is the token name (`USDC`, `HYPE`), `token` its index.

No activity: `{"balances":[]}`. Weight 2. Fixtures: `spotClearinghouseState`, `spotClearinghouseState__empty`.

### 5.3 `openOrders`

Request: `{"type":"openOrders","user":addr,"dex"?:str}`.

Response: array, newest first (descending `oid` and `timestamp`):

```
{ "coin": str, "side": "B"|"A", "limitPx": str-num, "sz": str-num, "oid": int, "timestamp": ms, "origSz": str-num }
```

- `sz` is the remaining size, `origSz` the original.
- No `cloid` key on any of 2900 live rows (none of those orders had one). The Rust SDK models `cloid` as optional here; whether it appears when set is UNVERIFIED.
- Spot orders are included with the first dex only [DOCS]. Whether HIP-3 orders require the `dex` parameter is UNVERIFIED (docs imply yes).
- No row cap observed (2876 rows, 359 KB).

No activity: `[]`. Unknown dex: E500. Weight 20. Fixtures: `openOrders`, `openOrders__empty`, `openOrders__dex_xyz_empty`.

### 5.4 `frontendOpenOrders`

Request: same as `openOrders` with `type: "frontendOpenOrders"`.

Response: array of `FrontendOrder` (16 keys, always all present, this order):

```
{ "coin", "side", "limitPx", "sz", "oid", "timestamp",
  "triggerCondition": str, "isTrigger": bool, "triggerPx": str-num, "children": [ FrontendOrder ],
  "isPositionTpsl": bool, "reduceOnly": bool, "orderType": str, "origSz": str-num,
  "tif": str|null, "cloid": str|null }
```

| Field | Observed values |
|---|---|
| `orderType` | `Limit`, `Market`, `Stop Market`, `Take Profit Market` (docs also list `Stop Limit`, `Take Profit Limit`) |
| `tif` | `Gtc`, `Alo`, `Ioc`, `FrontendMarket`, `LiquidationMarket`, or `null` on untriggered trigger orders |
| `triggerCondition` | `N/A`, `Price above 136.77`, `Price below 121.6`, `Triggered` |
| `triggerPx` | `"0.0"` when not a trigger order |
| `cloid` | `null` or `0x` + 32 lowercase hex. The key is always present here, unlike `openOrders`. |

Trigger and `children` examples come from `historicalOrders` (same struct); the live `frontendOpenOrders` captures contained plain limit orders only.

No activity: `[]`. Unknown dex: E500. Weight 20. Fixtures: `frontendOpenOrders`, `frontendOpenOrders__empty`.

### 5.5 `orderStatus`

Request: `{"type":"orderStatus","user":addr,"oid":<int>|"<cloid>"}`. The field is named `oid` in both cases: a JSON number for an order id, a `0x` + 32 hex string for a client order id.

Response:

```
{ "status": "order", "order": { "order": FrontendOrder, "status": str, "statusTimestamp": ms } }
{ "status": "unknownOid" }
```

- Lookup by cloid returns the byte-identical body to lookup by oid. Cloid hex is case-insensitive on input, lowercase on output.
- A filled order has `sz: "0.0"` and keeps `origSz`.
- The lookup is scoped to `user`: a valid oid under another address returns `unknownOid`.
- Inner `status` values [DOCS]: `open`, `filled`, `canceled`, `triggered`, `rejected`, `marginCanceled`, `vaultWithdrawalCanceled`, `openInterestCapCanceled`, `selfTradeCanceled`, `reduceOnlyCanceled`, `siblingFilledCanceled`, `delistedCanceled`, `liquidatedCanceled`, `scheduledCancel`, `tickRejected`, `minTradeNtlRejected`, `perpMarginRejected`, `reduceOnlyRejected`, `badAloPxRejected`, `iocCancelRejected`, `badTriggerPxRejected`, `marketOrderNoLiquidityRejected`, `positionIncreaseAtOpenInterestCapRejected`, `positionFlipAtOpenInterestCapRejected`, `tooAggressiveAtOpenInterestCapRejected`, `openInterestIncreaseRejected`, `insufficientSpotBalanceRejected`, `oracleRejected`, `perpMaxPositionRejected`. Seen live: `open`, `filled`, `canceled`, `triggered`, `rejected`, `selfTradeCanceled`, `iocCancelRejected`, `minTradeNtlRejected`, `badAloPxRejected`.

| Case | Result |
|---|---|
| No activity / unknown oid / unknown cloid | 200 `{"status":"unknownOid"}` |
| `oid` missing | E422 |
| `oid` as decimal string `"123"`, short hex `"0x1234"`, negative, float | E422 |

Weight 2. Fixtures: `orderStatus`, `orderStatus__cloid`, `orderStatus__canceled`, `orderStatus__unknownOid`, `orderStatus__unknownCloid`, `orderStatus__empty`.

### 5.6 `historicalOrders`

Request: `{"type":"historicalOrders","user":addr}`.

Response: array of `{ "order": FrontendOrder, "status": str, "statusTimestamp": ms }`, newest `statusTimestamp` first, at most 2000 rows.

- **One row per status change, not per order.** A filled order appears twice with the same `oid`: a `filled` row (`sz: "0.0"`) and an `open` row (`sz` = `origSz`). In a 2000-row page roughly half the rows were `open`.
- Rejected orders are included with their rejection status.
- All markets are mixed in one list (perp, spot `@n`, HIP-3 `xyz:ANT`); there is no `dex` filter.

No activity: `[]`. Weight 20 + 1 per 20 rows. Fixtures: `historicalOrders`, `historicalOrders__cloid`, `historicalOrders__empty`.

### 5.7 `userFills`

Request: `{"type":"userFills","user":addr,"aggregateByTime"?:bool}`.

Response: array, **newest first**, at most 2000 rows.

```
{ "coin": str, "px": str-num, "sz": str-num, "side": "B"|"A", "time": ms, "startPosition": str-num,
  "dir": str, "closedPnl": str-num, "hash": str (0x + 64 hex), "oid": int, "crossed": bool,
  "fee": str-num, "builderFee"?: str-num, "tid": int,
  "cloid"?: str, "liquidation"?: { "liquidatedUser": addr, "markPx": str-num, "method": "market"|... },
  "feeToken": str, "twapId": int|null }
```

- Key order matters for byte fidelity: optional `cloid` and `liquidation` sit between `tid` and `feeToken`. `cloid` is absent (not null) when the order had none. `builderFee` is absent when zero and sits right after `fee`; `fee` is the whole charge, the builder fee included, and `builderFee` repeats the builder's share [LIVE 2026-12-16: five addresses' builder fills; 0xf8b5... paid `fee` 0.004869 = 0.001623 at its maker rate + `builderFee` 0.003246].
- `dir` values seen: `Open Long`, `Close Long`, `Open Short`, `Close Short`, `Long > Short` (flip), `Buy`, `Sell` (spot), `Spot Dust Conversion`, `Net Child Vaults`. `Short > Long` is expected by symmetry (UNVERIFIED).
- `crossed`: true = taker. `fee` is in `feeToken` (`USDC` for perps and spot sells; the base token for spot buys, e.g. `HYPE`, `PURR`). Maker fills can have `fee: "0.0"`; rebates are negative.
- `startPosition` is the signed position before the fill; for spot it is the base balance.
- Dust conversions have an all-zero `hash` and `tid: 0`.

No activity: `[]`. Weight 20 + 1 per 20 rows. Fixtures: `userFills`, `userFills__hlp_vault`, `userFills__empty`.

### 5.8 `userFillsByTime`

Request: `{"type":"userFillsByTime","user":addr,"startTime":<ms>,"endTime"?:<ms>,"aggregateByTime"?:bool}`.

Response: same row shape as `userFills` but **oldest first**. At most 2000 rows per response; only the 10000 most recent fills are reachable [DOCS]. `startTime: 0` on a busy account returned the 2000 fills at the old end of that window.

- `aggregateByTime: true` merges partial fills of one crossing order; the merged `px` is an average with more than 5 significant figures (`"106.9915588764"`).
- A window with no fills returns `[]`.

| Case | Result |
|---|---|
| No activity | `[]` |
| `startTime` missing | E422 |

Weight 20 + 1 per 20 rows. Fixtures: `userFillsByTime`, `userFillsByTime__aggregateByTime`, `userFillsByTime__startTime_0_cap`, `userFillsByTime__empty`.

### 5.9 `userFunding`

Request: `{"type":"userFunding","user":addr,"startTime"?:<ms>,"endTime"?:<ms>}`.

Response: array, oldest first, page cap 500:

```
{ "time": ms, "hash": "0x0000…0000" (64 zeros),
  "delta": { "type": "funding", "coin": str, "usdc": str-num, "szi": str-num, "fundingRate": str-num, "nSamples": int|null } }
```

`usdc` is signed from the user's side (negative = paid). `nSamples` is `null` on current rows and an integer on pre-2025 rows.

No activity: `[]`. Missing `startTime`: 200 `[]` on the empty address (not E422). Weight 20 + 1 per 20 rows. Fixtures: `userFunding`, `userFunding__startTime_0_cap`, `userFunding__empty`.

### 5.10 `userFees`

Request: `{"type":"userFees","user":addr}`.

```
{ "dailyUserVlm": [ { "date": "YYYY-MM-DD", "userCross": str-num, "userAdd": str-num, "exchange": str-num } ],   (15 days)
  "feeSchedule": { "cross", "add", "spotCross", "spotAdd": str-num,
                   "tiers": { "vip": [ { "ntlCutoff", "cross", "add", "spotCross", "spotAdd" } ],
                              "mm":  [ { "makerFractionCutoff", "add" } ] },
                   "referralDiscount": str-num,
                   "stakingDiscountTiers": [ { "bpsOfMaxSupply", "discount" } ] },
  "userCrossRate": str-num, "userAddRate": str-num, "userSpotCrossRate": str-num, "userSpotAddRate": str-num,
  "activeReferralDiscount": str-num, "trial": null, "feeTrialEscrow": str-num,
  "nextTrialAvailableTimestamp": null, "stakingLink": null,
  "activeStakingDiscount": { "bpsOfMaxSupply": str-num, "discount": str-num } }
```

Base schedule at capture: `cross 0.00045`, `add 0.00015`, `spotCross 0.0007`, `spotAdd 0.0004`. Non-null shapes of `trial`, `nextTrialAvailableTimestamp`, `stakingLink` are UNVERIFIED.

No activity: full object (2.9 KB). `dailyUserVlm` still has 15 rows with `userCross`/`userAdd` `"0.0"` and the real `exchange` volume; the four user rates equal the base schedule; `activeStakingDiscount` is `{"bpsOfMaxSupply":"0.0","discount":"0.0"}`.

Weight 20. Fixtures: `userFees`, `userFees__empty`.

### 5.11 `userRateLimit`

Request: `{"type":"userRateLimit","user":addr}`.

Response: `{ "cumVlm": str-num, "nRequestsUsed": int, "nRequestsCap": int, "nRequestsSurplus": int }`.

`nRequestsCap = 10000 + floor(cumVlm)` (274398.81 -> 284398) [LIVE, matches DOCS].

No activity: `{"cumVlm":"0.0","nRequestsUsed":0,"nRequestsCap":10000,"nRequestsSurplus":0}`. Weight 20. Fixtures: `userRateLimit`, `userRateLimit__empty`.

### 5.12 `portfolio`

Request: `{"type":"portfolio","user":addr}`.

Response: array of exactly 8 `[period, Data]` pairs in this order: `day`, `week`, `month`, `allTime`, `perpDay`, `perpWeek`, `perpMonth`, `perpAllTime`.

```
Data = { "accountValueHistory": [ [ms, str-num] ], "pnlHistory": [ [ms, str-num] ], "vlm": str-num }
```

No activity: same 8 periods, each with 11 evenly spaced points of `"0.0"` and `"vlm":"0.0"` (4.4 KB). Missing `user`: 200 with that same zero body (1.5).

Weight 20. Fixtures: `portfolio`, `portfolio__empty`.

What the numbers are, measured on mainnet on 2026-12-16 (`portfolio` of 30 public addresses,
the leaderboard file `stats-data.hyperliquid.xyz/Mainnet/leaderboard` and `userFillsByTime`,
fetched within minutes; two are kept in `fixtures/portfolio`) [LIVE]:

- The plain windows value the whole account: every perp dex, spot (USDC and each token at its
  price) and vault shares. An address with no perp, 0.32 spot USDC and 317971.66 in HLP shows
  337899.83 (spot tokens make up the rest). The `perp*` windows value every perp dex: a
  first-dex value of 15000.794492 and an `xyz` value of 0.009352 show as 15000.803844.
  Sub-accounts are not included.
- Each window's `pnlHistory` starts at `"0.0"` at its first point and `accountValue - pnl` moves
  only with deposits, withdrawals and transfers; PnL of the window = last point's PnL.
- `vlm` is the sum over the account's fills since the window's first point, taker and maker, of
  `px × sz` rounded down to the cent: 147 fills of one week give 694478.06, the `vlm` shown, where
  the unrounded sum is 694478.73. For 13 of 14 active addresses the `day` `vlm` equals the fills
  since the window's first point; for two of them that is not the fills of the last 24 hours and
  for three not the fills of the UTC days the window touches. `perp*` windows count perp fills
  only (builder dexes included).

The leaderboard row of an address (`windowPerformances` per window) [LIVE]:

- `accountValue` is the plain (whole-account) value, with every sub-account's added: a master
  whose own `portfolio` value is 2.07M has 57.7M on the leaderboard, and none of its 50
  sub-accounts has a row. Vaults have rows (HLP does).
- `pnl` is the window PnL of whichever series, plain or `perp`, made more. Of five addresses
  without sub-accounts (20 windows), every row follows the series with the larger PnL; its
  implied capital (`pnl / roi`) equals that series' peak capital to the cent in 11 windows, the
  PnL and ROI are 0 in 3, the price moved between the two fetches in 2, and for one address the
  capital is exactly 100.0 above in all four windows.
- `roi` is that PnL over the most capital the series had at work in the window,
  `roi = pnl / max over its points of (accountValue - pnl)`, rounded to 10 decimals. 0x57cf...
  had an all-time perp PnL of -137527.91 and a peak of 148010.89 of capital, so -0.9291742655,
  where the value now (0) less the PnL would give -1.0. Where no withdrawal happened the peak is
  the capital now, `accountValue - pnl` (7776 of 46742 all-time rows).
- `vlm` is the plain series' volume (spot fills included) whichever series the PnL came from.
- `roi` is `"0.0"` when the PnL is 0 or rounds to 0 at 10 decimals.

Shadowbook reproduces these from its samples ([`sb_server::portfolio`], `docs/configuration.md`).

### 5.13 `extraAgents`

Request: `{"type":"extraAgents","user":addr}`.

Response: array of `{ "name": str, "address": addr, "validUntil": ms }` (named API wallets).

No activity: `[]`. Weight 20. Fixtures: `extraAgents`, `extraAgents__empty`.

### 5.14 `userRole`

Request: `{"type":"userRole","user":addr}`.

| Response | When |
|---|---|
| `{"role":"missing"}` | Address never seen (also the no-activity answer) |
| `{"role":"user"}` | Normal account |
| `{"role":"agent","data":{"user":"0x…"}}` | API wallet; `data.user` is the master |
| `{"role":"vault"}` | Vault address |
| `{"role":"subAccount","data":{"master":"0x…"}}` | Sub-account; `data.master` is its master. [DOCS]; seen live on testnet 2026-12-16 for `0x1d9470d4b963f552e6f671a81619d395877bf409` (the address of the Python SDK's signing test vector). Shadowbook answers it for its paper sub-accounts |

Weight 60. Fixtures: `userRole`, `userRole__empty`, `userRole__vault`, `userRole__agent`.

### 5.15 `maxBuilderFee`

Request: `{"type":"maxBuilderFee","user":addr,"builder":addr}`.

Response: a bare JSON integer, in tenths of a basis point (`1` = 0.001%) [DOCS]. `0` when nothing is approved, which is also the no-activity answer.

Missing or malformed `builder`: E422. Weight 20. Fixtures: `maxBuilderFee`, `maxBuilderFee__empty`. A non-zero value was not captured.

### 5.16 `referral`

Request: `{"type":"referral","user":addr}`.

```
{ "referredBy": { "referrer": addr, "code": str }|null,
  "cumVlm": str-num, "unclaimedRewards": str-num, "claimedRewards": str-num, "builderRewards": str-num,
  "referrerState": { "stage": "ready", "data": { "code": str, "nReferrals": int, "referralStates": [...] } }
                 | { "stage": "needToCreateCode" }
                 | { "stage": "needToTrade", "data": { "required": str-num } },
  "rewardHistory": [],
  "tokenToState": [ [int token, { "cumVlm", "unclaimedRewards", "claimedRewards", "builderRewards" }] ] }
```

No activity: `referredBy: null`, zero amounts, `referrerState {"stage":"needToTrade","data":{"required":"10000.0"}}`, `tokenToState: []`. Row shapes inside `referralStates` and `rewardHistory` were not captured.

Shadowbook fills `cumVlm` from the paper account and moves `referrerState` through `needToTrade`,
`needToCreateCode` (after $10,000 traded) and `ready` (after `registerReferrer`; `referralStates`
stays empty); see `exchange.md` 11.12.

Weight 20. Fixtures: `referral`, `referral__empty`, `referral__vault`.

### 5.17 `subAccounts`

Request: `{"type":"subAccounts","user":addr}`.

Response: JSON **`null`** when the user has no sub-accounts (not `[]`). Every address probed returned `null`, including the docs' own example master.

Populated shape [DOCS]: array of `{ "name": str, "subAccountUser": addr, "master": addr, "clearinghouseState": <5.1>, "spotState": { "balances": [...] } }`. The key set was seen live on testnet (2026-12-16, master `0x624a7ec5d0c976e148e060caa382aa8504ddfa8d`, 4 rows); no populated body is saved as a fixture.

Shadowbook lists the master's paper sub-accounts in creation order with their current `clearinghouseState` (first dex) and `spotClearinghouseState`, and `null` when there are none (`exchange.md` 11.13).

Weight 20. Fixtures: `subAccounts`, `subAccounts__empty`.

## 6. The `dex` parameter (HIP-3) in one table [LIVE unless noted]

| Type | `dex` accepted | Omitted or `""` | `"xyz"` | Unknown name | Non-string |
|---|---|---|---|---|---|
| `meta`, `metaAndAssetCtxs` | yes | first dex | that dex only | E500 | E422 |
| `allMids` | yes | first dex + spot + outcomes | `xyz:*` keys only | 200 `null` | not probed |
| `clearinghouseState` | yes | first dex | that dex's margin and positions | E500 | not probed |
| `openOrders`, `frontendOpenOrders` | yes | first dex + spot [DOCS] | that dex | E500 | not probed |
| `l2Book`, `candleSnapshot`, `fundingHistory` | no | pass `coin: "xyz:NAME"` | | | |
| `userFills*`, `historicalOrders`, `orderStatus` | no | all dexes mixed, `coin: "xyz:NAME"` | | | |
| `predictedFundings`, `spotMeta` | ignored | | | | |
| `perpDexs`, `allPerpMetas` | n/a | enumerate dexes | | | |

## 7. Coverage of the remaining "malformed input" cells

Everything not listed in a per-type table follows 1.4 mechanically. Confirmed live for each of: `openOrders`, `frontendOpenOrders`, `userFills`, `historicalOrders`, `userFees`, `userRateLimit`, `spotClearinghouseState`, `extraAgents`, `userRole`, `referral`, `subAccounts`, `clearinghouseState` -> missing `user` is E422. Types with no parameters (`meta`, `allMids`, `spotMeta`, `perpDexs`, `exchangeStatus`, …) cannot be malformed beyond section 1.

## 8. Classification for the mirror

(a) pure market data: proxy or cache from upstream. (b) account data: must come from paper state. (c) mixed: paper state combined with upstream values when the response is built.

| Type | Class | Notes |
|---|---|---|
| `meta` | a | Cache; changes on listings and leverage changes. |
| `metaAndAssetCtxs` | a | Short TTL; source of mark/oracle for paper margin. |
| `allMids` | a | Short TTL or feed from WS `allMids`. |
| `l2Book` | a | Proxy; all `nSigFigs`/`mantissa` variants pass through. |
| `candleSnapshot` | a | Proxy. Paper fills do not alter candles. In a replay, built from the replayed trades. |
| `fundingHistory` | a | Proxy. In a replay, the recorded settlements (premium `0.0`). |
| `predictedFundings` | a | Proxy. |
| `spotMeta` | a | Cache (144 KB). |
| `spotMetaAndAssetCtxs` | a | Short TTL (367 KB). |
| `perpDexs` | a | Cache. |
| `allPerpMetas` | a | Cache. |
| `exchangeStatus` | a | Proxy, or synthesize `{"specialStatuses":null,"time":now}`. |
| `clearinghouseState` | c | Paper positions and balance; `positionValue`, `unrealizedPnl`, `marginUsed`, `liquidationPx`, `withdrawable` need upstream mark prices; `maxLeverage` from upstream meta. |
| `spotClearinghouseState` | b | Paper balances; `coin`/`token` names from upstream `spotMeta`. |
| `openOrders` | b | |
| `frontendOpenOrders` | b | |
| `orderStatus` | b | Must return `unknownOid` for oids that exist only upstream. |
| `historicalOrders` | b | One row per status change. |
| `userFills` | b | |
| `userFillsByTime` | b | |
| `userFunding` | b | Stored rows; the rate applied when the row is created comes from upstream funding. |
| `userFees` | c | `dailyUserVlm[].exchange` and `feeSchedule` from upstream; user volumes and rates from paper state. |
| `userRateLimit` | b | `10000 + floor(paper cumVlm)`. |
| `portfolio` | b | Two series as on mainnet: the plain windows value perps, spot (tokens at their USDC pair's price, or for a token with no USDC pair, such as `STHYPE` against `USDH`, its pair's price times the quote's USDC price; HIP-4 shares included) and vault shares, the `perp*` windows every perp dex. PnL is value less start less net flows, kept per series by the session ledger (a move between the account's own balances is no flow for the plain series; spot and vault moves are flows for `perp*`). Volume: every fill since the window's first point at `px × sz` rounded down to the cent, perp fills only for `perp*`. Sampled every 15 min of exchange time, thinned to 2 h after a day, 12 h after a week, daily after a month, plus the current point. Each window starts at its last sample at or before the window start, and its PnL and volume are measured from there. When the account's history begins inside the window (and always for `allTime`), they are measured from the account's start. With a data directory the history and ledger are saved in the snapshot and continue after a restart; without one they start again with each run. |
| `extraAgents` | b | Paper agent registry (`approveAgent`). |
| `userRole` | b | `missing` / `user` / `agent` / `subAccount` / `vault` from paper registry. |
| `maxBuilderFee` | b | Paper approvals (`approveBuilderFee`); `0` by default. |
| `referral` | b | Static no-referral body is enough. |
| `subAccounts` | b | Paper sub-accounts (`createSubAccount`), `null` when there are none. |
| `vaultDetails` | b | A paper vault (`createVault`) in the live shape: `followers` with the leader's row named `"Leader"`, `followerState` and `maxWithdrawable` for `user`, `leaderCommission` 0.1, `relationship` `{"type":"normal"}`, `apr` 0, `portfolio` one sample. Any other address is proxied upstream with `user` removed. |
| `userVaultEquities` | b | Paper vault holdings `[{vaultAddress, equity, lockedUntilTimestamp}]` (live carries `lockedUntilTimestamp`, which the docs leave out; mainnet 2026-12-16), `[]` when none. |
| `leadingVaults` | b | Paper vaults the user leads, `[{address, name}]`, `[]` when none (live shapes, 2026-12-16). |
| `allBorrowLendReserveStates`, `borrowLendReserveState`, `gossipPriorityAuctionStatus`, `gossipRootIps`, `outcomeTemplates`, `perpConciseAnnotations`, `tokenConciseAnnotations`, `tokenAnnotation`, `perpDexStatus`, `settledOutcome`, `validatorL1Votes`, `usdcRouting` | a | Proxied. Each answered 200 on mainnet on 2026-12-16; they came up when every type the TypeScript SDK sends was probed against mainnet and Shadowbook. |
| `webData2` | c | The frontend's snapshot in mainnet's key order (compared live, 2026-12-16): paper `clearinghouseState` (first dex), `frontendOpenOrders`, `leadingVaults`, `totalVaultEquity`, `isVault` and first-dex `twapStates`; upstream `meta`, `assetCtxs`, `spotAssetCtxs` and `perpsAtOpenInterestCap` (`[]` in a replay, which has no fixture for it). `agentAddress` and `agentValidUntil` are `null` and `cumLedger` `"0.0"`, as for a fresh address. |
| `activeAssetData` | b | The websocket frame's payload for a perp; `null` with 500 for anything else (`NOPE`, `PURR/USDC` on mainnet, 2026-12-16). |
| `approvedBuilders` | b | Builders with an approved fee (`approveBuilderFee`), lowercase; `[]` when none. |
| `subAccounts2` | b | `subAccounts` with `dexToClearinghouseState` `[[dex, state], ...]` for the first dex and every builder dex; `null` when none. |
| `userTwapSliceFillsByTime` | b | `userTwapSliceFills` within `startTime..=endTime`; `startTime` required (422 without it, as on mainnet). |
| `preTransferCheck` | b | `userExists` and `userHasSentTx` once the address has a paper account (or a signed request); `fee` `"1.0"` for a new address, `"0.0"` otherwise (mainnet answers for a fresh and an active address, 2026-12-16). Reading it does not open an account. |
| `isVip`, `legalCheck`, `delegatorSummary`, `borrowLendUserState`, `userBorrowLendInterest` | b | Mainnet's answer for a fresh address (2026-12-16): `false`; `{"acceptedTerms":false,"userAllowed":true,"restrictions":"a"}`; zero delegation; `{"tokenToState":[],"health":"healthy","healthFactor":null}`; `[]`. Shadowbook models no VIP tier, terms, staking or borrow/lend. |

No type is safe to proxy with the caller's address: a paper user's real mainnet address may have real positions, and returning those would be wrong.

## 9. Docs versus live

| Topic | Docs | Live |
|---|---|---|
| `l2Book` `mantissa` | accepts 1, 2, 5 | `1` is E500; `2`, `5`, `null` work |
| `candleSnapshot` history | 5000 most recent | 5053 returned for `1m` |
| `candleSnapshot` `1M` | not specified | fixed 30-day buckets |
| `allPerpMetas` | nested arrays, universe-only example | flat array of full meta objects |
| `openOrders` row | no `origSz` in example | `origSz` always present |
| `subAccounts` with none | not stated | `null` |
| `allMids` unknown dex | not stated | 200 `null` (other types E500) |
| `historicalOrders` status list | six values in the example | full `orderStatus` list applies |
| `spotMetaAndAssetCtxs` | example looks index-aligned | not aligned; join on `coin` |
| Error bodies for bad info requests | not documented | section 1.4 |

## 10. Open questions

1. 429 response for the IP weight limit (body, headers, `Retry-After`): not provoked.
2. `openOrders`: does a `cloid` key appear when the order has one, and are HIP-3 orders listed without `dex`?
3. Isolated-position `leverage` object and a populated HIP-3 `clearinghouseState`: no live sample.
4. Non-zero `maxBuilderFee`: docs only (`builderFee` on fills was seen live, 5.x `userFills`). A populated `subAccounts` body and `userRole` `subAccount` were seen live on testnet but are not saved as fixtures.
5. `exchangeStatus.specialStatuses` when non-null.
6. Whether rate-limit weights are enforced exactly as documented (not measured).
