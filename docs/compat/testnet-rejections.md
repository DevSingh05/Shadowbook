# Testnet rejection strings (issue #29)

Captured 2026-11-21 04:31–04:35 UTC against `https://api.hyperliquid-testnet.xyz/exchange`,
41 signed requests, one per case, 1.5 s apart. Signed with hyperliquid-python-sdk 0.24.0
(`sign_l1_action(..., is_mainnet=False)`, i.e. phantom-agent source `"b"`) from a throwaway key
that was never funded. Raw captures: `fixtures/testnet-rejections/<case>.json`
(`request_action` = the posted body minus `signature`; `response`; `http_status`;
`content_type`; `captured_at`). Capture script: `.research/testnet/capture.py` (gitignored).

Nothing was sent to mainnet. No funds were moved.

## Headline findings

1. **The account-existence check runs before every semantic check.** For an unknown signer, every
   L1 action that deserializes (order, cancel, modify, updateLeverage, updateIsolatedMargin,
   scheduleCancel, noop, empty batch, unapproved builder, unknown vault) returns the same string,
   and so do a 3-day-old nonce, a nonce 2 days ahead and an `expiresAfter` a minute in the past:
   `{"status":"err","response":"User or API Wallet 0x<lowercase signer> does not exist."}`, HTTP 200.
   The order is: JSON/serde → signature recovery → signer exists → (nonce, expiry, vault, payload).
2. **User-signed actions use a different string** for the same situation:
   `Must deposit before performing actions. User: 0x<lowercase address>` (no trailing period).
3. **Wire-type errors are HTTP 422 with plain text** (`text/plain; charset=utf-8`)
   `Failed to deserialize the JSON body into the target type`: unknown `tif`, unknown action type,
   missing `signature`, price as a JSON number, negative size `"-0.001"`, malformed cloid `"0x12"`,
   nonce as a string, `r`/`s` with 66 hex digits.
4. **The server hashes its own typed re-serialization, not the received text.** A missing
   `grouping` is defaulted (not a 422) and `p:"50000.0"` is canonicalized; both then recover a
   *different* signer (the SDK hashed what it sent). This confirms the trailing-zero rule in
   `exchange.md` §9.
5. Signature leniency: `v` of `0`/`1` is accepted like `27`/`28`; uppercase hex and `r` without
   `0x` are accepted (same signer recovered). `v:29` gives `Unable to recover signer.` (HTTP 200).
6. A user-signed action with `hyperliquidChain:"Mainnet"` signed for mainnet and posted to testnet
   gives `Mainnet and testnet require different signature.` The mainnet mirror-image (a `"Testnet"`
   action posted to mainnet) is presumably the same text, UNVERIFIED.

**Still UNVERIFIED** (masked by finding 1): the exact strings for tick size, lot size, min
notional, bad asset, price band, reduce-only with no position, bad trigger price, cancel/modify
unknown oid, leverage above max, isolated margin with no position, bad/duplicate nonce, expired
`expiresAfter`, unknown vault, unapproved builder, scheduleCancel too soon. These need a funded
testnet account. The testnet faucet (`app.hyperliquid-testnet.xyz/drip`) requires a prior
**mainnet deposit from the same address** (official docs, "Testnet faucet"), so the run stopped
there as instructed; no deposit was made.

## Case table

Shadowbook column is read from source at `7affdf9` + working tree (`crates/sb-server/src/exchange.rs`,
`crates/sb-engine/src/{policy,types,engine}.rs`, `crates/sb-signing/src/primitives.rs`,
`crates/sb-types/src/{exchange,num}.rs`); `rules.rs` itself holds no strings. "AC=on" means the
default `auto_create = true`, under which an unknown signer gets a paper account and the request
proceeds; "AC=off" means `auto_create = false`. `<addr>` is the lowercase signer.

