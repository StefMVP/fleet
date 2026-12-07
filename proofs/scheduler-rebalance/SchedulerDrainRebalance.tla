---- MODULE SchedulerDrainRebalance ----
EXTENDS Naturals, FiniteSets

CONSTANTS Backends, Jobs, BudgetCap, GuardDrain, GuardDoublePlace

VARIABLES
    online,         \* [b \in Backends -> BOOLEAN]
    draining,       \* [b \in Backends -> BOOLEAN]
    owner,          \* [j \in Jobs -> SUBSET Backends] (set of backends claiming job j)
    reserved,       \* [b \in Backends -> 0..BudgetCap+2]
    badAdmit        \* TRUE if a job was placed on a draining/offline host

vars == <<online, draining, owner, reserved, badAdmit>>

Init ==
    /\ online = [b \in Backends |-> TRUE]
    /\ draining = [b \in Backends |-> FALSE]
    /\ owner = [j \in Jobs |-> {}]
    /\ reserved = [b \in Backends |-> 0]
    /\ badAdmit = FALSE

ToggleDrain(b) ==
    /\ draining' = [draining EXCEPT ![b] = ~@]
    /\ UNCHANGED <<online, owner, reserved, badAdmit>>

HostFail(b) ==
    /\ online[b] = TRUE
    /\ online' = [online EXCEPT ![b] = FALSE]
    /\ owner' = [j \in Jobs |-> owner[j] \ {b}]
    /\ reserved' = [reserved EXCEPT ![b] = 0]
    /\ UNCHANGED <<draining, badAdmit>>

HostRecover(b) ==
    /\ online[b] = FALSE
    /\ online' = [online EXCEPT ![b] = TRUE]
    /\ UNCHANGED <<draining, owner, reserved, badAdmit>>

Admit(j, b) ==
    /\ IF GuardDoublePlace THEN owner[j] = {} ELSE TRUE
    /\ b \notin owner[j]
    /\ IF GuardDrain THEN (online[b] /\ ~draining[b]) ELSE online[b]
    /\ reserved[b] + 1 <= BudgetCap
    /\ owner' = [owner EXCEPT ![j] = @ \union {b}]
    /\ reserved' = [reserved EXCEPT ![b] = @ + 1]
    /\ badAdmit' = (badAdmit \/ draining[b] \/ ~online[b])
    /\ UNCHANGED <<online, draining>>

Finish(j, b) ==
    /\ b \in owner[j]
    /\ owner' = [owner EXCEPT ![j] = @ \ {b}]
    /\ reserved' = [reserved EXCEPT ![b] = @ - 1]
    /\ UNCHANGED <<online, draining, badAdmit>>

\* Graceful drain migrates a job off a draining backend cleanly: release first, then re-admit.
CheckpointRelease(j, b) ==
    /\ draining[b]
    /\ b \in owner[j]
    /\ owner' = [owner EXCEPT ![j] = @ \ {b}]
    /\ reserved' = [reserved EXCEPT ![b] = @ - 1]
    /\ UNCHANGED <<online, draining, badAdmit>>

Next ==
    \/ \E b \in Backends : ToggleDrain(b) \/ HostFail(b) \/ HostRecover(b)
    \/ \E j \in Jobs, b \in Backends : Admit(j, b) \/ Finish(j, b) \/ CheckpointRelease(j, b)

Spec == Init /\ [][Next]_vars

\* SAFETY INVARIANTS
NoBadAdmit == ~badAdmit
SingleOwner == \A j \in Jobs : Cardinality(owner[j]) <= 1
BudgetConserved == \A b \in Backends : reserved[b] <= BudgetCap /\ reserved[b] = Cardinality({j \in Jobs : b \in owner[j]})

====
