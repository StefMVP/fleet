------------------------- MODULE SchedulerAdmission -------------------------
EXTENDS Naturals, FiniteSets

CONSTANTS
    Backends,       \* e.g. {"worker-a", "worker-b"}
    Jobs,           \* e.g. {"j1", "j2"}
    Caps,           \* e.g. {"docker", "gpu"}
    GUARD_CAPS,     \* Mutant toggle: FALSE omits capability admission check
    GUARD_THERMAL   \* Mutant toggle: FALSE omits thermal headroom <= 5C cutoff

VARIABLES
    backendCaps,    \* [Backends -> SUBSET Caps]
    thermal,        \* [Backends -> {"Healthy", "Warning", "Critical", "Overheat"}]
    reqCaps,        \* [Jobs -> SUBSET Caps]
    pinned,         \* [Jobs -> Backends \cup {"NONE"}]
    placedOn,       \* [Jobs -> Backends \cup {"NONE"}]
    badCap,         \* TRUE if a job was admitted onto a backend missing required capabilities
    badThermal      \* TRUE if an unpinned job was admitted onto an Overheat backend

vars == <<backendCaps, thermal, reqCaps, pinned, placedOn, badCap, badThermal>>

ThermalStates == {"Healthy", "Warning", "Critical", "Overheat"}

TypeOK ==
    /\ backendCaps \in [Backends -> SUBSET Caps]
    /\ thermal \in [Backends -> ThermalStates]
    /\ reqCaps \in [Jobs -> SUBSET Caps]
    /\ pinned \in [Jobs -> Backends \cup {"NONE"}]
    /\ placedOn \in [Jobs -> Backends \cup {"NONE"}]
    /\ badCap \in BOOLEAN
    /\ badThermal \in BOOLEAN

Init ==
    /\ backendCaps \in [Backends -> SUBSET Caps]
    /\ thermal \in [Backends -> ThermalStates]
    /\ reqCaps \in [Jobs -> SUBSET Caps]
    /\ pinned \in [Jobs -> Backends \cup {"NONE"}]
    /\ placedOn = [j \in Jobs |-> "NONE"]
    /\ badCap = FALSE
    /\ badThermal = FALSE

ThermalShift(b, next) ==
    /\ next \in ThermalStates
    /\ thermal' = [thermal EXCEPT ![b] = next]
    /\ UNCHANGED <<backendCaps, reqCaps, pinned, placedOn, badCap, badThermal>>

Admit(j, b) ==
    /\ placedOn[j] = "NONE"
    /\ (pinned[j] = "NONE" \/ pinned[j] = b)
    /\ IF GUARD_CAPS THEN reqCaps[j] \subseteq backendCaps[b] ELSE TRUE
    /\ IF GUARD_THERMAL THEN (pinned[j] = b \/ thermal[b] # "Overheat") ELSE TRUE
    /\ placedOn' = [placedOn EXCEPT ![j] = b]
    /\ badCap' = (badCap \/ ~(reqCaps[j] \subseteq backendCaps[b]))
    /\ badThermal' = (badThermal \/ (pinned[j] # b /\ thermal[b] = "Overheat"))
    /\ UNCHANGED <<backendCaps, thermal, reqCaps, pinned>>

Finish(j) ==
    /\ placedOn[j] # "NONE"
    /\ placedOn' = [placedOn EXCEPT ![j] = "NONE"]
    /\ UNCHANGED <<backendCaps, thermal, reqCaps, pinned, badCap, badThermal>>

Next ==
    \/ \E b \in Backends, t \in ThermalStates : ThermalShift(b, t)
    \/ \E j \in Jobs, b \in Backends : Admit(j, b)
    \/ \E j \in Jobs : Finish(j)

Spec == Init /\ [][Next]_vars

\* ---- Safety Invariants ----

CapabilitiesEnforced == ~badCap
ThermalHeadroomEnforced == ~badThermal
PinnedRespected ==
    \A j \in Jobs : (placedOn[j] # "NONE" /\ pinned[j] # "NONE") => placedOn[j] = pinned[j]

Safety ==
    /\ TypeOK
    /\ CapabilitiesEnforced
    /\ ThermalHeadroomEnforced
    /\ PinnedRespected

=============================================================================
