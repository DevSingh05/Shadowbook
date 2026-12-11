# Formal models

Small TLA+ models of state machines in Shadowbook, checked with TLC.

A model here checks a description of the logic, written by hand from the code. It does not
prove that the Rust matches the description. Its job is to make an implicit state machine
explicit, state the rules it must obey, and have a tool try every sequence of events against them.

## FeedBookSync

The market data feed keeps one order book per coin in step with Hyperliquid. In
`crates/sb-feed/src/core.rs` (`CoinState`) that state is four separate fields:

| Field | Meaning |
|---|---|
| `book: Option<BookState>` | The local copy of the book |
| `in_sync: bool` | Diffs may be applied to it |
| `adopt_l2book: bool` | A full `l2Book` frame may serve as the next snapshot |
| `resync_since: Option<u64>` | When a fresh snapshot was requested |

Four fields allow 16 combinations. The code only means three:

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

### What is next

Replace the four fields in `CoinState` with one enum of the three states, so the combinations
the model rules out cannot be written in the Rust either.
