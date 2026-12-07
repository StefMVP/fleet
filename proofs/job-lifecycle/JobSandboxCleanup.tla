---- MODULE JobSandboxCleanup ----
EXTENDS Naturals

CONSTANTS Tasks, AllowErrorLeak, AllowPoisonSample

VARIABLES
    taskState,      \* [Tasks -> {"Queued", "Starting", "Running", "Stopping", "Succeeded", "Failed", "Cancelled"}]
    sandboxExists,  \* [Tasks -> BOOLEAN]
    poisonedSample  \* BOOLEAN

vars == <<taskState, sandboxExists, poisonedSample>>

Terminal == {"Succeeded", "Failed", "Cancelled"}

Init ==
    /\ taskState = [t \in Tasks |-> "Queued"]
    /\ sandboxExists = [t \in Tasks |-> FALSE]
    /\ poisonedSample = FALSE

Start(t) ==
    /\ taskState[t] = "Queued"
    /\ taskState' = [taskState EXCEPT ![t] = "Starting"]
    /\ sandboxExists' = [sandboxExists EXCEPT ![t] = TRUE]
    /\ UNCHANGED poisonedSample

EnterRunning(t) ==
    /\ taskState[t] = "Starting"
    /\ sandboxExists[t]
    /\ taskState' = [taskState EXCEPT ![t] = "Running"]
    /\ UNCHANGED <<sandboxExists, poisonedSample>>

FinishMeasured(t) ==
    /\ taskState[t] = "Running"
    /\ taskState' = [taskState EXCEPT ![t] = "Succeeded"]
    /\ sandboxExists' = [sandboxExists EXCEPT ![t] = FALSE]
    /\ UNCHANGED poisonedSample

FinishUnmeasuredNonOom(t) ==
    /\ taskState[t] = "Running"
    /\ taskState' = [taskState EXCEPT ![t] = "Failed"]
    /\ sandboxExists' = [sandboxExists EXCEPT ![t] = FALSE]
    /\ poisonedSample' = IF AllowPoisonSample THEN TRUE ELSE poisonedSample

ProviderRunError(t) ==
    /\ taskState[t] = "Running"
    /\ IF AllowErrorLeak
       THEN /\ taskState' = [taskState EXCEPT ![t] = "Failed"]
            /\ UNCHANGED <<sandboxExists, poisonedSample>>
       ELSE /\ taskState' = [taskState EXCEPT ![t] = "Failed"]
            /\ sandboxExists' = [sandboxExists EXCEPT ![t] = FALSE]
            /\ UNCHANGED poisonedSample

DaemonCrashAndRecover(t) ==
    /\ taskState[t] \in {"Starting", "Running", "Stopping"}
    /\ taskState' = [taskState EXCEPT ![t] = IF taskState[t] = "Stopping" THEN "Cancelled" ELSE "Queued"]
    /\ sandboxExists' = [sandboxExists EXCEPT ![t] = FALSE]
    /\ UNCHANGED poisonedSample

Next ==
    \E t \in Tasks :
        \/ Start(t)
        \/ EnterRunning(t)
        \/ FinishMeasured(t)
        \/ FinishUnmeasuredNonOom(t)
        \/ ProviderRunError(t)
        \/ DaemonCrashAndRecover(t)

Spec == Init /\ [][Next]_vars

\* Invariant 1: No terminal task may ever leave a leaked sandbox behind.
NoLeakedSandbox ==
    \A t \in Tasks : taskState[t] \in Terminal => ~sandboxExists[t]

\* Invariant 2: Unmeasured non-OOM failures must never poison auto-sizing samples.
NoPoisonedSample == ~poisonedSample

====
