---- MODULE DispatchAttemptFencing ----
EXTENDS Naturals, FiniteSets

CONSTANTS MaxAttempts, EnforceFence

VARIABLES
    state,          \* "running" | "blocked" | "finished" | "delivered" | "dropped"
    attempt,        \* current authoritative monotonic attempt id
    epoch,          \* current authoritative monotonic lease epoch
    workers,        \* set of [att |-> a, ep |-> e] tokens held by live or zombie workers
    lastWriterAtt,  \* attempt id of last accepted progress/transition writer
    lastWriterEp,   \* lease epoch of last accepted progress/transition writer
    staleWriteSeen  \* TRUE if a stale worker ever mutated state

vars == <<state, attempt, epoch, workers, lastWriterAtt, lastWriterEp, staleWriteSeen>>

Init ==
    /\ state = "running"
    /\ attempt = 1
    /\ epoch = 1
    /\ workers = {[att |-> 1, ep |-> 1]}
    /\ lastWriterAtt = 1
    /\ lastWriterEp = 1
    /\ staleWriteSeen = FALSE

\* Handoff, migration, or reopen bumps attempt & epoch monotonically.
\* The old worker token remains in `workers` (simulating a zombie/delayed worker).
StartNextAttempt ==
    /\ attempt < MaxAttempts
    /\ state \in {"running", "blocked", "finished"}
    /\ attempt' = attempt + 1
    /\ epoch' = epoch + 1
    /\ state' = "running"
    /\ workers' = workers \union {[att |-> attempt + 1, ep |-> epoch + 1]}
    /\ UNCHANGED <<lastWriterAtt, lastWriterEp, staleWriteSeen>>

\* Any worker (current or stale) attempts to record progress.
RecordProgress(w) ==
    /\ w \in workers
    /\ state \in {"running", "blocked", "finished"}
    /\ IF EnforceFence THEN (w.att = attempt /\ w.ep = epoch) ELSE TRUE
    /\ lastWriterAtt' = w.att
    /\ lastWriterEp' = w.ep
    /\ staleWriteSeen' = (staleWriteSeen \/ w.att < attempt \/ w.ep < epoch)
    /\ UNCHANGED <<state, attempt, epoch, workers>>

\* Any worker attempts to finish or deliver the job.
CompleteJob(w, target) ==
    /\ w \in workers
    /\ target \in {"finished", "delivered"}
    /\ state \in {"running", "finished"}
    /\ IF EnforceFence THEN (w.att = attempt /\ w.ep = epoch) ELSE TRUE
    /\ state' = target
    /\ lastWriterAtt' = w.att
    /\ lastWriterEp' = w.ep
    /\ staleWriteSeen' = (staleWriteSeen \/ w.att < attempt \/ w.ep < epoch)
    /\ UNCHANGED <<attempt, epoch, workers>>

Next ==
    \/ StartNextAttempt
    \/ \E w \in workers : RecordProgress(w)
    \/ \E w \in workers, t \in {"finished", "delivered"} : CompleteJob(w, t)

Spec == Init /\ [][Next]_vars

\* SAFETY INVARIANT: A stale worker can NEVER mutate state or record progress.
NoStaleWrite == ~staleWriteSeen

\* SAFETY INVARIANT: Monotonicity of attempt and epoch.
MonotonicFence == attempt >= 1 /\ epoch >= attempt

====
