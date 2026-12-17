# `POST /exchange` — wire format, signing, responses

Research spec for Shadowbook. Everything a bot sends to and expects back from Hyperliquid's
`/exchange` endpoint, so that Shadowbook can answer byte-compatibly.

## 0. Sources and how to read this document

| Tag | Meaning |
| --- | --- |
| **[DOCS]** | Official docs, `hyperliquid.gitbook.io/hyperliquid-docs` (fetched 2026-11-20) |
| **[PY]** | `hyperliquid-python-sdk` @ `2fdb18f9517675ea03695a0962bd19eece9c83f0` (v0.24.0) |
| **[RS]** | `hyperliquid-rust-sdk` @ `aac75585daf12d0a3761126cc7da7a5e035b5853` (v0.6.0) |
| **[LIVE]** | Observed on `https://api.hyperliquid.xyz` on 2026-11-20 (read-only `/info` requests) |
| **[VEC]** | Reproduced offline by running the Python SDK signing code; see `fixtures/signing/` |
| **[TS]** | `nktkas/hyperliquid` TypeScript SDK (community, not official), `main` read 2026-12-16: its request schemas and tests that assert testnet error prefixes |
| **UNVERIFIED** | Not confirmed by any of the above. Either recalled from general knowledge or inferred. Do not treat as fact. |

Hard limit of this research: **no request with an action was ever sent to the real `/exchange`**
(by rule). Therefore every `/exchange` *response* shape below comes from [DOCS], [PY] or [RS], never
from [LIVE]. Error strings that are not printed in the docs are UNVERIFIED and are flagged
individually. The cheapest way to close those gaps is a capture run against **testnet** with a
funded throwaway key (see section 15).

---

## 1. Transport

| Property | Value | Source |
| --- | --- | --- |
| Method / path | `POST /exchange` | [DOCS] |
| Request header | `Content-Type: application/json` (required) | [DOCS]; [PY] `api.py` sets it on the session; [RS] `req.rs` sets it per request |
| Body | one JSON object, the *envelope* (section 2) | [DOCS] |
| Success HTTP status | `200` with `Content-Type: application/json` — **also for business errors**. A rejected order is HTTP 200. | [DOCS] ("200: OK Error Response") |
| Server headers seen on `/info` | `Server: nginx/…`, `access-control-allow-origin: *`, `access-control-expose-headers: *`, `vary: origin`, `vary: access-control-request-method`, `vary: access-control-request-headers` | [LIVE] |

The same envelope can be sent over WebSocket as
`{"method":"post","id":<n>,"request":{"type":"action","payload":<envelope>}}`; the response payload
is the same JSON the HTTP endpoint would return, wrapped as
`{"channel":"post","data":{"id":<n>,"response":{"type":"action","payload":{…}}}}`, or
`"type":"error"` with a string payload mirroring the HTTP status and description [DOCS].

### 1.1 HTTP-level failures (before the action is looked at)

Observed on `/info` [LIVE]. The framework messages are generic body-extractor messages, so
`/exchange` almost certainly returns the same — but that is **UNVERIFIED for `/exchange`** itself.

| Condition | Status | `Content-Type` | Body (exact, no trailing newline) |
| --- | --- | --- | --- |
| Body is not JSON, or empty body | `400` | `text/plain; charset=utf-8` | `Failed to parse the request body as JSON` |
| Valid JSON that does not match the expected type (unknown `type`, missing field, wrong JSON type) | `422` | `text/plain; charset=utf-8` | `Failed to deserialize the JSON body into the target type` |
| Missing or non-JSON `Content-Type` | `415` | `text/plain; charset=utf-8` | ``Expected request with `Content-Type: application/json` `` (with the backticks) |
| `GET` instead of `POST` (seen on both `/info` and `/exchange`) | `405` | none | empty body, header `allow: POST` |
| Unknown path | `404` | none | empty body |
| IP rate limit exceeded | `429` | UNVERIFIED | UNVERIFIED — see `trading-rules.md` section 13 |

How the SDKs react to these, which is what Shadowbook must not break:

- [PY] `API._handle_exception`: status `< 400` → parse JSON. `4xx` → tries `json.loads(body)`; if
  that fails (plain text bodies as above) raises `ClientError(status_code, None, response.text, None, headers)`;
  if it parses, it reads `err["code"]`, `err["msg"]`, optional `err["data"]`. `5xx` → `ServerError(status_code, text)`.
  A `200` whose body is not JSON becomes `{"error": "Could not parse JSON: <text>"}`.
- [RS] `req.rs parse_response`: `4xx` → `Error::ClientRequest{status_code, error_code, error_message, error_data}`
  (tries to parse `{"data": String, "code": u16, "msg": String}`, falls back to the raw text); `5xx` → `Error::ServerRequest`.

---

## 2. The envelope

```json
{
  "action": { "type": "order", "...": "..." },
  "nonce": 1795215440760,
  "signature": { "r": "0x…", "s": "0x…", "v": 27 },
  "vaultAddress": null,
  "expiresAfter": null
}
```

| Field | JSON type | Required | Notes |
| --- | --- | --- | --- |
| `action` | object | yes | Tagged by `action.type`. Shapes in section 11. |
| `nonce` | number (u64, ms) | yes | "Recommended to use the current timestamp in milliseconds" [DOCS]. Rules in section 8. |
| `signature` | object `{r, s, v}` | yes | Section 3. |
| `vaultAddress` | string or `null` or absent | no | 42-char hex address of the vault **or sub-account** being traded for [DOCS]. |
| `expiresAfter` | number (ms) or `null` or absent | no | Section 9. |

What the official clients actually put on the wire — Shadowbook must accept all of these:

| Client | `vaultAddress` | `expiresAfter` |
| --- | --- | --- |
| [PY] `Exchange._post_action` | always present; `null` when unset; **forced to `null` for `usdClassTransfer` and `sendAsset`** even when a vault is configured | always present; `null` when unset |
| [RS] `ExchangePayload` | always present; `null` when unset | **key never sent** (the struct has no such field) |

Envelope key order: [PY] `action, nonce, signature, vaultAddress, expiresAfter`;
[RS] `action, signature, nonce, vaultAddress`. Order is irrelevant for the envelope (it is not hashed
as JSON), so parse it order-independently.

`vaultAddress` casing: it is hashed as 20 raw bytes (section 4.1) so its case does not affect the
signature. The docs still recommend lowercasing every address "before signing and sending" [DOCS].

---

## 3. The `signature` object

```json
{ "r": "0x53749d5b30552aeb2fca34b530185976545bb22d0b3ce6f62e31be961a59298", "s": "0x755c…8ed8", "v": 27 }
```

- `r`, `s`: hex strings with `0x` prefix. **Not zero-padded.** [PY] uses `eth_utils.to_hex(int)`,
  so a leading zero nibble/byte is dropped: the example above is a real SDK test value with 63 hex
  digits. Parse as a big-endian integer of 1 to 64 hex digits, then left-pad to 32 bytes. [VEC]
  `order_gtc_with_cloid_sdk_test` (63 digits) and `dummy_with_vault_sdk_test` (62 digits) cover this.
  [RS] serialises alloy `U256` values, which use the same minimal-hex form (not executed here; read from source).
- `v`: JSON **number**, `27` or `28` ([PY] `signed["v"]`; [RS] `27 + y_parity`). The docs' WebSocket
  example shows `"v": "..."`, a placeholder string, not evidence that strings are accepted. Whether
  the server also accepts `0`/`1` or a string is UNVERIFIED; accept `27`/`28` numbers, and consider
  tolerating `0`/`1`.
- Key order is `r, s, v` in both SDKs.

---

## 4. Signing scheme 1 — "L1 actions" (phantom agent)

Used by every trading action: `order`, `cancel`, `cancelByCloid`, `modify`, `batchModify`,
`scheduleCancel`, `updateLeverage`, `updateIsolatedMargin`, `twapOrder`, `twapCancel`, `noop`,
`setReferrer`, `createSubAccount`, `subAccountTransfer`, `vaultTransfer`, … [PY] `sign_l1_action`.

### 4.1 Action hash

[PY] `signing.py action_hash`, reproduced bit-for-bit by [VEC] (`hashPreimage` → `actionHash`):

```
preimage  = msgpack(action)                       // see 4.2
          ++ nonce            as 8 bytes, big-endian (u64)
          ++ 0x00                                  if vaultAddress is None
             0x01 ++ 20 raw address bytes          otherwise
          ++ 0x00 ++ expiresAfter as 8 bytes BE    only if expiresAfter is not None
actionHash = keccak256(preimage)                   // 32 bytes, called "connectionId"
```

Notes:

- When `expiresAfter` is absent **nothing** is appended; when present the marker byte is `0x00`
  (not `0x01`). [PY]
- [RS] `Actions::hash` has no `expiresAfter` branch at all, consistent with it never sending the field.
- The action hash does **not** depend on mainnet/testnet. Only the EIP-712 message does (4.3).

### 4.2 msgpack encoding of the action

The action is encoded with plain `msgpack.packb(action)` [PY] / `rmp_serde::to_vec_named` [RS]:

- Structs are **maps with string keys** (named), never arrays.
- **Key order is significant** ("the order of fields matter for msgpack" [DOCS]). The canonical
  order is the order in which the SDK builds the dict; it is listed per action in section 11.
