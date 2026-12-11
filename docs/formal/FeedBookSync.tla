----------------------------- MODULE FeedBookSync -----------------------------
(***************************************************************************)
(* The per-coin book synchronisation state machine of the market data feed *)
(* (crates/sb-feed/src/core.rs, struct CoinState).                         *)
(*                                                                         *)
(* In the code this machine is IMPLICIT: it is four separate fields,       *)
(*   book: Option<BookState>, in_sync: bool, adopt_l2book: bool,           *)
(*   resync_since: Option<u64>,                                            *)
(* which allow 16 combinations. This spec models the same four fields and  *)
(* the events that change them, so a model checker can show which          *)
(* combinations are reachable and that the rules below always hold.        *)
(*                                                                         *)
(* engineGap models the engine's side: TRUE once the feed has told the     *)
(* engine "this coin's book cannot be trusted" (a Gap event) and FALSE     *)
(* again once a fresh book has been delivered.                             *)
(*                                                                         *)
(* STATUS: checked with TLC 2.19 on 2026-12-11. 3 distinct states, no     *)
(* error: all four invariants and the liveness property hold. A mutated    *)
(* copy (Diverged not raising the gap) is rejected by EngineKnowsAboutGaps.*)
(* Run: java -cp tla2tools.jar tlc2.TLC -config FeedBookSync.cfg           *)
(*      FeedBookSync.tla   (needs Java 11 or newer)                        *)
(* This checks the MODEL. It does not prove the Rust code matches it.      *)
(***************************************************************************)
VARIABLES hasBook, inSync, adoptL2Book, resyncPending, engineGap

vars == <<hasBook, inSync, adoptL2Book, resyncPending, engineGap>>

TypeOK ==
    /\ hasBook \in BOOLEAN
    /\ inSync \in BOOLEAN
    /\ adoptL2Book \in BOOLEAN
    /\ resyncPending \in BOOLEAN
    /\ engineGap \in BOOLEAN

\* A new coin: no book yet, and the engine has never been given one.
Init ==
    /\ hasBook = FALSE
    /\ inSync = FALSE
    /\ adoptL2Book = FALSE
    /\ resyncPending = FALSE
    /\ engineGap = TRUE

\* on_book_snapshot: a full snapshot arrives. Valid from every state.
Snapshot ==
    /\ hasBook' = TRUE
    /\ inSync' = TRUE
    /\ adoptL2Book' = FALSE
    /\ resyncPending' = FALSE
    /\ engineGap' = FALSE

\* on_diff with the book in sync and the diff consistent: applied, nothing else changes.
GoodDiff ==
    /\ inSync /\ hasBook
    /\ UNCHANGED vars

\* on_diff while out of sync: counted (diffs_while_awaiting) and ignored.
IgnoredDiff ==
    /\ ~inSync
    /\ UNCHANGED vars

\* resync_book: a diff or a verification frame disagreed with the book.
\* The book is dropped, a Gap goes to the engine, a fresh snapshot is requested.
Diverged ==
    /\ inSync /\ hasBook
    /\ hasBook' = FALSE
    /\ inSync' = FALSE
    /\ adoptL2Book' = TRUE
    /\ resyncPending' = TRUE
    /\ engineGap' = TRUE

\* check_stale, second branch: the requested snapshot never came; ask again.
ResyncTimeout ==
    /\ resyncPending /\ ~inSync
    /\ UNCHANGED vars

\* on_disconnected: the websocket dropped. Every book is lost, a Gap for all coins is sent.
Disconnected ==
    /\ hasBook' = FALSE
    /\ inSync' = FALSE
    /\ adoptL2Book' = FALSE
    /\ resyncPending' = FALSE
    /\ engineGap' = TRUE

\* check_stale, first branch: no frame for stale_after_ms. Same effect on this state.
Stale == Disconnected

Next ==
    \/ Snapshot \/ GoodDiff \/ IgnoredDiff \/ Diverged
    \/ ResyncTimeout \/ Disconnected \/ Stale

\* A requested snapshot eventually arrives (the upstream answers).
Spec == Init /\ [][Next]_vars /\ WF_vars(Snapshot)

-----------------------------------------------------------------------------
\* The three states the four fields are really used for. Everything else is nonsense.
NoBook    == ~hasBook /\ ~inSync /\ ~adoptL2Book /\ ~resyncPending
Synced    ==  hasBook /\  inSync /\ ~adoptL2Book /\ ~resyncPending
Resyncing == ~hasBook /\ ~inSync /\  adoptL2Book /\  resyncPending

\* SAFETY: only 3 of the 16 combinations are ever reached.
OnlyLegalStates == NoBook \/ Synced \/ Resyncing

\* SAFETY: the feed never claims to be in sync without a book.
InSyncHasBook == inSync => hasBook

\* SAFETY: whenever the feed's book cannot be trusted, the engine has been told,
\* so fills decided in that window are tagged as uncertain and never silently wrong.
EngineKnowsAboutGaps == ~inSync => engineGap

\* LIVENESS: a coin that lost its book gets one back (given the upstream answers).
EventuallySynced == []<>Synced
=============================================================================
