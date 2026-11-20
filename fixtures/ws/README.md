# fixtures/ws

Raw frames recorded from `wss://api.hyperliquid.xyz/ws` (mainnet, read-only public subscriptions, no account). Used by `docs/spec/websocket.md` and `docs/spec/market-data-measurements.md`.

## Line format

One JSON object per line:

```json
{"recv_ms":1795215402334.629,"msg":{"channel":"subscriptionResponse","data":{...}}}
```

| Field | Meaning |
|---|---|
| `recv_ms` | Local wall-clock time the frame was read, milliseconds since the Unix epoch, float with microsecond digits. Local clock was not disciplined against the exchange, so absolute lag figures carry an unknown constant offset. |
| `msg` | The server frame. The frame text was embedded **verbatim** (not re-serialized), so key order, number formatting and string-vs-number types are exactly what the server sent. |

Frames are in receive order. Outgoing messages (subscribes, pings) are not recorded. Each file is one connection. The client sent `{"method":"ping"}` every 50 s, so each file contains three `{"channel":"pong"}` frames. Subscribes were sent back to back in the order listed below; the first frame of every channel that has a snapshot is that snapshot.

## Files

Two capture runs, each ~190 s, all connections of a run opened at the same moment.

| File | Run start (UTC) | Duration | Frames | Subscriptions on the connection |
|---|---|---|---|---|
| `BTC.jsonl` | 2026-11-20 22:56:42 | 189.7 s | 1572 | `l2Book`, `trades`, `bbo` |
| `ETH.jsonl` | 2026-11-20 22:56:42 | 189.3 s | 1364 | `l2Book`, `trades`, `bbo` |
| `ENA.jsonl` | 2026-11-20 22:56:42 | 189.3 s | 400 | `l2Book`, `trades`, `bbo` |
| `xyz_XYZ100.jsonl` | 2026-11-20 22:56:42 | 189.2 s | 465 | `l2Book`, `trades`, `bbo` (coin `xyz:XYZ100`, a HIP-3 builder-dex perp) |
| `BTC.l2diff.jsonl` | 2026-11-20 22:56:42 | 189.3 s | 658 | `l2` (snapshot + diffs), `trades` |
| `BTC.all.jsonl` | 2026-11-20 23:03:28 | 189.7 s | 2784 | `l2Book`, `l2Book` with `fast:true`, `l2`, `trades`, `bbo` |
| `ETH.all.jsonl` | 2026-11-20 23:03:28 | 189.7 s | 2575 | same five |
| `ENA.all.jsonl` | 2026-11-20 23:03:28 | 189.8 s | 1345 | same five |
| `xyz_XYZ100.all.jsonl` | 2026-11-20 23:03:28 | 189.8 s | 1341 | same five |

The `*.all.jsonl` files are the ones to use for analysis: every book representation and the trade stream share one connection and one clock.

## Frame counts per channel

| File | `l2Book` (20 lv) | `l2Book` fast (5 lv) | `l2` snapshot / diff | `bbo` | `trades` frames (first is the snapshot) |
|---|---|---|---|---|---|
| `BTC.jsonl` | 17 | - | - | 1241 | 308 |
| `ETH.jsonl` | 17 | - | - | 1158 | 183 |
| `ENA.jsonl` | 17 | - | - | 357 | 20 |
| `xyz_XYZ100.jsonl` | 17 | - | - | 384 | 58 |
| `BTC.l2diff.jsonl` | - | - | 1 / 345 | - | 307 |
| `BTC.all.jsonl` | 17 | 350 | 1 / 349 | 1676 | 383 |
| `ETH.all.jsonl` | 17 | 350 | 1 / 349 | 1648 | 202 |
| `ENA.all.jsonl` | 17 | 350 | 1 / 340 | 612 | 17 |
| `xyz_XYZ100.all.jsonl` | 17 | 351 | 1 / 307 | 515 | 142 |

## How to tell the channels apart

| `msg.channel` | Discriminator | Content |
|---|---|---|
| `subscriptionResponse` | `data.subscription` | Ack, echoes the subscription with server defaults filled in. |
| `l2Book` | no `data.fast` key | Full 20x20 level snapshot, about every 12 s. |
| `l2Book` | `data.fast == true` | Full 5x5 level snapshot, about every 0.54 s. |
| `l2` | `data.s` | 20x20 snapshot (same shape as `l2Book` data). First `l2` frame only. |
| `l2` | `data.u` | Uncompressed diff `{c,t,l,r}`. |
| `l2` | `data.c` | Same diff, raw-DEFLATE compressed then base64. Decode: `json.loads(zlib.decompress(base64.b64decode(c), wbits=-15))`. |
| `bbo` | - | Best bid and ask, one frame per block in which either changed. |
| `trades` | - | Array of trades. First frame after the ack is a snapshot of the 30 most recent trades; later frames hold the trades of one block. |
| `pong` | - | Reply to the client's ping. No `data` key. |

## Not in this directory

User channels, error frames, `post` responses and idle-timeout transcripts were probed live for the spec but are not stored here; representative frames are quoted in `docs/spec/websocket.md`. Nothing here needs an account and no signed request was ever sent.

## Reproducing the numbers

`.research/ws/measure.py fixtures/ws` (gitignored scratch, standard library only) prints every figure quoted in `docs/spec/market-data-measurements.md`. `.research/ws/record.py <outdir> <seconds> <coin>[=std|all|l2diff] ...` is the recorder (needs the `websockets` package).
