--------------------------- MODULE SessionAttachment ---------------------------
EXTENDS Naturals, FiniteSets

CONSTANTS
    Workers,                 \* Set of worker IDs (e.g. {"w1", "w2"})
    Spaces,                  \* Set of valid Herdr space IDs (e.g. {"sp1", "sp2"})
    ALLOW_NO_SPACE,          \* Mutant toggle: TRUE allows spawning without herdr.space label
    SKIP_VERIFY,             \* Mutant toggle: TRUE allows returning Ready without verifying tab mount
    DAEMON_AUTO_REPAIR,      \* Mutant toggle: FALSE omits daemon-tick orphan reconciliation
    SKIP_PRE_TRUST,          \* Mutant toggle: TRUE skips pre-launch workspace trust preparation
    SKIP_READINESS_CHECK,    \* Mutant toggle: TRUE allows marking Ready when BlockedPrompt or Exited
    TREAT_LABELED_AS_MOUNTED \* Mutant toggle: TRUE treats LabeledUnmounted as attached in daemon reconcile

VARIABLES
    phase,             \* [Workers -> {"Init", "Spawned", "BlockedPrompt", "Ready", "Exited", "Orphan", "LabeledUnmounted"}]
    targetSpace,       \* [Workers -> Spaces]
    spaceLabel,        \* [Workers -> Spaces \cup {"NONE"}]
    tabSpace,          \* [Workers -> Spaces \cup {"NONE"}]
    tabNamed,          \* [Workers -> BOOLEAN]
    tabCount,          \* [Workers -> Nat] (number of tabs created for this worker)
    trustState,        \* [Workers -> {"Untrusted", "Trusted"}]
    orphanSurvivedTick \* TRUE if a daemon reconcile tick ran while an Orphan or LabeledUnmounted survived

vars == <<phase, targetSpace, spaceLabel, tabSpace, tabNamed, tabCount, trustState, orphanSurvivedTick>>

TypeOK ==
    /\ phase \in [Workers -> {"Init", "Spawned", "BlockedPrompt", "Ready", "Exited", "Orphan", "LabeledUnmounted"}]
    /\ targetSpace \in [Workers -> Spaces]
    /\ spaceLabel \in [Workers -> Spaces \cup {"NONE"}]
    /\ tabSpace \in [Workers -> Spaces \cup {"NONE"}]
    /\ tabNamed \in [Workers -> BOOLEAN]
    /\ tabCount \in [Workers -> 0..2]
    /\ trustState \in [Workers -> {"Untrusted", "Trusted"}]
    /\ orphanSurvivedTick \in BOOLEAN

Init ==
    /\ phase = [w \in Workers |-> "Init"]
    /\ targetSpace \in [Workers -> Spaces]
    /\ spaceLabel = [w \in Workers |-> "NONE"]
    /\ tabSpace = [w \in Workers |-> "NONE"]
    /\ tabNamed = [w \in Workers |-> FALSE]
    /\ tabCount = [w \in Workers |-> 0]
    /\ trustState = [w \in Workers |-> "Untrusted"]
    /\ orphanSurvivedTick = FALSE

\* Pre-launch trust preparation (`prepare_workspace_trust`) records & read-back verifies trust.
PrepareTrust(w) ==
    /\ phase[w] = "Init"
    /\ trustState[w] = "Untrusted"
    /\ trustState' = [trustState EXCEPT ![w] = "Trusted"]
    /\ UNCHANGED <<phase, targetSpace, spaceLabel, tabSpace, tabNamed, tabCount, orphanSurvivedTick>>

\* Normal `fleet spawn`: requires pre-trust (unless mutant SKIP_PRE_TRUST) and sets herdr.space=targetSpace.
SpawnVisible(w) ==
    /\ phase[w] = "Init"
    /\ (trustState[w] = "Trusted" \/ SKIP_PRE_TRUST)
    /\ spaceLabel' = [spaceLabel EXCEPT ![w] = targetSpace[w]]
    /\ phase' = [phase EXCEPT ![w] = IF trustState[w] = "Trusted" THEN "Spawned" ELSE "BlockedPrompt"]
    /\ UNCHANGED <<targetSpace, tabSpace, tabNamed, tabCount, trustState, orphanSurvivedTick>>

