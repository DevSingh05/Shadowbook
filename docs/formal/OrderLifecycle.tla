---------------------------- MODULE OrderLifecycle ----------------------------
EXTENDS Naturals
CONSTANT Size
VARIABLES status, filled, cancel, terminal
vars == <<status, filled, cancel, terminal>>

Rejects == {"ValidationRejected", "MarginRejected", "IocRejected"}
Closed == Rejects \cup {"Canceled", "Filled"}
Active == {"Open", "Partial", "Triggered"}
Init == /\ status = "New" /\ filled = 0 /\ cancel = FALSE /\ terminal = FALSE

\* A trigger becomes executable after the mark crosses. Rejections are
\* grouped by when the engine can issue them, independent of wire wording.
Admit == /\ status = "New"
         /\ status' \in {"Open", "Waiting", "ValidationRejected", "MarginRejected"}
         /\ UNCHANGED <<cancel, filled>>
Trigger == /\ status = "Waiting"
           /\ status' \in {"Triggered", "MarginRejected"}
           /\ UNCHANGED <<cancel, filled>>
RejectIOC == /\ status \in {"Open", "Triggered"}
             /\ status' = "IocRejected"
             /\ UNCHANGED <<cancel, filled>>
Trade == /\ status \in Active
         /\ filled' \in (filled + 1)..Size
         /\ status' = IF filled' = Size THEN "Filled" ELSE "Partial"
         /\ UNCHANGED cancel

\* While the cancel is in flight the market may fill any remaining lots.
SendCancel == /\ status \in Active \cup {"Waiting"} /\ ~cancel
              /\ cancel' = TRUE
              /\ UNCHANGED <<status, filled>>
Arrive == /\ cancel
          /\ cancel' = FALSE
          /\ status' = IF status \in Closed THEN status ELSE "Canceled"
          /\ UNCHANGED filled

Next == /\ (Admit \/ Trigger \/ RejectIOC \/ Trade \/ SendCancel \/ Arrive)
        /\ terminal' = (terminal \/ status' \in Closed)
Spec == Init /\ [][Next]_vars /\ WF_<<status, filled, cancel>>(Arrive)
TypeOK == /\ status \in Active \cup Closed \cup {"New", "Waiting"}
          /\ cancel \in BOOLEAN /\ terminal \in BOOLEAN
NoOverfill == /\ filled \in 0..Size
              /\ (status = "Filled") = (filled = Size)
              /\ (status \in Rejects => filled = 0)
NoReopen == terminal => status \in Closed
Stable == (status \in Closed) => UNCHANGED <<status, filled>>
FinalIsFinal == [][Stable]_vars
CancelSettles == cancel ~> ~cancel
=============================================================================
