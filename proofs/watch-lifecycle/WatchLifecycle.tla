--------------------------- MODULE WatchLifecycle ---------------------------
EXTENDS Naturals, FiniteSets

CONSTANTS
    Watches,           \* e.g. {"w1", "w2"}
    Sessions,          \* e.g. {"s1", "s2"}
    ALLOW_DOUBLE_WAKE, \* Mutant: a delivered final wake can be sent again
    SKIP_LABEL_CLEAR,  \* Mutant: waiting= is not cleared when a session's last watch settles
    STALL_TERMINAL,    \* Mutant: Stalled is terminal (not polled, not open for the label)
    SKIP_STALLED_POLL  \* Mutant: Stalled stays open for the label but is not polled

VARIABLES
    state,             \* [Watches -> AllStates]
    sessionOf,         \* [Watches -> Sessions \cup {"NONE"}]
    notice,            \* [Watches -> {"NotDue", "Pending", "Delivered"}]
    finalWakes,        \* [Watches -> 0..2] wakes sent for Completed / Failed / Expired
    target,            \* [Watches -> {"Running", "Succeeded", "Failed"}] external truth
    deadline,          \* [Watches -> BOOLEAN] expiry deadline has passed
    waitLabel          \* [Sessions -> Watches \cup {"NONE"}]

vars == <<state, sessionOf, notice, finalWakes, target, deadline, waitLabel>>

AllStates == {"Init", "Active", "Stalled", "Completed", "Failed", "Expired", "Cancelled"}
OpenStates == {"Active", "Stalled"}
FinalWakeStates == {"Completed", "Failed", "Expired"}
WakeStates == {"Stalled"} \cup FinalWakeStates
TerminalStates == FinalWakeStates \cup {"Cancelled"}

\* What the engine polls and what keeps waiting= set. Mutants shrink these sets.
PolledStates == IF STALL_TERMINAL \/ SKIP_STALLED_POLL THEN {"Active"} ELSE OpenStates
LabelStates == IF STALL_TERMINAL THEN {"Active"} ELSE OpenStates

TypeOK ==
    /\ state \in [Watches -> AllStates]
    /\ sessionOf \in [Watches -> Sessions \cup {"NONE"}]
    /\ notice \in [Watches -> {"NotDue", "Pending", "Delivered"}]
    /\ finalWakes \in [Watches -> 0..2]
    /\ target \in [Watches -> {"Running", "Succeeded", "Failed"}]
    /\ deadline \in [Watches -> BOOLEAN]
    /\ waitLabel \in [Sessions -> Watches \cup {"NONE"}]

Init ==
    /\ state = [w \in Watches |-> "Init"]
    /\ sessionOf = [w \in Watches |-> "NONE"]
    /\ notice = [w \in Watches |-> "NotDue"]
    /\ finalWakes = [w \in Watches |-> 0]
    /\ target = [w \in Watches |-> "Running"]
    /\ deadline = [w \in Watches |-> FALSE]
    /\ waitLabel = [s \in Sessions |-> "NONE"]

\* Next waiting= label for session s under state function st.
NextLabelFor(s, st) ==
    LET openForS == {w \in Watches : sessionOf[w] = s /\ st[w] \in LabelStates}
    IN IF openForS = {} THEN "NONE" ELSE CHOOSE w \in openForS : TRUE

\* `fleet watch add`: persist an Active watch and set waiting=<kind>:<target>.
Register(w, s) ==
    /\ state[w] = "Init"
    /\ state' = [state EXCEPT ![w] = "Active"]
    /\ sessionOf' = [sessionOf EXCEPT ![w] = s]
    /\ waitLabel' = [waitLabel EXCEPT ![s] = w]
    /\ UNCHANGED <<notice, finalWakes, target, deadline>>

\* The external target finishes. Real runs never un-finish.
Finish(w) ==
    /\ state[w] # "Init"
    /\ target[w] = "Running"
    /\ \E outcome \in {"Succeeded", "Failed"} : target' = [target EXCEPT ![w] = outcome]
    /\ UNCHANGED <<state, sessionOf, notice, finalWakes, deadline, waitLabel>>

DeadlinePasses(w) ==
    /\ state[w] \in OpenStates
    /\ ~deadline[w]
    /\ deadline' = [deadline EXCEPT ![w] = TRUE]
    /\ UNCHANGED <<state, sessionOf, notice, finalWakes, target, waitLabel>>

\* No progress for stall_after_secs: owe one stall wake, keep the watch open.
Stall(w) ==
    /\ state[w] = "Active"
    /\ state' = [state EXCEPT ![w] = "Stalled"]
    /\ notice' = [notice EXCEPT ![w] = "Pending"]
    /\ UNCHANGED <<sessionOf, finalWakes, target, deadline, waitLabel>>

\* A poll sees a new progress mark on a stalled run: re-arm.
Progress(w) ==
    /\ state[w] = "Stalled"
    /\ "Stalled" \in PolledStates
    /\ target[w] = "Running"
    /\ state' = [state EXCEPT ![w] = "Active"]
    /\ notice' = [notice EXCEPT ![w] = "NotDue"]
    /\ UNCHANGED <<sessionOf, finalWakes, target, deadline, waitLabel>>