\* Mutant / raw `hc run` path without herdr.space label.
SpawnWithoutLabel(w) ==
    /\ ALLOW_NO_SPACE
    /\ phase[w] = "Init"
    /\ phase' = [phase EXCEPT ![w] = "Spawned"]
    /\ trustState' = [trustState EXCEPT ![w] = "Trusted"]
    /\ UNCHANGED <<targetSpace, spaceLabel, tabSpace, tabNamed, tabCount, orphanSurvivedTick>>

\* An external raw `hc run` child exists as an unlabeled orphan awaiting daemon reconcile.
ExternalOrphanAppears(w) ==
    /\ phase[w] = "Init"
    /\ phase' = [phase EXCEPT ![w] = "Orphan"]
    /\ trustState' = [trustState EXCEPT ![w] = "Trusted"]
    /\ UNCHANGED <<targetSpace, spaceLabel, tabSpace, tabNamed, tabCount, orphanSurvivedTick>>

\* A terminal carries `herdr.space=targetSpace` but has no mounted tab (e.g. app restart or missed label).
LabeledUnmountedAppears(w) ==
    /\ phase[w] = "Init"
    /\ phase' = [phase EXCEPT ![w] = "LabeledUnmounted"]
    /\ spaceLabel' = [spaceLabel EXCEPT ![w] = targetSpace[w]]
    /\ trustState' = [trustState EXCEPT ![w] = "Trusted"]
    /\ UNCHANGED <<targetSpace, tabSpace, tabNamed, tabCount, orphanSurvivedTick>>

\* Herdr app observes `herdr.space` on a live Spawned/BlockedPrompt worker and mounts one tab (idempotent).
AppMountTab(w) ==
    /\ phase[w] \in {"Spawned", "BlockedPrompt"}
    /\ spaceLabel[w] \in Spaces
    /\ tabSpace[w] = "NONE"
    /\ tabSpace' = [tabSpace EXCEPT ![w] = spaceLabel[w]]
    /\ tabCount' = [tabCount EXCEPT ![w] = @ + 1]
    /\ UNCHANGED <<phase, targetSpace, spaceLabel, tabNamed, trustState, orphanSurvivedTick>>

\* A Spawned or BlockedPrompt worker can crash/exit early (e.g. Enter sent to "No, exit");
\* Herdr closes its tab on exit.
EarlyExit(w) ==
    /\ phase[w] \in {"Spawned", "BlockedPrompt"}
    /\ phase' = [phase EXCEPT ![w] = "Exited"]
    /\ tabSpace' = [tabSpace EXCEPT ![w] = "NONE"]
    /\ tabNamed' = [tabNamed EXCEPT ![w] = FALSE]
    /\ UNCHANGED <<targetSpace, spaceLabel, tabCount, trustState, orphanSurvivedTick>>

\* `verify_and_name_attachment` + `verify_startup_readiness`:
\* Requires live Spawned (not BlockedPrompt/Exited), trusted, labeled, mounted in targetSpace, and named.
VerifyAndMarkReady(w) ==
    \/ /\ phase[w] = "Spawned"
       /\ IF SKIP_VERIFY THEN
              /\ phase' = [phase EXCEPT ![w] = "Ready"]
              /\ UNCHANGED <<targetSpace, spaceLabel, tabSpace, tabNamed, tabCount, trustState, orphanSurvivedTick>>
          ELSE
              /\ spaceLabel[w] = targetSpace[w]
              /\ tabSpace[w] = targetSpace[w]
              /\ trustState[w] = "Trusted"
              /\ tabNamed' = [tabNamed EXCEPT ![w] = TRUE]
              /\ phase' = [phase EXCEPT ![w] = "Ready"]
              /\ UNCHANGED <<targetSpace, spaceLabel, tabSpace, tabCount, trustState, orphanSurvivedTick>>
    \/ \* Mutant path: skipping startup readiness check marks a BlockedPrompt or Exited worker Ready!
       /\ SKIP_READINESS_CHECK
       /\ phase[w] \in {"BlockedPrompt", "Exited"}
       /\ phase' = [phase EXCEPT ![w] = "Ready"]
       /\ tabNamed' = [tabNamed EXCEPT ![w] = TRUE]
       /\ UNCHANGED <<targetSpace, spaceLabel, tabSpace, tabCount, trustState, orphanSurvivedTick>>

