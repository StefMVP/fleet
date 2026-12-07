--------------------------- MODULE SessionAttachment ---------------------------
EXTENDS Naturals, FiniteSets

CONSTANTS
    Workers,           \* Set of worker IDs (e.g. {"w1", "w2", "w3"})
    Spaces,            \* Set of valid Herdr space IDs (e.g. {"sp1", "sp2"})
    ALLOW_NO_SPACE,    \* Mutant toggle: TRUE allows spawning without herdr.space label
    SKIP_VERIFY,       \* Mutant toggle: TRUE allows returning Ready without verifying tab mount
    DAEMON_AUTO_REPAIR \* Mutant toggle: FALSE omits daemon-tick orphan reconciliation

VARIABLES
    phase,             \* [Workers -> {"Init", "Spawned", "Ready", "Orphan"}]
    targetSpace,       \* [Workers -> Spaces]
    spaceLabel,        \* [Workers -> Spaces \cup {"NONE"}]
    tabSpace,          \* [Workers -> Spaces \cup {"NONE"}]
    tabNamed,          \* [Workers -> BOOLEAN]
    tabCount,          \* [Workers -> Nat] (number of tabs created for this worker)
    orphanSurvivedTick \* TRUE if a daemon reconcile tick ran while an Orphan remained unattached

vars == <<phase, targetSpace, spaceLabel, tabSpace, tabNamed, tabCount, orphanSurvivedTick>>

TypeOK ==
    /\ phase \in [Workers -> {"Init", "Spawned", "Ready", "Orphan"}]
    /\ targetSpace \in [Workers -> Spaces]
    /\ spaceLabel \in [Workers -> Spaces \cup {"NONE"}]
    /\ tabSpace \in [Workers -> Spaces \cup {"NONE"}]
    /\ tabNamed \in [Workers -> BOOLEAN]
    /\ tabCount \in [Workers -> 0..2]
    /\ orphanSurvivedTick \in BOOLEAN

Init ==
    /\ phase = [w \in Workers |-> "Init"]
    /\ targetSpace \in [Workers -> Spaces]
    /\ spaceLabel = [w \in Workers |-> "NONE"]
    /\ tabSpace = [w \in Workers |-> "NONE"]
    /\ tabNamed = [w \in Workers |-> FALSE]
    /\ tabCount = [w \in Workers |-> 0]
    /\ orphanSurvivedTick = FALSE

\* Normal `fleet spawn`: creates terminal with herdr.space=targetSpace.
SpawnVisible(w) ==
    /\ phase[w] = "Init"
    /\ phase' = [phase EXCEPT ![w] = "Spawned"]
    /\ spaceLabel' = [spaceLabel EXCEPT ![w] = targetSpace[w]]
    /\ UNCHANGED <<targetSpace, tabSpace, tabNamed, tabCount, orphanSurvivedTick>>

\* Mutant / raw `hc run` path without herdr.space label.
SpawnWithoutLabel(w) ==
    /\ ALLOW_NO_SPACE
    /\ phase[w] = "Init"
    /\ phase' = [phase EXCEPT ![w] = "Spawned"]
    /\ UNCHANGED <<targetSpace, spaceLabel, tabSpace, tabNamed, tabCount, orphanSurvivedTick>>

\* An external raw `hc run` child exists as an orphan awaiting daemon reconcile / `fleet attach --orphans`.
ExternalOrphanAppears(w) ==
    /\ phase[w] = "Init"
    /\ phase' = [phase EXCEPT ![w] = "Orphan"]
    /\ UNCHANGED <<targetSpace, spaceLabel, tabSpace, tabNamed, tabCount, orphanSurvivedTick>>

\* Herdr app observes `herdr.space` and mounts one tab in that space (idempotent).
AppMountTab(w) ==
    /\ spaceLabel[w] \in Spaces
    /\ tabSpace[w] = "NONE"
    /\ tabSpace' = [tabSpace EXCEPT ![w] = spaceLabel[w]]
    /\ tabCount' = [tabCount EXCEPT ![w] = @ + 1]
    /\ UNCHANGED <<phase, targetSpace, spaceLabel, tabNamed, orphanSurvivedTick>>

