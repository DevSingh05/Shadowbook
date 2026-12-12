# Formal models

Small TLA+ models of state machines in Shadowbook, checked with TLC.

A model here checks a description of the logic, written by hand from the code. It does not
prove that the Rust matches the description. Its job is to make an implicit state machine
explicit, state the rules it must obey, and have a tool try every sequence of events against them.

## FeedBookSync

The market data feed keeps one order book per coin in step with Hyperliquid. The Rust `BookSync` enum in `crates/sb-feed/src/core.rs` represents exactly the three
reachable combinations of the model's four variables. `CoinState::transition` handles
the five state-changing actions and retries. The randomized test in
`crates/sb-feed/tests/core.rs` feeds frames, timeouts and disconnects into the real
core and checks the cache, sync flag and emitted engine events after each step.

| State | book | in sync | adopt | resync pending |
|---|---|---|---|---|
| NoBook | no | no | no | no |
| Synced | yes | yes | no | no |
| Resyncing | no | no | yes | yes |

`FeedBookSync.tla` models those fields, the events that change them (a snapshot, a good diff,
an ignored diff, a diverged book, a resync timeout, a disconnect, a stale stream), and one more
variable for the engine's side: whether it has been told the book cannot be trusted.

Rules checked:

| Rule | Says |
|---|---|
| `OnlyLegalStates` | Only the three states above are ever reached |
| `InSyncHasBook` | The feed never claims to be in sync without a book |
| `EngineKnowsAboutGaps` | Whenever the book cannot be trusted, the engine has been told, so fills in that window are tagged and never silently wrong |
| `EventuallySynced` | A coin that loses its book gets one back, given the upstream answers |

### Result

TLC 2.19, 2026-12-11: 3 distinct states, no error. All rules hold.

A copy with `Diverged` changed to leave `engineGap` alone (the feed forgetting to tell the
engine) is rejected: TLC reports `EngineKnowsAboutGaps` violated after
`Init → Snapshot → Diverged`.

### Run it

Java 11 or newer and [`tla2tools.jar`](https://github.com/tlaplus/tlaplus/releases):

```sh
cd docs/formal
java -cp tla2tools.jar tlc2.TLC -config FeedBookSync.cfg FeedBookSync.tla
```

CI runs this on every push (the `formal` job in `.github/workflows/ci.yml`), with the checker pinned by checksum.

## OrderLifecycle

`OrderLifecycle.tla` tracks an order for four lots, including partial fills, a
waiting trigger, rejection at admission or execution, and an outstanding
cancel. Each trade may take any remaining number of lots. A cancel can
arrive before, between or after trades. Only delivery of a pending cancel
is assumed fair. A terminal order may have no further action, so the
configuration permits deadlock and checks terminal immutability explicitly.

```sh
cd docs/formal
java -cp tla2tools.jar tlc2.TLC -config OrderLifecycle.cfg OrderLifecycle.tla
```

TLC 2.19 visited 24 states on 2026-12-12. Changing `Arrive` to reopen a
closed order violates `NoReopen`. In `crates/sb-engine/tests/review.rs`,
five seeded runs of 3,000 decisions check terminal orders, cumulative fills
and exact cash conservation after each step. The test replays the saved
inputs and checks the effects and serialized final engine. Injecting an
open update after cancellation failed the Rust check on order 1. The
separate `latency.rs` tests cover both orderings of a cancel and fill.