| # | Case | Testnet (exact) | Shadowbook now | Verdict |
|---|------|-----------------|----------------|---------|
| 01 | valid BTC order, unknown signer | 200 `User or API Wallet <addr> does not exist.` | AC=off: same string (lowercase, `exchange.rs:192`). AC=on: order accepted | match (AC=off) |
| 02 | tick size `p:"50000.5"` | 200 `User or API Wallet <addr> does not exist.` | AC=on: `Price must be divisible by tick size.` (per-order) | ordering match; string UNVERIFIED |
| 03 | lot size `s:"0.000001"` | same as 01 | AC=on: `Order has invalid size.` | ordering match; string UNVERIFIED |
| 04 | min notional `s:"0.0001"` @ 50000 | same as 01 | AC=on: `Order must have minimum value of $10.` | ordering match; string UNVERIFIED |
| 05 | bad asset `a:99999` | same as 01 (asset id is not checked at the serde stage) | AC=on: `Invalid asset.` | ordering match; string UNVERIFIED |
| 06 | price band `p:"200000"` | same as 01 | no band check found in engine | ordering match; string UNVERIFIED |
| 07 | invalid TIF `"Foo"` | 422 text `Failed to deserialize the JSON body into the target type` | 422, same text (`Tif` enum) | match |
| 08 | reduce-only, no position | same as 01 | AC=on: `Reduce only order would increase position.` | ordering match; string UNVERIFIED |
| 09 | trigger `triggerPx:"0"` | same as 01 | AC=on: `Trigger orders are not supported by Shadowbook yet.` | ordering match; string UNVERIFIED |
| 10 | cancel unknown oid | same as 01 | AC=on: `Order was never placed, already canceled, or filled.` | ordering match; string from docs |
| 11 | modify unknown oid | same as 01 | AC=on: `Cannot modify canceled or filled order` | ordering match; string UNVERIFIED |
| 12 | updateLeverage 100 on BTC (max 40) | same as 01 | AC=on: `Invalid leverage value.` (now the node table's `Invalid leverage value`, no period) | ordering match |
| 13 | updateIsolatedMargin, no position | same as 01 | AC=on: `Isolated margin is not supported by Shadowbook yet.` | ordering match; string UNVERIFIED |
| 14 | nonce 3 days old | same as 01 | AC=off: same as 01 (nonce checked after account, `exchange.rs:205`). AC=on: `Invalid nonce: … outside the window …` | ordering match; string UNVERIFIED |
| 15 | nonce 2 days ahead | same as 01 | as 14 | ordering match; string UNVERIFIED |
| 16 | `expiresAfter` 60 s in the past | same as 01 | AC=off: same as 01. AC=on: `Action expired: expiresAfter … is before the current time …` | ordering match; string UNVERIFIED |
| 17 | wrong signature (`r` low bit flipped) | 200 `User or API Wallet 0x7b48…8f8f does not exist.` (a random recovered address) | AC=off: same shape with the recovered address | match (AC=off) |
| 18 | L1 signed with mainnet source `"a"`, sent to testnet | 200 `… 0x56f0…a610 does not exist.` (testnet recovers with source `"b"` only) | Shadowbook tries both sources and reports the `default_source` one | n/a for a mainnet mirror; see note |
| 19 | zero size `s:"0"` | same as 01 | AC=on: `Order has zero size.` | ordering match; string UNVERIFIED |
| 20 | zero price `p:"0"` | same as 01 | AC=on: `Order has invalid price.` | ordering match; string UNVERIFIED |
| 21 | trailing zero `p:"50000.0"` | 200 `… 0xdadb…735b does not exist.` (**different signer**: server hashed `"50000"`) | hashes the raw text, recovers the real signer, accepts the order | **mismatch** |
| 22 | scheduleCancel 1 s ahead | same as 01 | AC=on: `Scheduled cancel time must be at least 5 seconds in the future.` (now the node table's `Scheduled cancel time too early, must be at least 5 seconds from now.`) | ordering match |
| 23 | noop | same as 01 | AC=on: accepted | match (AC=off) |
| 24 | order with empty `orders` | same as 01 | AC=on: `Empty batch.` (now the node table's `Orders are empty.`) | ordering match |
| 25 | unknown action type `fooBar` | 422 text `Failed to deserialize the JSON body into the target type` | 200 `Unsupported action type "fooBar": Shadowbook does not implement it.` | **mismatch** |
| 26 | body without `signature` | 422 same text | 422 same text | match |
| 27 | usdClassTransfer, unknown user | 200 `Must deposit before performing actions. User: <addr>` | AC=off: `User or API Wallet <addr> does not exist.` (gate at `exchange.rs:192` runs for user-signed too; `err_must_deposit` in `engine.rs:408` is not reached). AC=on: paper-mode/accepted | **mismatch** |
| 28 | approveAgent, unknown user | 200 `Must deposit before performing actions. User: <addr>` | AC=off: as 27 | **mismatch** |
| 29 | L1 with unknown `vaultAddress` | same as 01 | AC=off: same as 01 (vault checked after). AC=on: `Vault not registered: …` | ordering match; string UNVERIFIED |
| 30 | user-signed `hyperliquidChain:"Mainnet"` sent to testnet | 200 `Mainnet and testnet require different signature.` | hashes `hyperliquidChain` as sent and accepts either network (`sb-signing/src/user_signed.rs:254-260`) | **mismatch** (mainnet analogue UNVERIFIED) |
| 31 | `p` as JSON number | 422 same text | 422 (`ActionNum` requires a string) | match |
| 32 | negative size `s:"-0.001"` | 422 same text | parses as a number (`parse_decimal` accepts `-`), later a 200 per-order error | **mismatch** |
| 33 | cloid `c:"0x12"` | 422 same text | `c` is `Option<String>`, accepted verbatim | **mismatch** |
| 34 | order without `grouping` | 200 `… 0x8b37…7030 does not exist.` (defaulted, then **different signer**) | `grouping` required → 422 | **mismatch** (different either way; HL never 422s here) |
| 35 | `v` as 0/1 | same as 01 (correct signer) | `v` 0/1 mapped to 27/28 | match |
| 36 | `r`,`s` padded to 66 hex digits | 422 same text | 422 (`more than 64 hex digits`) | match |
| 37 | `r` uppercase hex | same as 01 (correct signer) | accepted (`nibble` takes A–F) | match |
| 38 | `v:29` | 200 `Unable to recover signer.` | 422 (`InvalidRecoveryId` fails envelope parse) | **mismatch** |
| 39 | `nonce` as a string | 422 same text | 422 | match |
| 40 | unapproved builder `f:10` | same as 01 | AC=on: `Builder fee has not been approved.` | ordering match; string UNVERIFIED |
| 41 | `r` without `0x` | same as 01 (correct signer) | 422 (`missing 0x prefix`) | **mismatch** |

Note on 18: on mainnet the server presumably recovers with source `"a"` only, so a testnet-signed
L1 action sent to mainnet would report a garbage address the same way. Shadowbook accepts either
source on purpose (`exchange.md` §4) and reports the `default_source` candidate when the signer is
unknown, which gives the same shape of message.

## Mismatch list

All nine were applied for issue #35. Every case in the table is now compared byte for byte (status,
`Content-Type`, body) by `crates/sb-server/tests/testnet_rejections.rs`, with `auto_create = false`
and signatures re-made offline from the capture key. The Shadowbook column above describes the code
before that change.

1. Unknown signer on a **user-signed** action (27, 28): return
   `Must deposit before performing actions. User: <addr>` instead of
   `User or API Wallet <addr> does not exist.` when `auto_create` is off.
2. Unknown action type (25): HTTP 422 `Failed to deserialize the JSON body into the target type`,
   not a 200 `Unsupported action type` error. (Keep the friendly text for *known* types Shadowbook
   does not implement, if desired; that is a deliberate deviation.)
3. `v` outside {0, 1, 27, 28} (38): HTTP 200 `{"status":"err","response":"Unable to recover signer."}`, not 422.
4. `r`/`s` without `0x` (41): accept.
5. Negative `s` (32) and probably negative `p`: 422 at deserialization.
6. Malformed cloid (33): 422 at deserialization (cloid must be `0x` + 32 hex).
7. Missing `grouping` (34): default to `"na"` instead of 422, and hash the re-serialized action
   (which then yields a wrong-signer error for SDK-signed bodies that omitted it).
8. Non-canonical numbers such as `"50000.0"` (21): hash the canonical form (`float_to_wire` of the
   value), which turns them into a wrong-signer error, as on Hyperliquid.
9. User-signed `hyperliquidChain` that does not match the mirror's network (30): reject with
   `Mainnet and testnet require different signature.` (exact text on mainnet UNVERIFIED).

Ordering (account existence before nonce, expiry and vault) already matches when
`auto_create = false`.