\* `verify_and_name_attachment`: requires spaceLabel = targetSpace AND tab mounted, then renames tab.
VerifyAndMarkReady(w) ==
    /\ phase[w] = "Spawned"
    /\ IF SKIP_VERIFY THEN
           /\ phase' = [phase EXCEPT ![w] = "Ready"]
           /\ UNCHANGED <<targetSpace, spaceLabel, tabSpace, tabNamed, tabCount, orphanSurvivedTick>>
       ELSE
           /\ spaceLabel[w] = targetSpace[w]
           /\ tabSpace[w] = targetSpace[w]
           /\ tabNamed' = [tabNamed EXCEPT ![w] = TRUE]
           /\ phase' = [phase EXCEPT ![w] = "Ready"]
           /\ UNCHANGED <<targetSpace, spaceLabel, tabSpace, tabCount, orphanSurvivedTick>>

\* `verify_and_name_attachment` / `fleet attach --orphans` repairs missing herdr.space label.
RepairAttachLabel(w) ==
    /\ phase[w] \in {"Orphan", "Spawned"}
    /\ spaceLabel[w] = "NONE"
    /\ spaceLabel' = [spaceLabel EXCEPT ![w] = targetSpace[w]]
    /\ phase' = [phase EXCEPT ![w] = "Spawned"]
    /\ UNCHANGED <<targetSpace, tabSpace, tabNamed, tabCount, orphanSurvivedTick>>

\* `fleet serve` daemon tick reconciles every live Orphan child into its ancestor's space.
DaemonReconcileTick ==
    /\ \E w \in Workers : phase[w] = "Orphan"
    /\ IF DAEMON_AUTO_REPAIR THEN
           /\ spaceLabel' = [w \in Workers |-> IF phase[w] = "Orphan" THEN targetSpace[w] ELSE spaceLabel[w]]
           /\ phase' = [w \in Workers |-> IF phase[w] = "Orphan" THEN "Spawned" ELSE phase[w]]
           /\ UNCHANGED <<targetSpace, tabSpace, tabNamed, tabCount, orphanSurvivedTick>>
       ELSE
           /\ orphanSurvivedTick' = TRUE
           /\ UNCHANGED <<phase, targetSpace, spaceLabel, tabSpace, tabNamed, tabCount>>

\* Re-running `fleet attach` on an already Ready worker is idempotent (no duplicate tab).
IdempotentReattach(w) ==
    /\ phase[w] = "Ready"
    /\ spaceLabel[w] = targetSpace[w]
    /\ tabSpace[w] = targetSpace[w]
    /\ UNCHANGED vars

Next ==
    \/ DaemonReconcileTick
    \/ \E w \in Workers :
        \/ SpawnVisible(w)
        \/ SpawnWithoutLabel(w)
        \/ ExternalOrphanAppears(w)
        \/ AppMountTab(w)
        \/ VerifyAndMarkReady(w)
        \/ RepairAttachLabel(w)
        \/ IdempotentReattach(w)

Spec == Init /\ [][Next]_vars

\* ---- Safety Invariants ----

\* 1. Every Ready worker MUST be labeled with its targetSpace, mounted in a tab of that space,
\*    and have a human-readable tab name.
ReadyAlwaysAttachedAndNamed ==
    \A w \in Workers :
        phase[w] = "Ready" =>
            /\ spaceLabel[w] = targetSpace[w]
            /\ tabSpace[w] = targetSpace[w]
            /\ tabNamed[w] = TRUE

\* 2. No duplicate tabs are ever created for one worker.
NoDuplicateTabs ==
    \A w \in Workers : tabCount[w] <= 1

\* 3. A worker spawned without SKIP_VERIFY or ALLOW_NO_SPACE never gets stuck in Spawned without label.
NoUnlabeledSpawned ==
    \A w \in Workers :
        phase[w] = "Spawned" => spaceLabel[w] = targetSpace[w]

\* 4. No orphan child survives a `fleet serve` daemon reconcile tick unattached.
NoOrphanSurvivesDaemonTick == ~orphanSurvivedTick

Safety ==
    /\ TypeOK
    /\ ReadyAlwaysAttachedAndNamed
    /\ NoDuplicateTabs
    /\ NoUnlabeledSpawned
    /\ NoOrphanSurvivesDaemonTick

=============================================================================
