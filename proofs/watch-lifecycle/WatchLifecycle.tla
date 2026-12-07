--------------------------- MODULE WatchLifecycle ---------------------------
EXTENDS Naturals, FiniteSets

CONSTANTS
    Watches,           \* e.g. {"w1", "w2"}
    Sessions,          \* e.g. {"s1", "s2"}
    ALLOW_DOUBLE_WAKE, \* Mutant toggle: TRUE allows sending EventWake more than once
    SKIP_LABEL_CLEAR   \* Mutant toggle: TRUE skips clearing waiting= on terminal state

VARIABLES
    state,             \* [Watches -> {"Init", "Active", "Completed", "Failed", "Stalled", "Cancelled"}]
    sessionOf,         \* [Watches -> Sessions \cup {"NONE"}]
    notified,          \* [Watches -> BOOLEAN]
    wakeCount,         \* [Watches -> 0..2]
    waitLabel          \* [Sessions -> Watches \cup {"NONE"}]

vars == <<state, sessionOf, notified, wakeCount, waitLabel>>

TerminalWakeStates == {"Completed", "Failed", "Stalled"}
AllStates == {"Init", "Active", "Completed", "Failed", "Stalled", "Cancelled"}

TypeOK ==
    /\ state \in [Watches -> AllStates]
    /\ sessionOf \in [Watches -> Sessions \cup {"NONE"}]
    /\ notified \in [Watches -> BOOLEAN]
    /\ wakeCount \in [Watches -> 0..2]
    /\ waitLabel \in [Sessions -> Watches \cup {"NONE"}]

Init ==
    /\ state = [w \in Watches |-> "Init"]
    /\ sessionOf = [w \in Watches |-> "NONE"]
    /\ notified = [w \in Watches |-> FALSE]
    /\ wakeCount = [w \in Watches |-> 0]
    /\ waitLabel = [s \in Sessions |-> "NONE"]

\* Computes the next waiting= label for session s given an updated watch state function nextState.
NextLabelFor(s, nextState) ==
    LET activeForS == {w \in Watches : sessionOf[w] = s /\ nextState[w] = "Active"}
    IN IF activeForS = {} THEN "NONE" ELSE CHOOSE w \in activeForS : TRUE

\* `fleet watch add`: persist Active watch in SQLite and set waiting=<kind>:<target> label.
Register(w, s) ==
    /\ state[w] = "Init"
    /\ state' = [state EXCEPT ![w] = "Active"]
    /\ sessionOf' = [sessionOf EXCEPT ![w] = s]
    /\ waitLabel' = [waitLabel EXCEPT ![s] = w]
    /\ UNCHANGED <<notified, wakeCount>>

\* Daemon poll observes completion, failure, or stall and durably transitions watch to terminal state.
\* A crash may occur immediately after this step before DeliverWake runs.
TransitionTerminal(w, next) ==
    /\ state[w] = "Active"
    /\ next \in TerminalWakeStates
    /\ state' = [state EXCEPT ![w] = next]
    /\ UNCHANGED <<sessionOf, notified, wakeCount, waitLabel>>

\* Daemon Phase 2 delivers idempotent EventWake, stamps notified_at_ms, and clears/updates waiting=.
DeliverWake(w) ==
    /\ state[w] \in TerminalWakeStates
    /\ IF ALLOW_DOUBLE_WAKE THEN wakeCount[w] < 2 ELSE ~notified[w]
    /\ wakeCount' = [wakeCount EXCEPT ![w] = @ + 1]
    /\ notified' = [notified EXCEPT ![w] = TRUE]
    /\ LET s == sessionOf[w]
       IN waitLabel' = IF SKIP_LABEL_CLEAR
                       THEN waitLabel
                       ELSE [waitLabel EXCEPT ![s] = NextLabelFor(s, state)]
    /\ UNCHANGED <<state, sessionOf>>

\* `fleet watch cancel`: user cancels an Active watch and clears/updates waiting= without waking.
CancelWatch(w) ==
    /\ state[w] = "Active"
    /\ LET nextState == [state EXCEPT ![w] = "Cancelled"]
           s == sessionOf[w]
       IN /\ state' = nextState
          /\ waitLabel' = IF SKIP_LABEL_CLEAR
                          THEN waitLabel
                          ELSE [waitLabel EXCEPT ![s] = NextLabelFor(s, nextState)]
    /\ UNCHANGED <<sessionOf, notified, wakeCount>>

Next ==
    \/ \E w \in Watches, s \in Sessions : Register(w, s)
    \/ \E w \in Watches, next \in TerminalWakeStates : TransitionTerminal(w, next)
    \/ \E w \in Watches : DeliverWake(w) \/ CancelWatch(w)

Spec == Init /\ [][Next]_vars

\* ---- Safety Invariants ----

\* 1. Idempotent single notification: no watch ever sends >1 EventWake, and notified => wakeCount = 1.
IdempotentSingleNotification ==
    \A w \in Watches :
        /\ wakeCount[w] <= 1
        /\ notified[w] => (state[w] \in TerminalWakeStates /\ wakeCount[w] = 1)

\* 2. Cancelled watches never emit a wake signal.
NoCancelledWake ==
    \A w \in Watches : state[w] = "Cancelled" => wakeCount[w] = 0

\* 3. Active or uninitialized watches are never marked notified or woken.
NoPrematureWake ==
    \A w \in Watches : state[w] \in {"Init", "Active"} => (~notified[w] /\ wakeCount[w] = 0)

\* 4. When all watches for a session have settled (no Active and no unnotified terminal watches),
\*    the session's waiting= label MUST be cleared ("NONE").
LabelClearedOnTerminal ==
    \A s \in Sessions :
        (\A w \in Watches :
            sessionOf[w] = s =>
                (state[w] \in {"Init", "Cancelled"}
                    \/ (state[w] \in TerminalWakeStates /\ notified[w])))
        => waitLabel[s] = "NONE"

Safety ==
    /\ TypeOK
    /\ IdempotentSingleNotification
    /\ NoCancelledWake
    /\ NoPrematureWake
    /\ LabelClearedOnTerminal

=============================================================================