- Smallest encoding is always used. From the vectors: maps ≤15 entries `0x80|n`; arrays ≤15
  `0x90|n` (16+ orders in a batch → `0xdc` array16); strings ≤31 bytes `0xa0|n`, 32–255 bytes `0xd9 n`
  (a 42-char address is `d9 2a …`); `true` `0xc3`, `false` `0xc2`; non-negative ints `0x00–0x7f`,
  `0xcc` u8, `0xcd` u16, `0xce` u32, `0xcf` u64 (oids today are > 2^32, e.g. `612015280901`);
  negative ints (`ntli` when removing margin) `0xe0–0xff`, `0xd0` i8, `0xd1` i16, `0xd2` i32, `0xd3` i64;
  `null` `0xc0`.
- Prices and sizes are **strings** in the action, so no floats are ever msgpack-encoded by the
  standard actions.
- Optional fields are **omitted, not null**: `c` (cloid) when there is none, `builder` when there is
  none, `time` in `scheduleCancel` when unsetting, `f` in cancels when false, `a` in modifies when
  false. "Note that `f` must be skipped if false, i.e. actions hashed with `f: false` will be
  rejected" [DOCS]; same wording for `a`.

**Design consequence (important):** the server cannot hash "the JSON it received, in the key order
it received it".

1. [RS] builds the hash from the Rust struct (declaration order, `type` tag first) but sends
   `serde_json::to_value(&action)`. The SDK's `Cargo.toml` does not enable serde_json's
   `preserve_order`, so the JSON object keys go out **alphabetically sorted** while the hash was
   computed in struct order. (Read from source, not executed — treat the "alphabetical" detail as
   UNVERIFIED, but the conclusion holds either way.)
2. The real server evidently deserialises into typed structs and re-serialises canonically; this is
   why `f:false` is rejected (a typed re-serialisation drops it) and why wrong signatures surface as
   "a different signer was recovered" rather than "bad signature".

So Shadowbook must: parse the action into a typed struct per `action.type`, re-encode it to msgpack
with the canonical field order of section 11 and the omission rules above, then hash. A cheap
robustness fallback is to *also* try the as-received key order if the canonical attempt recovers an
unknown signer.

### 4.3 EIP-712 "phantom agent"

```
phantomAgent = { source: "a" (mainnet) | "b" (testnet), connectionId: actionHash }

domain = { name: "Exchange", version: "1", chainId: 1337,
           verifyingContract: 0x0000000000000000000000000000000000000000 }
types  = { Agent: [ {name:"source", type:"string"}, {name:"connectionId", type:"bytes32"} ] }
primaryType = "Agent"
```

[PY] `construct_phantom_agent`, `l1_payload`; [RS] `signature/agent.rs`, `create_signature.rs`.

```
domainSeparator = 0xd79297fcdf2ffcd4ae223d01edaa2ba214ff8f401d7c9300d995d17c82aa4040     [VEC]
structHash      = keccak256( keccak256("Agent(string source,bytes32 connectionId)")
                             ++ keccak256(utf8(source)) ++ connectionId )
digest          = keccak256( 0x19 0x01 ++ domainSeparator ++ structHash )
signature       = secp256k1_sign(digest, key)          // v = 27 + recovery id
```

The chain id is the constant `1337` regardless of network; it is not the wallet's chain.

---

## 5. Signing scheme 2 — "user-signed actions"

Human-readable EIP-712 messages that a browser wallet can display. Used for actions that only the
**master key** may authorise: `approveAgent`, `approveBuilderFee`, `usdClassTransfer`, `usdSend`,
`spotSend`, `withdraw3`, `sendAsset`, `tokenDelegate`, `userDexAbstraction`, `userSetAbstraction`,
`convertToMultiSigUser` [PY] `sign_user_signed_action`. There is **no msgpack and no action hash**.

```
domain = { name: "HyperliquidSignTransaction", version: "1",
           chainId: int(action.signatureChainId, 16),
           verifyingContract: 0x0000000000000000000000000000000000000000 }
primaryType = "HyperliquidTransaction:<Name>"
message     = the action object itself (EIP-712 picks only the typed fields; `type` and
              `signatureChainId` are ignored by the struct hash)
```