\* `verify_and_name_attachment` / `fleet attach` repairs missing or unmounted herdr.space label.
RepairAttachLabel(w) ==
    /\ phase[w] \in {"Orphan", "Spawned", "LabeledUnmounted"}
    /\ tabSpace[w] = "NONE"
    /\ spaceLabel' = [spaceLabel EXCEPT ![w] = targetSpace[w]]
    /\ phase' = [phase EXCEPT ![w] = "Spawned"]
    /\ UNCHANGED <<targetSpace, tabSpace, tabNamed, tabCount, trustState, orphanSurvivedTick>>

\* `fleet serve` daemon tick reconciles every live unmounted child (`Orphan` AND `LabeledUnmounted`).
NeedsDaemonRepair(w) ==
    phase[w] = "Orphan" \/ (~TREAT_LABELED_AS_MOUNTED /\ phase[w] = "LabeledUnmounted")

AnyUnmountedLiveChild ==
    \E w \in Workers : phase[w] \in {"Orphan", "LabeledUnmounted"}

DaemonReconcileTick ==
    /\ AnyUnmountedLiveChild
    /\ IF DAEMON_AUTO_REPAIR THEN
           /\ spaceLabel' = [w \in Workers |-> IF NeedsDaemonRepair(w) THEN targetSpace[w] ELSE spaceLabel[w]]
           /\ phase' = [w \in Workers |-> IF NeedsDaemonRepair(w) THEN "Spawned" ELSE phase[w]]
           /\ orphanSurvivedTick' = (\E w \in Workers : phase[w] \in {"Orphan", "LabeledUnmounted"} /\ ~NeedsDaemonRepair(w))
           /\ UNCHANGED <<targetSpace, tabSpace, tabNamed, tabCount, trustState>>
       ELSE
           /\ orphanSurvivedTick' = TRUE
           /\ UNCHANGED <<phase, targetSpace, spaceLabel, tabSpace, tabNamed, tabCount, trustState>>

\* Re-running `fleet attach` on an already Ready worker is idempotent (no duplicate tab).
IdempotentReattach(w) ==
    /\ phase[w] = "Ready"
    /\ spaceLabel[w] = targetSpace[w]
    /\ tabSpace[w] = targetSpace[w]
    /\ UNCHANGED vars

Next ==
    \/ DaemonReconcileTick
    \/ \E w \in Workers :
        \/ PrepareTrust(w)
        \/ SpawnVisible(w)
        \/ SpawnWithoutLabel(w)
        \/ ExternalOrphanAppears(w)
        \/ LabeledUnmountedAppears(w)
        \/ AppMountTab(w)
        \/ EarlyExit(w)
        \/ VerifyAndMarkReady(w)
        \/ RepairAttachLabel(w)
        \/ IdempotentReattach(w)

Spec == Init /\ [][Next]_vars

\* ---- Safety Invariants ----

\* 1. Every Ready worker MUST be trusted, labeled with its targetSpace, mounted in a tab of that space,
\*    and have a human-readable tab name.
ReadyAlwaysTrustedAttachedAndNamed ==
    \A w \in Workers :
        phase[w] = "Ready" =>
            /\ trustState[w] = "Trusted"
            /\ spaceLabel[w] = targetSpace[w]
            /\ tabSpace[w] = targetSpace[w]
            /\ tabNamed[w] = TRUE

\* 2. No duplicate tabs are ever created for one worker.
NoDuplicateTabs ==
    \A w \in Workers : tabCount[w] <= 1

\* 3. A worker spawned without ALLOW_NO_SPACE never enters Spawned without its target space label.
NoUnlabeledSpawned ==
    \A w \in Workers :
        phase[w] = "Spawned" => spaceLabel[w] = targetSpace[w]

\* 4. No worker ever stalls in BlockedPrompt when pre-trust is enforced.
NoBlockedPromptWhenPreTrustEnabled ==
    \A w \in Workers : phase[w] /= "BlockedPrompt"

\* 5. No unmounted live child (neither Orphan nor LabeledUnmounted) survives a daemon reconcile tick.
NoUnmountedChildSurvivesDaemonTick == ~orphanSurvivedTick

Safety ==
    /\ TypeOK
    /\ ReadyAlwaysTrustedAttachedAndNamed
    /\ NoDuplicateTabs
    /\ NoUnlabeledSpawned
    /\ NoBlockedPromptWhenPreTrustEnabled
    /\ NoUnmountedChildSurvivesDaemonTick

=============================================================================
