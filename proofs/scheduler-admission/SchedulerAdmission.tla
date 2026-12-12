------------------------- MODULE SchedulerAdmission -------------------------
EXTENDS Naturals, FiniteSets

CONSTANTS
    Backends,       \* e.g. {"worker-a", "worker-b"}
    Jobs,           \* e.g. {"j1", "j2"}
    Caps,           \* e.g. {"docker", "gpu"}
    GUARD_CAPS,     \* Mutant toggle: FALSE omits capability admission check
    GUARD_THERMAL,  \* Mutant toggle: FALSE omits thermal headroom <= 5C cutoff
    GUARD_OVERFLOW  \* Mutant toggle: FALSE lets overflow beat an admissible primary

VARIABLES
    backendCaps,    \* [Backends -> SUBSET Caps]
    backendRole,    \* [Backends -> {"Primary", "Overflow"}]
    thermal,        \* [Backends -> {"Healthy", "Warning", "Critical", "Overheat"}]
    reqCaps,        \* [Jobs -> SUBSET Caps]
    pinned,         \* [Jobs -> Backends \cup {"NONE"}]
    placedOn,       \* [Jobs -> Backends \cup {"NONE"}]
    badCap,         \* TRUE if a job was admitted onto a backend missing required capabilities
    badThermal,     \* TRUE if an unpinned job was admitted onto an Overheat backend
    badOverflow     \* TRUE if an unpinned job was admitted onto Overflow while a Primary was eligible

vars == <<backendCaps, backendRole, thermal, reqCaps, pinned, placedOn, badCap, badThermal, badOverflow>>

ThermalStates == {"Healthy", "Warning", "Critical", "Overheat"}
RoleStates == {"Primary", "Overflow"}

TypeOK ==
    /\ backendCaps \in [Backends -> SUBSET Caps]
    /\ backendRole \in [Backends -> RoleStates]
    /\ thermal \in [Backends -> ThermalStates]
    /\ reqCaps \in [Jobs -> SUBSET Caps]
    /\ pinned \in [Jobs -> Backends \cup {"NONE"}]
    /\ placedOn \in [Jobs -> Backends \cup {"NONE"}]
    /\ badCap \in BOOLEAN
    /\ badThermal \in BOOLEAN
    /\ badOverflow \in BOOLEAN

Init ==
    /\ backendCaps \in [Backends -> SUBSET Caps]
    /\ backendRole = [b \in Backends |-> IF b = "worker-a" THEN "Primary" ELSE "Overflow"]
    /\ thermal \in [Backends -> ThermalStates]
    /\ reqCaps \in [Jobs -> SUBSET Caps]
    /\ pinned \in [Jobs -> Backends \cup {"NONE"}]
    /\ placedOn = [j \in Jobs |-> "NONE"]
    /\ badCap = FALSE
    /\ badThermal = FALSE
    /\ badOverflow = FALSE

PrimaryEligible(j) ==
    \E p \in Backends :
        /\ backendRole[p] = "Primary"
        /\ reqCaps[j] \subseteq backendCaps[p]
        /\ thermal[p] # "Overheat"

ThermalShift(b, next) ==
    /\ next \in ThermalStates
    /\ thermal' = [thermal EXCEPT ![b] = next]
    /\ UNCHANGED <<backendCaps, backendRole, reqCaps, pinned, placedOn, badCap, badThermal, badOverflow>>

Admit(j, b) ==
    /\ placedOn[j] = "NONE"
    /\ (pinned[j] = "NONE" \/ pinned[j] = b)
    /\ IF GUARD_CAPS THEN reqCaps[j] \subseteq backendCaps[b] ELSE TRUE
    /\ IF GUARD_THERMAL THEN (pinned[j] = b \/ thermal[b] # "Overheat") ELSE TRUE
    /\ IF GUARD_OVERFLOW THEN (pinned[j] = b \/ backendRole[b] = "Primary" \/ ~PrimaryEligible(j)) ELSE TRUE
    /\ placedOn' = [placedOn EXCEPT ![j] = b]
    /\ badCap' = (badCap \/ ~(reqCaps[j] \subseteq backendCaps[b]))
    /\ badThermal' = (badThermal \/ (pinned[j] # b /\ thermal[b] = "Overheat"))
    /\ badOverflow' = (badOverflow \/ (pinned[j] # b /\ backendRole[b] = "Overflow" /\ PrimaryEligible(j)))
    /\ UNCHANGED <<backendCaps, backendRole, thermal, reqCaps, pinned>>

Finish(j) ==
    /\ placedOn[j] # "NONE"
    /\ placedOn' = [placedOn EXCEPT ![j] = "NONE"]
    /\ UNCHANGED <<backendCaps, backendRole, thermal, reqCaps, pinned, badCap, badThermal, badOverflow>>

Next ==
    \/ \E b \in Backends, t \in ThermalStates : ThermalShift(b, t)
    \/ \E j \in Jobs, b \in Backends : Admit(j, b)
    \/ \E j \in Jobs : Finish(j)

Spec == Init /\ [][Next]_vars

\* ---- Safety Invariants ----

CapabilitiesEnforced == ~badCap
ThermalHeadroomEnforced == ~badThermal
OverflowTierEnforced == ~badOverflow
PinnedRespected ==
    \A j \in Jobs : (placedOn[j] # "NONE" /\ pinned[j] # "NONE") => placedOn[j] = pinned[j]

Safety ==
    /\ TypeOK
    /\ CapabilitiesEnforced
    /\ ThermalHeadroomEnforced
    /\ OverflowTierEnforced
    /\ PinnedRespected

=============================================================================