\* A poll sees the finished target and records its outcome.
Observe(w) ==
    /\ state[w] \in PolledStates
    /\ target[w] # "Running"
    /\ state' = [state EXCEPT ![w] = IF target[w] = "Succeeded" THEN "Completed" ELSE "Failed"]
    /\ notice' = [notice EXCEPT ![w] = "Pending"]
    /\ UNCHANGED <<sessionOf, finalWakes, target, deadline, waitLabel>>

Expire(w) ==
    /\ state[w] \in PolledStates
    /\ deadline[w]
    /\ state' = [state EXCEPT ![w] = "Expired"]
    /\ notice' = [notice EXCEPT ![w] = "Pending"]
    /\ UNCHANGED <<sessionOf, finalWakes, target, deadline, waitLabel>>

\* Phase 2: send the owed wake, settle the notice, and resync waiting=.
DeliverWake(w) ==
    /\ state[w] \in WakeStates
    /\ IF ALLOW_DOUBLE_WAKE /\ state[w] \in FinalWakeStates
       THEN finalWakes[w] < 2
       ELSE notice[w] = "Pending"
    /\ notice' = [notice EXCEPT ![w] = "Delivered"]
    /\ finalWakes' = [finalWakes EXCEPT ![w] =
                        IF state[w] \in FinalWakeStates THEN @ + 1 ELSE @]
    /\ LET s == sessionOf[w]
       IN waitLabel' = IF SKIP_LABEL_CLEAR
                       THEN waitLabel
                       ELSE [waitLabel EXCEPT ![s] = NextLabelFor(s, state)]
    /\ UNCHANGED <<state, sessionOf, target, deadline>>

\* `fleet watch cancel`: no wake, resync waiting=.
CancelWatch(w) ==
    /\ state[w] \in OpenStates
    /\ LET nextState == [state EXCEPT ![w] = "Cancelled"]
           s == sessionOf[w]
       IN /\ state' = nextState
          /\ waitLabel' = IF SKIP_LABEL_CLEAR
                          THEN waitLabel
                          ELSE [waitLabel EXCEPT ![s] = NextLabelFor(s, nextState)]
    /\ notice' = [notice EXCEPT ![w] = "NotDue"]
    /\ UNCHANGED <<sessionOf, finalWakes, target, deadline>>

Next ==
    \/ \E w \in Watches, s \in Sessions : Register(w, s)
    \/ \E w \in Watches :
        \/ Finish(w) \/ DeadlinePasses(w) \/ Stall(w) \/ Progress(w)
        \/ Observe(w) \/ Expire(w) \/ DeliverWake(w) \/ CancelWatch(w)

\* The daemon keeps polling and delivering; agents and targets are not forced to act.
Fairness ==
    \A w \in Watches :
        /\ WF_vars(Observe(w))
        /\ WF_vars(Expire(w))
        /\ WF_vars(DeliverWake(w))

Spec == Init /\ [][Next]_vars /\ Fairness

\* ---- Safety Invariants ----

\* 1. At most one final wake per watch, and never before a final state.
SingleFinalWake ==
    \A w \in Watches :
        /\ finalWakes[w] <= 1
        /\ finalWakes[w] = 1 => state[w] \in FinalWakeStates

\* 2. Cancelled watches never emit a final wake.
NoCancelledWake ==
    \A w \in Watches : state[w] = "Cancelled" => finalWakes[w] = 0

\* 3. The notice matches the state: only Stalled and final states owe a wake.
NoticeMatchesState ==
    \A w \in Watches :
        /\ state[w] \in {"Init", "Active", "Cancelled"} => notice[w] = "NotDue"
        /\ state[w] \in WakeStates => notice[w] \in {"Pending", "Delivered"}

\* 4. A stalled watch still waits: its session keeps a waiting= label.
StalledKeepsLabel ==
    \A w \in Watches : state[w] = "Stalled" => waitLabel[sessionOf[w]] # "NONE"

\* 5. When every watch of a session has settled, waiting= is cleared.
LabelClearedWhenSettled ==
    \A s \in Sessions :
        (\A w \in Watches :
            sessionOf[w] = s =>
                (state[w] \in {"Init", "Cancelled"}
                    \/ (state[w] \in FinalWakeStates /\ notice[w] = "Delivered")))
        => waitLabel[s] = "NONE"

\* 6. Expiry only after the deadline.
ExpireOnlyAfterDeadline ==
    \A w \in Watches : state[w] = "Expired" => deadline[w]

Safety ==
    /\ TypeOK
    /\ SingleFinalWake
    /\ NoCancelledWake
    /\ NoticeMatchesState
    /\ StalledKeepsLabel
    /\ LabelClearedWhenSettled
    /\ ExpireOnlyAfterDeadline

\* ---- Liveness ----

\* A finished target on an open watch always ends in a final state whose wake is delivered,
\* unless the watch is cancelled. A stall wake never stands in for the final wake.
FinishedTargetIsReported ==
    \A w \in Watches :
        (target[w] # "Running" /\ state[w] \in OpenStates)
            ~> (state[w] = "Cancelled"
                \/ (state[w] \in FinalWakeStates /\ notice[w] = "Delivered"))

=============================================================================
