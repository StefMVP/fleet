------------------------- MODULE LeaseLifecycle -------------------------
EXTENDS Naturals, FiniteSets

CONSTANTS
    Holders,              \* e.g. {"h1", "h2"}
    MaxCpus,              \* e.g. 4
    LeaseCpus,            \* e.g. 2
    MaxTime,              \* e.g. 3
    GUARD_UNIQUE_HOLDER,  \* Mutant toggle: FALSE allows a holder to acquire a second active lease
    GUARD_EXPIRY          \* Mutant toggle: FALSE skips TTL reclamation on clock advance

VARIABLES
    now,          \* 0..MaxTime
    leaseState,   \* [Holders -> {"None", "Active", "Released", "Expired"}]
    leaseCpus,    \* [Holders -> 0..(MaxCpus + LeaseCpus)]
    expiresAt,    \* [Holders -> 0..(MaxTime + 1)]
    doubleLeased, \* TRUE if an already-active holder acquired a second overlapping lease
    staleActive   \* TRUE if an active lease was not reclaimed after reaching its TTL

vars == <<now, leaseState, leaseCpus, expiresAt, doubleLeased, staleActive>>

States == {"None", "Active", "Released", "Expired"}

RECURSIVE SumCpus(_)
SumCpus(S) ==
    IF S = {} THEN 0
    ELSE LET h == CHOOSE x \in S : TRUE
         IN leaseCpus[h] + SumCpus(S \ {h})

UsedCpus == SumCpus(Holders)

TypeOK ==
    /\ now \in 0..MaxTime
    /\ leaseState \in [Holders -> States]
    /\ leaseCpus \in [Holders -> 0..(MaxCpus + LeaseCpus)]
    /\ expiresAt \in [Holders -> 0..(MaxTime + 1)]
    /\ doubleLeased \in BOOLEAN
    /\ staleActive \in BOOLEAN

Init ==
    /\ now = 0
    /\ leaseState = [h \in Holders |-> "None"]
    /\ leaseCpus = [h \in Holders |-> 0]
    /\ expiresAt = [h \in Holders |-> 0]
    /\ doubleLeased = FALSE
    /\ staleActive = FALSE

Acquire(h) ==
    /\ IF GUARD_UNIQUE_HOLDER THEN leaseState[h] # "Active" ELSE TRUE
    /\ UsedCpus + LeaseCpus <= MaxCpus
    /\ leaseState' = [leaseState EXCEPT ![h] = "Active"]
    /\ leaseCpus' = [leaseCpus EXCEPT ![h] =
            IF leaseState[h] = "Active" THEN leaseCpus[h] + LeaseCpus ELSE LeaseCpus]
    /\ expiresAt' = [expiresAt EXCEPT ![h] = now + 1]
    /\ doubleLeased' = (doubleLeased \/ leaseState[h] = "Active")
    /\ UNCHANGED <<now, staleActive>>

Release(h) ==
    /\ leaseState[h] = "Active"
    /\ leaseState' = [leaseState EXCEPT ![h] = "Released"]
    /\ leaseCpus' = [leaseCpus EXCEPT ![h] = 0]
    /\ expiresAt' = [expiresAt EXCEPT ![h] = 0]
    /\ UNCHANGED <<now, doubleLeased, staleActive>>

Tick ==
    /\ now < MaxTime
    /\ LET nextNow == now + 1
       IN /\ now' = nextNow
          /\ IF GUARD_EXPIRY THEN
                /\ leaseState' = [h \in Holders |->
                        IF leaseState[h] = "Active" /\ expiresAt[h] <= nextNow
                        THEN "Expired" ELSE leaseState[h]]
                /\ leaseCpus' = [h \in Holders |->
                        IF leaseState[h] = "Active" /\ expiresAt[h] <= nextNow
                        THEN 0 ELSE leaseCpus[h]]
                /\ expiresAt' = [h \in Holders |->
                        IF leaseState[h] = "Active" /\ expiresAt[h] <= nextNow
                        THEN 0 ELSE expiresAt[h]]
                /\ staleActive' = staleActive
             ELSE
                /\ UNCHANGED <<leaseState, leaseCpus, expiresAt>>
                /\ staleActive' = (staleActive \/
                        \E h \in Holders : leaseState[h] = "Active" /\ expiresAt[h] <= nextNow)
          /\ UNCHANGED doubleLeased

Next ==
    \/ \E h \in Holders : Acquire(h)
    \/ \E h \in Holders : Release(h)
    \/ Tick

Spec == Init /\ [][Next]_vars

\* ---- Safety Invariants ----

CapacityBounded == UsedCpus <= MaxCpus
NoDoubleLease == ~doubleLeased
ExpiredReclaimed == ~staleActive

Safety ==
    /\ TypeOK
    /\ CapacityBounded
    /\ NoDoubleLease
    /\ ExpiredReclaimed

=============================================================================