- The action carries two extra fields that the SDK injects before signing:
  `"signatureChainId"` (hex string; the EIP-712 domain chain id — "can be any chain" [PY]) and
  `"hyperliquidChain"` (`"Mainnet"` | `"Testnet"`, part of the signed struct — "prevents replaying
  an action on a different chain" [PY]).
- `signatureChainId` values in the wild: [PY] `"0x66eee"` (421614, Arbitrum Sepolia) for **both**
  mainnet and testnet; [RS] `421614` serialised as `"0x66eee"`; docs example `"0xa4b1"` (Arbitrum One).
  The server must read the chain id from the action, never assume it. [VEC]
  `approve_agent_signature_chain_arbitrum` covers `0xa4b1`.
  Domain separator for `0x66eee`: `0xfeb1393ca4412a4ca577bd51d04f0a77033514c602f4d0a11490fb95f7428df6` [VEC].
- `expiresAfter` is "not supported on user_signed actions … and must be None" [PY]; "User-signed
  actions such as Core USDC transfer do not support the `expiresAfter` field" [DOCS].
- `vaultAddress` is not part of the signature at all in this scheme.

Type strings (field order is the EIP-712 order and is therefore significant):

| `action.type` | primaryType | Fields |
| --- | --- | --- |
| `approveAgent` | `HyperliquidTransaction:ApproveAgent` | `string hyperliquidChain, address agentAddress, string agentName, uint64 nonce` |
| `approveBuilderFee` | `HyperliquidTransaction:ApproveBuilderFee` | `string hyperliquidChain, string maxFeeRate, address builder, uint64 nonce` |
| `usdClassTransfer` | `HyperliquidTransaction:UsdClassTransfer` | `string hyperliquidChain, string amount, bool toPerp, uint64 nonce` |
| `usdSend` | `HyperliquidTransaction:UsdSend` | `string hyperliquidChain, string destination, string amount, uint64 time` |
| `spotSend` | `HyperliquidTransaction:SpotSend` | `string hyperliquidChain, string destination, string token, string amount, uint64 time` |
| `withdraw3` | `HyperliquidTransaction:Withdraw` | `string hyperliquidChain, string destination, string amount, uint64 time` |
| `sendAsset` | `HyperliquidTransaction:SendAsset` | `string hyperliquidChain, string destination, string sourceDex, string destinationDex, string token, string amount, string fromSubAccount, uint64 nonce` |
| `tokenDelegate` | `HyperliquidTransaction:TokenDelegate` | `string hyperliquidChain, address validator, uint64 wei, bool isUndelegate, uint64 nonce` |
| `userDexAbstraction` | `HyperliquidTransaction:UserDexAbstraction` | `string hyperliquidChain, address user, bool enabled, uint64 nonce` |
| `userSetAbstraction` | `HyperliquidTransaction:UserSetAbstraction` | `string hyperliquidChain, address user, string abstraction, uint64 nonce` |
| `convertToMultiSigUser` | `HyperliquidTransaction:ConvertToMultiSigUser` | `string hyperliquidChain, string signers, uint64 nonce` |
| (multi-sig envelope) | `HyperliquidTransaction:SendMultiSig` | `string hyperliquidChain, bytes32 multiSigActionHash, uint64 nonce` |

All from [PY] `signing.py`; the first, second, fourth–seventh are independently present in [RS] `actions.rs`.
Note `destination` is typed `string` (so its exact casing is signed) while `agentAddress`/`builder`
are typed `address` (casing irrelevant to the signature).

The time field inside the action (`nonce` or `time`) "must match nonce in outer request body" [DOCS].

---

## 6. Mainnet vs testnet: which one does a client use against a custom base URL?

**This is the single most important compatibility fact for Shadowbook.**

| Client | Decision | Result when pointed at Shadowbook |
| --- | --- | --- |
| [PY] every `Exchange` method | `is_mainnet = (self.base_url == MAINNET_API_URL)` where `MAINNET_API_URL = "https://api.hyperliquid.xyz"`; exact string equality | Any other base URL → **testnet**: L1 `source = "b"`, user-signed `hyperliquidChain = "Testnet"` |
| [RS] `HttpClient::is_mainnet` | `self.base_url == BaseUrl::Mainnet.get_url()` | Same rule. But `ExchangeClient::new` only accepts the `BaseUrl` enum `{Localhost, Testnet, Mainnet}`; `Localhost` is `http://localhost:3001`. An unmodified Rust SDK can therefore only reach Shadowbook at **`http://localhost:3001`** and will sign as **testnet**. |
| Clients that take an explicit testnet flag (third-party SDKs) | user's choice | either |
| A user who reaches Shadowbook through a hosts/DNS override or a reverse proxy while keeping `https://api.hyperliquid.xyz` as the base URL | — | **mainnet**: `source = "a"`, `"Mainnet"` |

So "a bot changes only its base URL" means the official Python SDK silently switches to **testnet
signing**. Shadowbook must accept both:

- **L1 actions:** the source is not transmitted. Recover the signer twice, once with `source = "a"`
  and once with `source = "b"`, giving two candidate addresses, and take the one that resolves to a
  known account or agent (section 7). If neither is known, pick deterministically (recommend: the
  source configured as default, `"b"` for an unmodified-SDK-friendly default) for the error message
  or auto-provisioning.
- **User-signed actions:** `hyperliquidChain` is in the action. Use the value as sent; accept both
  `"Mainnet"` and `"Testnet"`. (The real mainnet server rejects `"Testnet"`; the exact error is UNVERIFIED.)

Two more [RS] details that affect what "works out of the box":

- `market_open` / `market_close` in [RS] re-match the base URL against the two real URLs and return
  `Error::GenericRequest("Invalid base URL")` for anything else, **including `Localhost`**. Rust SDK
  market orders cannot work against Shadowbook without patching the SDK; limit orders do.
- [RS] default port expectation is `3001` over plain HTTP. Serving on `localhost:3001` makes the
  Rust SDK work with `BaseUrl::Localhost` and matches [PY] `constants.LOCAL_API_URL`.

---

## 7. Recovering the signer and resolving the account

### 7.1 Recovery

1. Rebuild the digest (4.3 or 5) from the *request contents*, not from anything the client claims.
2. `ecrecover(digest, v - 27, r, s)` → 64-byte public key → `address = keccak256(pubkey)[12..]`.
3. Compare case-insensitively (the API uses lowercase addresses in responses).

There is no explicit "bad signature" outcome. Any mistake in the payload yields *some other*
address; the real server then fails the account lookup. From the docs' signing page [DOCS]:

> An incorrect signature results in recovering a different signer based on the signature and
> payload and results in one of the following errors:
> `"L1 error: User or API Wallet 0x0123... does not exist."`
> `Must deposit before performing actions. User: 0x123...`
> where the returned address does not match the public address of the wallet you are signing with.
> The returned address also changes for different inputs.

Shadowbook should reproduce that behaviour (the recovered address in the message is the most useful
debugging signal a client gets), but see the provisioning question in section 15.

### 7.2 Signer → account

[DOCS] "Nonces and API wallets", "Exchange endpoint → Subaccounts and vaults":

| Recovered signer is… | `vaultAddress` | Acts on |
| --- | --- | --- |
| a master account | absent/null | that account |
| an approved agent (API wallet) of master `M` | absent/null | `M` |
| master `M`, or an agent of `M` | sub-account of `M` | the sub-account |
| vault leader `L`, or an agent of `L` | vault led by `L` | the vault |
| unknown address | any | error (7.1) |

- "Subaccounts and vaults do not have private keys. To perform actions on behalf of a subaccount or
  vault signing should be done by the master account and the vaultAddress field should be set to the
  address of the subaccount or vault." [DOCS]
- "API wallets are only used to sign. To query the account data associated with a master or
  sub-account, you must pass in the actual address of that account. A common pitfall is to use the
  agent wallet which leads to an empty result." [DOCS] — i.e. `/info` for an agent address returns
  the empty state of an unfunded account, not an error.
- Agents "do not have permission to transfer or withdraw funds" ([PY] `examples/basic_agent.py`).
  User-signed actions (section 5) must be signed by the master key; the docs state this explicitly
  for `approveBuilderFee` ("must be signed by the user's main wallet, not an agent/API wallet").
  The exact rejection when an agent signs one is UNVERIFIED.

### 7.3 Agent (API wallet) lifecycle

`approveAgent` (shape in 11.10). Rules, all [DOCS] unless tagged:

- "An account can have 1 unnamed approved wallet and up to 3 named ones. And additional 2 named
  agents are allowed per subaccount." (Sub-accounts page: "The number of API wallets available
  starts at 3 for all master accounts and increases by 2 per sub-account.")
- Approving a new **unnamed** agent deregisters the existing unnamed one. Approving a **named**
  agent deregisters an existing agent with the same name.
- Expiry: "A custom expiration can be set by appending `valid_until {timestamp}` after the name.
  The expiration can be at most 180 days in the future." i.e. it is encoded inside `agentName`,
  e.g. `"mybot valid_until 1800000000000"` ([VEC] `approve_agent_named_valid_until`). Timestamp unit
  is presumably milliseconds (all other API timestamps are) — UNVERIFIED. The default lifetime of an
  agent without `valid_until` is UNVERIFIED.
- Pruning: an agent and its nonce set may be pruned when (1) it is deregistered, (2) it expires,
  (3) "the account that registered the agent no longer has funds". After pruning "previously signed
  actions can be replayed", hence the advice never to reuse agent addresses.
- A master may not be an agent of itself and "You should not create an agent using an agent" [PY].
  What happens if an address is already a funded user and is then approved as an agent is UNVERIFIED.
- Lookup: `POST /info {"type":"extraAgents","user":"0x…"}` returned `[]` for an account with no
  named agents [LIVE]. The populated shape belongs to the info spec (recalled:
  `[{"name": …, "address": …, "validUntil": …}]`, UNVERIFIED here).

`agentName` on the wire has three spellings that must verify identically (the signed struct always
contains a string, `""` when unnamed):

| Client | Posted JSON | Signed `agentName` |
| --- | --- | --- |
| [PY] `approve_agent(name="x")` | `"agentName": "x"` | `"x"` |
| [PY] `approve_agent()` | **key deleted after signing** | `""` |
| [RS] `approve_agent` | `"agentName": null` | `""` |

---

## 8. Nonces

[DOCS] "Nonces and API wallets":

- "the 100 highest nonces are stored per address. Every new transaction must have nonce larger than
  the smallest nonce in this set and also never have been used before."
- "Nonces are tracked per signer, which is the user address if signed with private key of the
  address, or the agent address if signed with an API wallet." A single agent signing for a master,
  a sub-account and a vault shares one nonce set across all three.
- "Nonces must be within `(T - 2 days, T + 1 day)`, where `T` is the unix millisecond timestamp on
  the block of the transaction."
- Nonces need not be increasing; only unique, above the set minimum and inside the window.

Client behaviour: [PY] uses `int(time.time() * 1000)` per call (two calls in the same millisecond
collide); [RS] `next_nonce()` is an atomic counter seeded with now-ms that fast-forwards if it falls
more than 300 s behind.

Server algorithm for Shadowbook:

```
reject if nonce <= T - 2d or nonce >= T + 1d
set = nonces[signer]                // at most 100 entries
reject if nonce in set
reject if len(set) == 100 and nonce < min(set)
insert nonce; if len(set) > 100: drop min(set)
```

The error strings for the three rejections are **UNVERIFIED** (never observed, not in the docs).
Shape is certainly `{"status":"err","response":"<string>"}`.

The `noop` action exists purely to burn a nonce ("causes the nonce to be marked as used. This can be
a more effective way to cancel in-flight orders than the cancel action") [DOCS].

## 9. `expiresAfter`

- Optional ms timestamp "after which the action will be rejected" [DOCS]. Part of the L1 hash (4.1).
- "actions consume 5x the usual address-based rate limit when canceled due to a stale `expiresAfter`" [DOCS].
- Not supported on user-signed actions.
- The rejection string is UNVERIFIED.

---

## 10. Number formatting on the wire (`float_to_wire`)

Prices (`p`, `triggerPx`) and sizes (`s`) are JSON **strings**. Because the string is hashed, the
client's formatting is canonical: the server must hash exactly the string it received and must
**not** re-normalise it.

[PY] `float_to_wire(x)`:

```python
rounded = f"{x:.8f}"
if abs(float(rounded) - x) >= 1e-12: raise ValueError("float_to_wire causes rounding", x)
if rounded == "-0": rounded = "0"
normalized = Decimal(rounded).normalize()
return f"{normalized:f}"
```

[RS] `float_to_string_for_hashing(x)`: `format!("{:.8}", x)`, strip trailing `0`s, strip a trailing
`.`, map `"-0"` → `"0"`.

Resulting canonical form: at most 8 decimals, no trailing zeros, no trailing `.`, no exponent, no
leading `+`. Examples [VEC] `float_to_wire.json`: `100.0 → "100"`, `62083.0 → "62083"`,
`0.0147 → "0.0147"`, `1.231e-05 → "0.00001231"`, `1e-08 → "0.00000001"`, `0.1+0.2 → "0.3"`,
`87654321.12345678 → "87654321.12345678"`.

Differences and traps:

- Python `float_to_wire(-0.0)` returns **`"-0"`** [VEC] — the `rounded == "-0"` guard is dead code
  because `rounded` is `"-0.00000000"`. Rust returns `"0"`. Shadowbook's parser must accept `"-0"`.
- Python raises on inputs that need more than 8 decimals (`0.123456789`); Rust silently rounds.
- "Issues with trailing zeroes on numbers" is a documented source of signature mismatch [DOCS]: the
  real server evidently re-serialises the parsed decimal canonically, so a hand-rolled client sending
  `"100.0"` gets a wrong-signer error on Hyperliquid. Whether Shadowbook should replicate that
  strictness (hash the canonical form) or be lenient (hash the received string) is a design choice;
  replicating it is the higher-fidelity option and still accepts every official SDK. UNVERIFIED which
  exact canonicaliser the server uses for edge cases such as `"-0"`, `".5"`, `"1e3"`.
- Other numeric strings are **not** normalised by the SDK: `usdClassTransfer.amount`, `usdSend.amount`
  use Python `str(float)` → `"100.0"`, `"1e-05"`. `maxFeeRate` is a percent string, e.g. `"0.001%"`.
- Integers: `ntli` = USD × 1e6 as an integer ([PY] `float_to_usd_int`; raises if the float is not
  within 1e-3 of an integer after scaling); `usd` in `subAccountTransfer`/`vaultTransfer` is the same
  unit; `builder.f` is tenths of a basis point; `leverage` is an integer.

Client-side price rounding for market orders, [PY] `_slippage_price`: `px *= (1 ± slippage)`
(default 5%), then `round(float(f"{px:.5g}"), (6 if perp else 8) - szDecimals)`. This is where the
"5 significant figures and 6 − szDecimals decimals" rule of `trading-rules.md` is applied client-side.

---

## 11. Actions

Canonical msgpack key order is the order shown. "Optional" means *omitted when unused*.
Every L1 action here has a signed vector in `fixtures/signing/l1_actions.json`; user-signed ones in
`user_signed_actions.json`.

Asset ids [DOCS] "Asset IDs": perp = index in `meta.universe`; spot = `10000 + spotMeta.universe[i].index`;
builder-deployed perp = `100000 + perp_dex_index * 10000 + index_in_meta` (first HIP-3 dex starts at `110000`);
outcomes = `100000000 + 10 * outcome + side`.

### 11.1 `order`

```json
{
  "type": "order",
  "orders": [
    { "a": 0, "b": true, "p": "50000", "s": "0.001", "r": false,
      "t": { "limit": { "tif": "Gtc" } },
      "c": "0x1234567890abcdef1234567890abcdef" }
  ],
  "grouping": "na",
  "builder": { "b": "0x8c967e73e7b15087c42a10d344cff4c96d877f1d", "f": 10 }
}
```

| Key | Meaning | Type | Notes |
| --- | --- | --- | --- |
| `a` | asset | number | |
| `b` | isBuy | boolean | |
| `p` | limit price | string | section 10 |
| `s` | size | string | base units; `"0"` is used for position TP/SL meaning "whole position" (UNVERIFIED semantics; the wire form is from [VEC] `order_position_tpsl`) |
| `r` | reduceOnly | boolean | always present |
| `t` | type | object | exactly one of the two forms below |
| `c` | cloid | string, optional | `0x` + 32 hex digits (128-bit) [DOCS]; [PY] `Cloid` enforces prefix and length; [RS] sends a UUID as 32 lowercase hex digits |

Order key order within an order: `a, b, p, s, r, t, c` [PY] `order_request_to_order_wire`, [RS] `OrderRequest`.

`t` forms:

```json
{ "limit":   { "tif": "Alo" | "Ioc" | "Gtc" } }
{ "trigger": { "isMarket": true, "triggerPx": "45000", "tpsl": "tp" | "sl" } }
```

Trigger key order is **`isMarket, triggerPx, tpsl`** ([PY] `order_type_to_wire`; [RS] `Trigger` struct).
The docs table lists them in the same order.

Action-level keys, in order: `type, orders, grouping, builder`.

- `grouping`: `"na"` | `"normalTpsl"` | `"positionTpsl"` [DOCS]. [PY] additionally types a
  priority-grouping object `{"p": int}` (`PriorityGrouping`, see `examples/priority_fees.py`);
  out of scope for v1.
- `builder` (optional): `{"b": address, "f": number}`; `f` in tenths of a basis point
  ("if f is 10, 1bp of the order notional will be charged") [DOCS]. [PY] lowercases `b` before
  signing. The docs add an optional third key `"s"`: a list of up to 5 sub-builders
  `[{"b": address, "s": share}]`, share in units of 0.001%, summing to at most 100%. Not emitted by
  either SDK; its position in the hash order (`b, f, s`) is inferred from the docs' listing — UNVERIFIED.

### 11.2 `cancel`

```json
{ "type": "cancel", "cancels": [ { "a": 0, "o": 612015280901 } ] }
```

Keys `a` (asset), `o` (oid, number). Optional action-level `"f": true` ("fast") after `cancels`;
"Orders with `f: true` are rejected if they refer to trigger orders. Currently `fast` has no other
effect"; must be omitted when false [DOCS].

### 11.3 `cancelByCloid`

```json
{ "type": "cancelByCloid", "cancels": [ { "asset": 0, "cloid": "0x1234567890abcdef1234567890abcdef" } ] }
```

Note the **long** key names `asset`/`cloid` here, unlike `a`/`o` in `cancel`. Optional `"f": true` as above.

### 11.4 `modify`

```json
{ "type": "modify", "oid": 612015280901, "order": { "a": 0, "b": true, "p": "50100", "s": "0.002", "r": false, "t": { "limit": { "tif": "Gtc" } } } }
```

`oid` is a number **or** a cloid string [DOCS]. Optional `"a": true` (`always_place`) after `order`.
Neither official SDK emits `modify` ([PY] `modify_order` sends a one-element `batchModify`), so the
hash key order `type, oid, order` is taken from the docs' listing — **UNVERIFIED**.

### 11.5 `batchModify`

```json
{ "type": "batchModify", "modifies": [ { "oid": 612015280901, "order": { "a": 0, "b": true, "p": "50100", "s": "0.002", "r": false, "t": { "limit": { "tif": "Gtc" } } } } ] }
```

Each element key order: `oid, order` [PY][RS]. `oid` number or cloid string ([PY] passes
`Cloid.to_raw()`; [RS] only supports numeric oids).

`always_place` [DOCS]: "When `always_place = true` will place the new order regardless of whether
the cancel succeeded. When `always_place = false` the new order must be a non-trigger order, and
must have TIF = ALO or a non-executable order with TIF = GTC. In the latter case, TIF of the new
order is overridden to ALO." Must be omitted when false. A modify is a cancel-and-replace: the
response reports a **new oid** (see 12.3) — the "new oid" part is inferred from the response type
being the order response; UNVERIFIED against a live modify.

### 11.6 `scheduleCancel`

```json
{ "type": "scheduleCancel", "time": 1795215450760 }
{ "type": "scheduleCancel" }
```

"Not including time will remove the scheduled cancel operation. The time must be at least 5 seconds
after the current time. Once the time comes, all open orders will be canceled and a trigger count
will be incremented. The max number of triggers per day is 10. This trigger count is reset at 00:00
UTC." [DOCS]

Refusals (whole-request `err`):

| Case | String | Source |
| --- | --- | --- |
| Account traded less than $1,000,000 (set **or** clear) | `Cannot set scheduled cancel time until enough volume traded. Required: $1000000. Traded: $373.47205.` | mainnet reply quoted in ccxt `hyperliquid.ts`; nktkas SDK testnet test asserts the prefix for both forms |
| `time` under 5 s ahead | `Scheduled cancel time too early, must be at least 5 seconds from now.` | node error table [NODE] |
| A `time` after 10 triggers this UTC day | `Too many scheduled cancels triggered for the day. Limit is 10.` | [NODE]; that it is checked when a time is set is Shadowbook's reading |

[NODE] is the node's error-message table as reconstructed from the release #115 binary in
github.com/lalalune/hyperliquid-source (`src/action-wire/src/error_display/messages.rs`, read
2026-12-16). The volume gate is off by default (`schedule_cancel_volume_requirement`,
`configuration.md`) because a fresh paper account has no volume.

### 11.7 `updateLeverage`

```json
{ "type": "updateLeverage", "asset": 0, "isCross": true, "leverage": 20 }
```

Key order `type, asset, isCross, leverage` [PY][RS]. `leverage` is an integer.

Refusals (whole-request `err`, texts from the node's error table [NODE], 11.6):

| Case | String |
| --- | --- |
| `leverage` 0 or above `maxLeverage` | `Invalid leverage value` (no period) |
| `isCross: true` on an isolated-only asset | `Cross margin is not allowed for this asset.` |
| Switching cross/isolated with an open position | `Cannot switch leverage type with open position.` |
| Open position in a margin tier whose max leverage is below `leverage` | `Max leverage at current position size is {n}x. To increase leverage, reduce position size.` |
| Lower cross leverage the account's margin cannot carry | `Cross position does not have sufficient margin available to decrease leverage. To decrease leverage, deposit more collateral.` |
| Lower isolated leverage the position's margin cannot carry | `Isolated position does not have sufficient margin available to decrease leverage. To decrease leverage, add margin to the position.` |

### 11.8 `updateIsolatedMargin`

```json
{ "type": "updateIsolatedMargin", "asset": 0, "isBuy": true, "ntli": 1500000 }
```

`ntli`: signed integer, USD × 1e6; negative removes margin. `isBuy`: "this parameter won't have any
effect until hedge mode is introduced" [DOCS]; [PY] always sends `true`. Alternate action named in
the docs: `{"type":"topUpIsolatedOnlyMargin","asset":…,"leverage":…}` (targets a leverage instead of
a USD amount). The nktkas SDK's testnet test sends `"leverage": "0.5"` (a string, below 1) on the
strict-isolated ANIME and gets `ok`; Shadowbook takes any leverage above 0 up to `maxLeverage`.

Refusals [NODE]:

| Case | String |
| --- | --- |
| `ntli: 0` | `Update to isolated margin cannot be zero.` |
| No position in the asset | `Cannot update margin for empty position.` |
| The position is cross | `Position does not use isolated margin.` |
| Adding more than the cross account can transfer | `Account does not have sufficient margin available for increase.` |
| Removing below the transfer requirement (trading-rules 10.1) | `Position does not have sufficient margin for reduction.` |
| Removing from a strict-isolated position | `Cannot remove isolated margin for this asset. To remove margin, reduce the position.` |
| `topUpIsolatedOnlyMargin` on an asset that is not strict isolated | `Asset not strict isolated` |

### 11.9 `usdClassTransfer` (user-signed)

```json
{ "type": "usdClassTransfer", "amount": "100.0", "toPerp": true, "nonce": 1795215440760,
  "signatureChainId": "0x66eee", "hyperliquidChain": "Testnet" }
```

- Moves USDC between the spot and perp balances; `toPerp: true` = spot → perp [DOCS].
- For a sub-account the address is appended **inside `amount`**: `"25.5 subaccount:0x1719…75ea"`,
  and the envelope `vaultAddress` is `null` [PY]. The signed `amount` string includes the suffix.
- `action.nonce` must equal the envelope `nonce` [DOCS].
- [RS] does **not** use this action: `class_transfer` sends the legacy **L1** action
  `{"type":"spotUser","classTransfer":{"usdc": <u64, USD×1e6>, "toPerp": bool}}`. Whether the
  current server still accepts `spotUser` is UNVERIFIED; Shadowbook should accept it for Rust SDK users.

### 11.10 `approveAgent` (user-signed)

```json
{ "type": "approveAgent", "agentAddress": "0xcD49bbAc6E85fdEB167EB7cA41A945d2b8758F6F",
  "agentName": "shadowbook", "nonce": 1795215440760,
  "signatureChainId": "0x66eee", "hyperliquidChain": "Testnet" }
```

`agentAddress` is sent **checksummed** by [PY] (it is typed `address`, so casing does not matter for
the signature). `agentName` spellings: see 7.3. Rules: 7.3.

Refusals [NODE] (13.3): a name over 16 characters answers
`Extra agent name must be between 1 and 16 characters long.`; the signer's own address answers
`Cannot use existing user address as agent`. Shadowbook does not refuse other addresses that hold a
paper account, since it opens accounts for unknown signers more readily than mainnet does.

### 11.11 `approveBuilderFee` (user-signed)

```json
{ "maxFeeRate": "0.001%", "builder": "0x8c967e73e7b15087c42a10d344cff4c96d877f1d",
  "nonce": 1795215440760, "type": "approveBuilderFee",
  "signatureChainId": "0x66eee", "hyperliquidChain": "Testnet" }
```

`maxFeeRate` is a **percent string with a `%` sign** [DOCS]. Constraints (trading-rules.md section 7):
the builder needs ≥ 100 USDC perps account value, max 10 active approvals per user, perps cap 0.1%,
spot cap 1%. `/info {"type":"maxBuilderFee","user","builder"}` returns a bare JSON number in tenths
of a basis point — `0` when not approved [LIVE].

Shadowbook enforces (texts [NODE], 13.3): a `maxFeeRate` above 1% answers
`Builder fee is too high.`; an eleventh active approval answers
`Too many builders approved. Remove a builder by calling approve with max fee of 0.`, and a max
fee of `0%` removes one. An order whose `f` is above the venue cap (100 on perps, 1000 on spot)
is rejected per order with `Builder fee is too high.` (it was `Builder fee has not been
approved.`). The builder's 100 USDC is not checked: builders are mainnet addresses with no paper
account.

### 11.12 Other actions (shape only; not required for v1)

| `type` | Scheme | Shape | Source |
| --- | --- | --- | --- |
| `noop` | L1 | `{"type":"noop"}` | [DOCS][PY] |
| `twapOrder` | L1 | `{"type":"twapOrder","twap":{"a":N,"b":B,"s":"…","r":B,"m":minutes,"t":randomize}}` | [DOCS] |
| `twapCancel` | L1 | `{"type":"twapCancel","a":asset,"t":twapId}` | [DOCS] |
| `trailingStop` | L1 | `{"type":"trailingStop","asset":N,"isBuy":B,"sz":"…","reduceOnly":B,"retracement":{"pct":"1.234%"}\|{"px":"…"},"activationPx":"…"\|null}` | [DOCS] |
| `reserveRequestWeight` | L1 | `{"type":"reserveRequestWeight","weight":N}` plus optional `"destination"` (skipped in hashing when unset); implemented, `trading-rules.md` 13.2 | [DOCS] |
| `setReferrer` | L1 | `{"type":"setReferrer","code":"…"}` | [PY][RS] |
| `createSubAccount` | L1 | `{"type":"createSubAccount","name":"…"}` | [PY] |
| `subAccountTransfer` | L1 | `{"type":"subAccountTransfer","subAccountUser":"0x…","isDeposit":B,"usd":N}` | [PY] |
| `subAccountSpotTransfer` | L1 | `{"type":"subAccountSpotTransfer","subAccountUser","isDeposit","token","amount":"…"}` | [PY] |
| `subAccountModify` | L1 | `{"type":"subAccountModify","subAccountUser":"0x…","name":"…"}` | [TS] only |
| `vaultTransfer` | L1 | `{"type":"vaultTransfer","vaultAddress":"0x…","isDeposit":B,"usd":N}` | [PY][RS] |
| `claimRewards` | L1 | `{"type":"claimRewards"}` (answers `No rewards to claim` on paper) | [DOCS][RS] |
| `evmUserModify` | L1 | `{"type":"evmUserModify","usingBigBlocks":B}` | [PY][RS] |
| `usdSend` | user | `{"destination","amount","time","type":"usdSend", …chain fields}` | [PY] |
| `spotSend` | user | `{"destination","amount","token","time","type":"spotSend", …}` | [PY] |
| `withdraw3` | user | `{"destination","amount","time","type":"withdraw3", …}` | [PY] |
| `sendAsset` | user | see type table in section 5 | [PY] |
| `multiSig` | mixed | envelope around an inner action | [PY] |
| `agentSetAbstraction` | L1 | `{"type":"agentSetAbstraction","abstraction":"i"\|"u"\|"p"}`: disabled, unified account, portfolio margin, set by an agent for its master | [TS] |
| `agentSendAsset` | L1 | `{"type":"agentSendAsset","destination","sourceDex","destinationDex","token","amount","fromSubAccount"?,"nonce"}`, the agent-signed `sendAsset` | [TS] |
| `setDisplayName` | L1 | `{"type":"setDisplayName","displayName":"…"}` (at most 20 characters) | [TS] |
| `registerReferrer` | L1 | `{"type":"registerReferrer","code":"…"}` (1 to 20 characters) | [TS] |

In Shadowbook, `agentSetAbstraction` and `agentSendAsset` act for the signing agent's master, as
`userSetAbstraction` and `sendAsset` act for their signer ("p" is refused, as portfolio margin is
for `userSetAbstraction`). `setDisplayName` is shown on `GET /shadowbook/leaderboard`.

Referrals (texts from the node's error table, 13.3; the $10,000 is the `required` every fresh
account's `referral` reply carries and the referrals docs' "$10,000 in volume"):

| Case | String |
| --- | --- |
| `registerReferrer` before the account traded $10,000 | `Cannot generate referral code until enough volume traded` |
| `registerReferrer` with a code over 20 characters (an empty code stays a 422) | `Referral code too long` |
| `registerReferrer` by an account that already has a code | `Referral code already registered for this user` |
| `registerReferrer` with another account's code | `Referral code already registered by another user` |
| `setReferrer` with the signer's own code | `Cannot self-refer` |
| `setReferrer` once a referrer is set | `Referrer already set` |
| `claimRewards` (paper accounts accrue no rewards) | `No rewards to claim` |
| `setDisplayName` over 20 characters | `User display name too long` |

A `setReferrer` code nobody registered on paper is accepted, since it may be a mainnet code (ccxt
sends `CCXT1` at start-up and ignores the answer). The `referral` reply carries the account's
`cumVlm`, `referredBy.referrer` = the code's owner when the code was registered on paper (else the
zero address), and `referrerState` `needToTrade` → `needToCreateCode` (after $10,000) → `ready`
with `code` and `nReferrals`, the three stages captured in `fixtures/info/referral*`.

Mainnet action types that Shadowbook does not model answer
`{"status":"err","response":"<what> is not supported by Shadowbook yet."}`, so a bot can log what
is missing; a type mainnet does not know stays a 422. They are:
- staking: `tokenDelegate`, `cDeposit`, `cWithdraw`, `linkStakingUser`, `stakingLinkDisableTradingUser`;
- `borrowLend` and `userPortfolioMargin`;
- dex abstraction: `userDexAbstraction`, `agentEnableDexAbstraction`;
- deployer and validator actions: `perpDeploy`, `spotDeploy`, `activateOutcomeDeployer`,
  `finalizeEvmContract`, `sendToEvmWithData`, `cSignerAction`, `cValidatorAction`,
  `validatorL1Stream`, `gossipPriorityBid`, `hip3LiquidatorTransfer`, `authorizeAqav2Role`.

**Multi-sig in Shadowbook** (`crates/sb-server/src/exchange/multisig.rs`):
- `convertToMultiSigUser` sets up to 10 authorized users, each an existing account, and a
  threshold from 1 to their number.
- Once converted, the account's own key and agents are refused. Every action goes through
  `multiSig`: the inner action is signed by authorized users, and the whole by an authorized user
  or its agent (the outer signer).
- Only the outer signer's nonce is checked.
- Signatures follow [PY] `sign_multi_sig_l1_action_payload` (L1 inner actions),
  `sign_multi_sig_user_signed_action_payload` (user-signed ones, with `payloadMultiSigUser` and
  `outerSigner` added after `hyperliquidChain`) and `sign_multi_sig_action` (the outer one).
- `convertToMultiSigUser` sent through `multiSig` changes the set. `signers: "null"` or an empty
  list makes the account a normal user again.
- `userToMultiSigSigners` answers `{"authorizedUsers":[…],"threshold":N}` or `null`. That is the
  shape testnet returned for a multi-sig user on 2026-12-16; its `userRole` stayed `user`.
- Error strings are Shadowbook's own.
- `tools/e2e_python_sdk.py` runs the flow with the unmodified SDK.

L1 actions that [PY] always signs with `vaultAddress = None` even when a vault is configured:
`setReferrer`, `createSubAccount`, `subAccountTransfer`, `subAccountSpotTransfer`, `vaultTransfer`,
all `spotDeploy`/`perpDeploy` — but the *envelope* still carries the configured `vaultAddress`
(`_post_action` only nulls it for `usdClassTransfer`/`sendAsset`). On the real server this mismatch
would recover a wrong signer; Shadowbook need not special-case it.

### 11.13 Sub-accounts (implemented by Shadowbook)

The official docs describe sub-accounts only in prose (Trading → Sub-accounts, the
`vaultAddress` field, Nonces and API wallets); the action shapes are [PY]'s and [TS]'s.

- **Create.** `{"type":"createSubAccount","name":"…"}`, L1, signed by the master with no vault
  [PY]. Success: `{"status":"ok","response":{"type":"createSubAccount","data":"0x<sub-account>"}}`
  ([TS] `CreateSubAccountResponse`; not in [DOCS] or [PY], whose example reads the address back
  from `/info subAccounts`). Name: 1 to 16 characters [TS]; Shadowbook also refuses a name the
  master already uses (wording its own).
- **Allowance.** "Up to 10 sub-accounts can be created after reaching $100,000 in volume. Every
  additional $100M in volume enables the ability to create 1 additional sub-account, up to a
  maximum of 80 sub-accounts." [DOCS]. Testnet refuses an account without the volume with a message
  starting `Cannot create sub-accounts until enough volume traded` [TS]. Shadowbook always applies
  the 10 / +1 per $100M / 80 allowance; the $100,000 requirement only with
  `sub_account_volume_requirement` (off by default, `configuration.md`), because a fresh paper
  account has no volume. A sub-account cannot create sub-accounts (Shadowbook's rule).
- **Address.** Hyperliquid's derivation is not public: no docs page, SDK, test or example states
  it. Shadowbook's own scheme: the last 20 bytes of
  `keccak256("shadowbook:subAccount" ‖ master (20 bytes) ‖ index (u64 big-endian))`, `index`
  counting the master's sub-accounts from 0. The same master gets the same addresses on every run.
- **USDC transfer.** `{"type":"subAccountTransfer","subAccountUser":"0x…","isDeposit":B,"usd":N}`,
  L1, signed by the master [PY]. `usd` is an integer of micro-USD: [PY]'s example sends
  `1_000_000` to "Transfer 1 USD to the subaccount". `isDeposit: true` moves master → sub-account
  ("isDeposit would be from the point of view of the master account", a Hyperliquid maintainer on
  `hyperliquid-python-sdk` issue 181). Moves cross USDC of the first perp dex, limited to what the
  source can withdraw. Answer `{"type":"default"}` (Shadowbook's choice; [TS] types it so).
- **Spot transfer.** `{"type":"subAccountSpotTransfer","subAccountUser","isDeposit","token":"NAME:0x…","amount":"…"}`
  [PY]; moves a spot balance, truncated to the token's precision like `sendAsset`.
- **Not your sub-account.** Testnet answers transfers with a message starting
  `Invalid sub-account transfer from` [TS]; Shadowbook sends
  `Invalid sub-account transfer from <source> to <destination>` (the tail is its own).
- **Rename.** `subAccountModify` [TS only]. A sub-account the signer does not own: testnet's message
  starts `Sub-account 0x… is not registered to` [TS]; Shadowbook sends the node table's
  `Sub-account <sub> is not registered to <signer>.` (13.3).
- **Class transfer inside a sub-account.** `usdClassTransfer` with `amount` `"<x> subaccount:0x…"`
  (11.9) moves USDC between the sub-account's own spot and perp balances.
- **Acting for a sub-account.** Any L1 action signed by the master or one of its agents with
  `vaultAddress` = the sub-account acts on the sub-account (7.2): orders, cancels, leverage, TWAPs
  and so on. "A master account can approve API wallets to sign on behalf of the master account or
  any of the sub-accounts." [DOCS]. Nonces stay per signer (section 8). Any other signer gets
  `Vault not registered: 0x…` (wording UNVERIFIED, 13.2). A user-signed action does not sign
  `vaultAddress`, but when the envelope carries one the action would act for the sub-account or
  vault, which cannot sign: `{"status":"err","response":"Vault may not perform this action."}`
  (mainnet `usdClassTransfer` for a sub-account, ccxt issue 27010; testnet `approveBuilderFee` for
  a vault, nautilus_trader issue 3762). The Python SDK leaves `vaultAddress` out of
  `usdClassTransfer` and `sendAsset` for this reason. A `vaultAddress` that is not one of the
  signer's sub-accounts or vaults gets `Vault not registered` first.
- **Not modelled.** Fee tiers shared with the master ("Sub-account volume counts toward the master
  account" [DOCS]: each paper sub-account has its own volume and tier); the extra API wallets per
  sub-account; `sendAsset` with `fromSubAccount`.

### 11.14 Vaults (implemented by Shadowbook)

Paper vaults: a leader opens one, trades it through `vaultAddress`, and anyone deposits USDC for a
share of its equity. Rules from the vault docs ([DOCS] hypercore/vaults, its depositor and leader
pages, read 2026-12-16); action shapes from [PY] and [TS].

- **Create.** `{"type":"createVault","name","description","initialUsd":N,"nonce":N}`, L1 [TS]
  (name 3 to 50 characters, description 10 to 250, `initialUsd` micro-USD and at least 100 USD).
  Success `{"type":"createVault","data":"0x<vault>"}` [TS]. Beyond the balance:
  `Insufficient balance to create vault` (testnet, asserted by [TS]'s test). Mainnet also charges "a
  10k USDC gas fee" [DOCS]; Shadowbook charges it only with `vault_create_fee` (off by default).
- **Address.** Not public. Shadowbook's scheme: the last 20 bytes of
  `keccak256("shadowbook:vault" ‖ leader (20 bytes) ‖ nonce (u64 big-endian))`, with the nonce from
  the signed action.
- **Deposit and withdraw.** `vaultTransfer {vaultAddress, isDeposit, usd}`, L1. `usd` is micro-USD:
  [PY]'s example sends `5_000_000` to "Transfer 5 usd to the HLP Vault". A deposit mints shares at
  the vault's current equity (its account value on the first perp dex). A deposit can be withdrawn
  1 day after the holder's latest one ("User vaults have a lock-up period of 1 day" [DOCS]); the
  leader is not locked.
- **Full withdrawal.** `isDeposit: false` with `usd: 0` takes everything the holder has, after the
  profit share ("`usd: 0` as a full-withdrawal sentinel", matching the official UI, per
  `nktkas/hyperliquid` issue 209). More than the holder's equity is refused with mainnet's
  `Insufficient vault equity for withdrawal` (quoted from the L1 in the same issue).
- **Profit share.** "Vault leaders receive a 10% profit share" [DOCS]; live user vaults report
  `leaderCommission` 0.1. On a withdrawal Shadowbook pays the holder exactly `usd` and takes 10% of
  the profit part of the value withdrawn on top of it, from the holder's shares; it stays in the
  vault as the leader's shares. ([DOCS]'s worked example withdraws 200 and receives 190; whether
  mainnet treats `usd` as gross or net is not documented.)
- **Leader floor.** "You must maintain ≥5% of the vault at all times" [DOCS]: a leader withdrawal
  that would leave less is refused.
- **Free margin.** Mainnet closes positions to free margin for a withdrawal [DOCS]. Shadowbook
  first cancels the vault's open orders with status `vaultWithdrawalCanceled` ("Vaults only.
  Canceled due to a user's withdrawal from vault", info-endpoint docs; also a `nonUserCancel`),
  then refuses a withdrawal still larger than the vault's transferable USDC: the leader must
  reduce positions. `alwaysCloseOnWithdraw` is stored and reported only.
- **Settings and payouts.** `vaultModify {vaultAddress, allowDeposits, alwaysCloseOnWithdraw}`
  (`null` keeps a setting) and `vaultDistribute {vaultAddress, usd}` [TS], leader only (`Only leader
  can perform this vault action.`: [TS]'s test asserts the text, the node table adds the period). A distribution pays every holder in
  proportion to their shares, with no profit share.
- **Trading.** The leader or its agents act on the vault with `vaultAddress` (7.2), like a
  sub-account. Vaults "cannot trade spot or HIP-3 perps" [DOCS]: such orders are rejected with
  `Vaults can only trade validator-operated perps.` (Shadowbook's wording).
- **Reads.** `vaultDetails`, `userVaultEquities`, `leadingVaults` and `userRole` (`info.md`, 8).
  A real vault's `vaultDetails` is proxied to mainnet; depositing into a real vault (HLP) on paper is
  refused as `Vault not registered`.
- **Addresses in the signed action.** The node lowercases embedded addresses before hashing: on
  testnet a `vaultTransfer` or `subAccountTransfer` signed over a checksummed address recovers to
  an unrelated signer (`hyperliquid-python-sdk` issue 339). Shadowbook hashes `vaultAddress` and
  `subAccountUser` lowercase too, so such a request does not act for its signer on paper either
  (mainnet answers `User or API Wallet 0x… does not exist`; Shadowbook opens the recovered
  address as a new paper account, as for any first signed action).
- **Error wording.** The vault and sub-account refusals use the node's texts where its table has
  one (13.3); `Vaults can only trade validator-operated perps.` and the free-margin refusal remain
  Shadowbook's own.
- **Deposit minimum.** A `vaultTransfer` deposit under $5 is refused with
  `Vault deposits must be at least $5.`: the node's text states the rule; the docs do not.

---

## 12. Responses

Top-level discriminator is `"status"`: `"ok"` or `"err"`. [RS] models exactly this:

```rust
#[serde(tag = "status", content = "response")]
enum ExchangeResponseStatus { Ok(ExchangeResponse), Err(String) }
struct ExchangeResponse { r#type: String, data: Option<ExchangeDataStatuses> }
struct ExchangeDataStatuses { statuses: Vec<ExchangeDataStatus> }
enum ExchangeDataStatus {   // camelCase, externally tagged
    Success, WaitingForFill, WaitingForTrigger,
    Error(String), Resting(RestingOrder{oid}), Filled(FilledOrder{totalSz, avgPx, oid}),
}
```

Any response Shadowbook emits for order/cancel/modify **must deserialize into this enum** or the
Rust SDK returns `Error::JsonParse`. In particular a status must be one of: the bare strings
`"success"`, `"waitingForFill"`, `"waitingForTrigger"`, or a single-key object
`{"error": String}`, `{"resting": {...}}`, `{"filled": {...}}`. serde ignores unknown struct
fields, so extra keys inside `resting`/`filled` are tolerated, but unknown *variants* are not.

### 12.1 Whole-request error

```json
{ "status": "err", "response": "<human readable string>" }
```

HTTP 200. `response` is a **string**, not an object. Used for everything that prevents the action
from executing at all: unknown signer, nonce problems, expired `expiresAfter`, address rate limit,
and payload "pre-validation" failures (12.5).

### 12.2 `order`

Resting [DOCS]:

```json
{"status":"ok","response":{"type":"order","data":{"statuses":[{"resting":{"oid":77738308}}]}}}
```

Filled (fully or partially filled immediately) [DOCS]:

```json
{"status":"ok","response":{"type":"order","data":{"statuses":[{"filled":{"totalSz":"0.02","avgPx":"1891.4","oid":77747314}}]}}}
```

Per-order rejection [DOCS]:

```json
{"status":"ok","response":{"type":"order","data":{"statuses":[{"error":"Order must have minimum value of $10."}]}}}
```

- `statuses` has **one entry per order, in request order** ("a vector with same length as the
  batched request" [DOCS]). A batch can mix `resting`, `filled` and `error`.
- `oid`: JSON number. `totalSz`, `avgPx`: JSON strings. Key order inside `filled` as shown.
- Rejected orders carry **no oid** in the response, but they do get one: rejected orders appear in
  `historicalOrders` with an `oid` and a `…Rejected` status [LIVE] (e.g. `iocCancelRejected`).
- A GTC order that partially fills and rests the remainder returns `filled` with the partial
  `totalSz`; UNVERIFIED (inferred from there being no combined variant).
- When the order had a cloid the status object also carries it,
  `{"resting":{"oid":…,"cloid":"0x…"}}` — **UNVERIFIED** (recalled; not in docs; harmless to both SDKs).
- `"waitingForFill"` / `"waitingForTrigger"` (bare strings) are returned for the child legs of a
  `normalTpsl` bracket and for trigger orders that are accepted but not on the book. They exist in
  [RS]; which exact case yields which string is UNVERIFIED. Recollection: a plain accepted trigger
  order returns `{"resting":{"oid":…}}`, and bracket children whose parent has not filled return
  `"waitingForFill"`.

### 12.3 `cancel` / `cancelByCloid`

```json
{"status":"ok","response":{"type":"cancel","data":{"statuses":["success"]}}}
{"status":"ok","response":{"type":"cancel","data":{"statuses":[{"error":"Order was never placed, already canceled, or filled."}]}}}
```

One entry per cancel, in order. `"success"` is a bare string. The response `type` for
`cancelByCloid` is not shown in the docs (the tab bodies are empty); assumed `"cancel"` — UNVERIFIED.

`modify` / `batchModify`: docs show no body. Expected: the order response shape (`"type":"order"`
with `resting`/`filled`/`error` statuses) for `batchModify`, and `{"type":"default"}` for a
successful single `modify` — both UNVERIFIED. [RS] parses either.

### 12.4 Everything else

```json
{"status":"ok","response":{"type":"default"}}
```

Documented for `updateLeverage`, `updateIsolatedMargin`, `usdSend`, `usdClassTransfer`,
`approveAgent`, `approveBuilderFee`, `reserveRequestWeight`, `noop`, `claimRewards` [DOCS]. No
`data` key. `scheduleCancel` has no documented response; assumed `default` — UNVERIFIED.

TWAP and trailing stop [DOCS]:

```json
{"status":"ok","response":{"type":"twapOrder","data":{"status":{"running":{"twapId":77738308}}}}}
{"status":"ok","response":{"type":"twapOrder","data":{"status":{"error":"Invalid TWAP duration: 1 min(s)"}}}}
{"status":"ok","response":{"type":"twapCancel","data":{"status":"success"}}}
{"status":"ok","response":{"type":"twapCancel","data":{"status":{"error":"TWAP was never placed, already canceled, or filled."}}}}
{"status":"ok","response":{"type":"trailingStop","data":{"oid":77738308}}}
```

(note `data.status` singular for TWAP, `data.statuses` plural for orders/cancels).

### 12.5 Batch-level vs per-order errors

[DOCS] "Error responses":

> Some errors are a deterministic function of the payload itself, and these are instead returned
> earlier as part of pre-validation. In this case only one error is returned for the entire payload
> … Examples include: empty batch of orders, non-reduce-only TP/SL orders, order too far from
> reference price, and some forms of tick size validation.
>
> For API users that use batching, it's recommended to handle the case where a single error is
> returned for a batch of multiple orders.

So a batch of `n` orders can come back as either (a) `n` statuses or (b) one error for the whole
request. The docs do not say whether (b) is `{"status":"err","response":"…"}` or
`{"status":"ok",…,"statuses":[{"error":"…"}]}` with a single element. **UNVERIFIED**; recollection is
(a-shaped) `{"status":"err","response":"…"}`. The reason this split exists: pre-validation runs on
the API server before the transaction is forwarded to a node; per-order errors come from L1 execution
([DOCS] "API servers": the server "responds to the original request with the execution response
from the L1").

---

## 13. Error string catalogue

### 13.1 Per-order / per-cancel strings — printed verbatim in the docs

[DOCS] "Error responses". The third column is the matching terminal status in
`orderStatus`/`historicalOrders` ([DOCS] info endpoint; `iocCancelRejected` and `selfTradeCanceled`
also seen [LIVE]).

| Error type | Exact string | Order status |
| --- | --- | --- |
| Tick | `Price must be divisible by tick size.` | `tickRejected` |
| MinTradeNtl | `Order must have minimum value of $10.` | `minTradeNtlRejected` |
| MinTradeSpotNtl | `Order must have minimum value of 10 {quote_token}.` | `minTradeNtlRejected` (assumed) |
| PerpMargin | `Insufficient margin to place order.` | `perpMarginRejected` |
| ReduceOnly | `Reduce only order would increase position.` | `reduceOnlyRejected` |
| BadAloPx | `Post only order would have immediately matched, bbo was {bbo}.` | `badAloPxRejected` |
| IocCancel | `Order could not immediately match against any resting orders.` | `iocCancelRejected` |
| BadTriggerPx | `Invalid TP/SL price.` | `badTriggerPxRejected` |
| MarketOrderNoLiquidity | `No liquidity available for market order.` | `marketOrderNoLiquidityRejected` |
| PositionIncreaseAtOpenInterestCap | `Order would increase open interest while open interest is capped` | `positionIncreaseAtOpenInterestCapRejected` |
| PositionFlipAtOpenInterestCap | `Order would increase open interest while open interest is capped` | `positionFlipAtOpenInterestCapRejected` |
| TooAggressiveAtOpenInterestCap | `Order rejected due to price more aggressive than oracle while at open interest cap` | `tooAggressiveAtOpenInterestCapRejected` |
| OpenInterestIncrease | `Order would increase open interest too quickly` | `openInterestIncreaseRejected` |
| InsufficientSpotBalance | `(Spot-only) Order has insufficient spot balance to trade` | `insufficientSpotBalanceRejected` |
| Oracle | `Order price too far from oracle` | `oracleRejected` |
| PerpMaxPosition | `Order would cause position to exceed margin tier limit at current leverage` | `perpMaxPositionRejected` |
| MissingOrder (cancel) | `Order was never placed, already canceled, or filled.` | — |

Caveats — all **UNVERIFIED** details of otherwise documented strings:

- The docs table is prose-like in places: trailing periods are inconsistent, and
  `(Spot-only) ` is obviously an annotation, not part of the string. Exact punctuation of the
  period-less rows is not confirmed.
- `{bbo}` formatting in BadAloPx is unknown (recollection: `bbo was 1890.1@1890.2`).
- Recollection: the live server appends ` asset=<id>` to several per-order errors, e.g.
  `Order must have minimum value of $10. asset=4`. The docs show the string without the suffix.
  A client that string-matches should use prefix matching; Shadowbook should pick one form after a
  testnet capture.

### 13.2 Whole-request strings

Verbatim in the docs ([DOCS] "Signing"):

| Situation | String as printed in the docs |
| --- | --- |
| Recovered signer is not a user and not an agent | `L1 error: User or API Wallet 0x0123... does not exist.` |
| Recovered signer has never deposited | `Must deposit before performing actions. User: 0x123...` |

The addresses are the full lowercase recovered address in practice (the docs elide them); whether
the `L1 error: ` prefix is literally part of `response` or is how a client library printed it is
UNVERIFIED.

Recalled, **UNVERIFIED** — listed so the implementer knows which cases need a string, not as facts:

| Situation | Recalled string |
| --- | --- |
| Address-based rate limit hit | `Too many cumulative requests sent (<used> > <cap>) for cumulative volume traded $<vlm>. Place taker orders to free up 1 request per USDC traded.` |
| Limit price outside the reference band (below 0.2× or above 5× the reference, `trading-rules.md` 4.1) | `Order price cannot be more than 80% away from the reference price` |
| Order with zero / malformed size or price | `Order has zero size.` / `Order has invalid size.` / `Order has invalid price.` |
| TP/SL trigger order that is not reduce-only in a tpsl grouping | `Trigger order is not reduce only.` (13.3) |
| Builder fee not approved, or above the approved maximum | `Builder fee has not been approved.` |
| Nonce reused / too low / outside the time window | (unknown wording) |
| `expiresAfter` in the past | (unknown wording) |
| `vaultAddress` not a vault/sub-account of the signer | (unknown wording; recalled `Vault not registered: 0x…`) |
| Leverage above the asset maximum, or reducing leverage below what open positions need | 13.3 and 11.7 |
| Agent signing a user-signed action | (unknown wording) |

Captured from mainnet by client reports:

| Situation | String |
| --- | --- |
| `updateLeverage` (and Shadowbook's other single-asset actions) with an asset id nothing is listed under | `Asset 91000000 is out of range.` (ccxt issue 28004) |
| A user-signed action sent with `vaultAddress` | `Vault may not perform this action.` (ccxt issue 27010, nautilus_trader issue 3762) |

### 13.3 Strings from the node's error table

github.com/lalalune/hyperliquid-source reconstructs the node binary of release #115; its
`src/action-wire/src/error_display/messages.rs` lists the Display texts of the action errors
(read 2026-12-16). The table gives texts, not which case raises which, so the mapping below is
Shadowbook's reading of each text. Where a text was also seen in a client report it is noted.

| Case | String |
| --- | --- |
| `order` with an empty `orders` list | `Orders are empty.` |
| Order above the max order value of `trading-rules.md` 4.2 (per order) | `Order value too large. Max is $<cap>.` |
| Reduce-only order on a spot pair (per order, status `rejected`) | `Reduce-only is invalid for spot trading.` |
| `normalTpsl` whose first order is a trigger | `Main order cannot be trigger order.` |
| TP/SL grouping with no leg, or more than two | `Unexpected number of trigger orders.` |
| A TP/SL leg that is not a trigger order | `Trigger order has unexpected type.` |
| A TP/SL leg in another asset than the main order | `Trigger order asset does not match main order.` |
| A `normalTpsl` leg on the main order's side | `Trigger order has unexpected side.` |
| A TP/SL leg that is not reduce-only | `Trigger order is not reduce only.` |
| Priority grouping rate above 100% (`p` > 100000000) | `Invalid priority` |
| Priority order on a HIP-4 outcome asset | `Invalid asset for priority order` |
| Priority order that is not IOC or a non-reduce-only ALO | `Priority order must be IOC or ALO` |
| Priority grouping mixing IOC and ALO | `Priority orders must be all IOC or all ALO` |
| `twapOrder` under $100 at the mark | `TWAP order value too small. Min is $100.` |
| Reduce-only `twapOrder` with no position, or on the position's side | `Reduce-only TWAP order would increase position.` |
| `trailingStop` with an invalid retracement | `Trailing stop retracement is invalid.` |
| Any order but ALO right after a network upgrade (per order; Shadowbook: `POST /shadowbook/post-only`) | `Only post-only orders allowed immediately after a network upgrade` (node: `Only post-only orders allowed {}`; the filling from hummingbot issues 6730 and 6800) |
| `createVault` name under 3 / over 50 characters | `Vault name is shorter than 3 characters.` / `Vault name is longer than 50 characters.` |
| `createVault` description under 10 / over 250 characters | `Vault description is shorter than 10 characters.` / `Vault description is longer than 250 characters.` |
| `createVault` with `initialUsd` under $100 | `Initial deposit in vault is less than $100.` |
| A vault creating or depositing into vaults; a user-signed action with `vaultAddress` | `Vault may not perform this action.` |
| Deposit into a vault that has deposits off | `This vault does not accept deposits.` |
| Deposit under $5 | `Vault deposits must be at least $5.` |
| Withdrawal with no shares | `Cannot withdraw with zero balance in vault.` |
| Withdrawal within a day of the last deposit | `Cannot withdraw during lockup period after depositing.` |
| Leader withdrawal that leaves the leader under 5% | `Leader must provide at least 5% of liquidity in the vault.` |
| `vaultModify` / `vaultDistribute` by someone other than the leader | `Only leader can perform this vault action.` |
| `createSubAccount` by a sub-account | `Sub-account may not perform this action.` |
| `createSubAccount` beyond the allowance | `Too many sub-accounts.` |
| Sub-account name empty or over 16 characters | `Sub-account name must be between 1 and 16 characters long.` |
| Sub-account name the master already uses | `Sub-account name already taken.` |
| `createSubAccount` under $100,000 traded (when configured) | `Cannot create sub-accounts until enough volume traded. Required: $100000. Traded: $<cumVlm>.` |
| `subAccountModify` of someone else's sub-account | `Sub-account <sub> is not registered to <signer>.` |

Leverage and isolated margin: 11.7 and 11.8. `scheduleCancel`: 11.6. All of these are whole-request
`err` replies except the two marked per order. Empty `cancel` / `batchModify` lists keep
Shadowbook's own `Empty batch.`; the table has no text for them.

---

## 14. Implementation checklist for Shadowbook

1. Parse envelope order-independently; `vaultAddress`/`expiresAfter` may be `null` or absent.
2. Parse `action` into a typed struct by `type`. On failure answer `422` text
   `Failed to deserialize the JSON body into the target type`.
3. Scheme = user-signed iff `type` is in the section 5 table, else L1.
4. L1: canonical msgpack (section 4.2, key orders of section 11) → hash (4.1) → recover for
   `source` `"a"` **and** `"b"`.
5. User-signed: build the typed struct from the action (`agentName` missing/`null` → `""`), domain
   chain id from `signatureChainId`, recover once.
6. Resolve signer → account (7.2). Unknown → `{"status":"err","response":"User or API Wallet 0x… does not exist."}`-style error carrying the recovered address.
7. Nonce check per **signer** (section 8), then `expiresAfter`.
8. Execute; answer with the shapes of section 12. Every order status must be a valid [RS]
   `ExchangeDataStatus` variant.
9. Test against `fixtures/signing/*.json`: for each vector the server-side hash must equal
   `actionHash` and recovery must equal `signerAddress` for the matching network block.

## 15. Open questions (need a testnet capture or an owner decision)

1. Exact strings for nonce, expiry, vault, builder-fee, leverage and rate-limit errors (13.2).
2. Whether per-order errors carry the ` asset=N` suffix (13.1).
3. Shape of a pre-validation failure for a batch (12.5).
4. Response bodies of `modify`, `batchModify`, `cancelByCloid`, `scheduleCancel` (12.3, 12.4).
5. Whether `resting`/`filled` echo `cloid` (12.2).
6. Hash key order of single `modify` and of the builder `s` sub-builder list (11.1, 11.4).
7. Does the real server canonicalise `p`/`s` before hashing, or hash the received string (section 10)?
8. Is `spotUser` (Rust SDK class transfer) still accepted upstream (11.9)?
9. Body and headers of the IP rate-limit `429`.
10. **Provisioning (owner decision).** Hyperliquid rejects a signer it has never seen
    (`Must deposit before performing actions`). A paper exchange has to create funded accounts
    somehow. Two facts constrain the design:
    - L1 recovery yields two candidate addresses (source `a` and `b`, section 6), so "auto-create
      whatever address signed" is ambiguous on first contact: one of the two is garbage.
    - [PY] `examples/example_utils.setup` calls `info.user_state(address)` and
      `info.spot_user_state(address)` first and raises
      `"Not running the example because the provided account has no equity."` when
      `marginSummary.accountValue == 0` and spot `balances` is empty. An address must therefore look
      funded on `/info` **before** its first `/exchange` call.

    A scheme that satisfies both: provision an account the first time its address is seen in a
    user-scoped `/info` request (or via an explicit faucet/admin call), and on `/exchange` accept
    whichever of the two recovered candidates is already known. If neither is known, answer with
    the docs' error naming the source-`b` candidate.
