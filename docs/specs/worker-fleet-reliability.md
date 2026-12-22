# Worker fleet reliability spec (Packet 2, #1423 → PR #1436)

Status: D3 APPROVED by Rizky 2026-12-15. Revised after Astra reviews
(round 1 correctness 87/readiness 78 B1–B5/P1.1–P1.8; round 2
correctness 93/readiness 87, residual R1–R3 + P1-A–P1-F; round 3
correctness 96/readiness 92; round 4 correctness 97/readiness 94,
residual P0 R2 reserved-ledger invariant closed below; round 5
correctness 98/readiness 96, residual P0 runtime bound reduction
closed below; R3 scope-matched revalidation closed in round 3).
Local drafting only; based on PR #1436 head `a7c15f45` (pre-P0-merge
master — rebase onto current master `232cf5eb` or later and revalidate
gap analysis before implementation). No behavior in this document is
implemented by writing it. Trusted-code runtime: reliability controls,
not a sandbox guarantee. Push/merge are separate gates.

## D3 decision (approved)

**Per-worker isolation by default; fleet-wide fail-closed only for
shared-integrity failure.** One quarantined worker must not fail health
readiness or admission for healthy workers. Drain window default 10s
(configurable). No automatic cross-worker retry. Fresh replacement with
empty worker-local state. Health/load separation (B1 amendment): a fleet
whose healthy workers are all saturated is health-ready but rejects
admission with typed `saturated` rejection — saturation is load, not
health failure. Alternatives rejected: any-quarantined fleet failure
(current #1436, wastes healthy capacity) and silent retry-to-another-
worker (duplicate side effects, poison-pill cascade).

## Definitions

- Worker: one engine thread + its QuickJS runtime + bounded job queue +
  request-slot pool. Per-worker JS state is **not shared**: module-level
  state, caches, and counters exist once per worker and may diverge.
  Handlers must not assume cross-request affinity or consistency; shared
  state belongs in external stores (DB/cache). Round-robin: no affinity.
- Worker identity is generation-fenced (B4):
  `WorkerIdentity = (worker_index, generation)`,
  `InvocationOwner = (worker_index, generation, invocation_id)`.
  Generation increments on every replacement. Every completion,
  cancellation, slot release, and health event is bound to its origin
  generation; a stale generation may settle only its own accounting and
  must never release a replacement's slots, alter its health, or settle
  its invocations. Invocation ids are never reused within a process.
- Healthy worker: state `Ready` or `Saturated`.
- Admission-eligible worker: state `Ready` (healthy and below saturation
  high watermark). `Saturated` is healthy but not admission-eligible.
- Shared-integrity failure (R3): classification is by **integrity
  scope**, never by where first detected. Fleet latch: frozen
  pack/canonical artifact identity mismatch, shared schema/contract
  registry corruption, ownership-tracking contract violation, host bug
  affecting all workers identically, or integrity fault whose scope
  cannot be proven worker-local (fail closed until trusted
  revalidation). Worker quarantine only: worker-local runtime
  corruption while canonical artifact identity is verified intact.
  A single worker's poison, OOM, deadline, or handler fault is not
  shared and never latches the fleet. Only a shared-integrity
  failure is a **latched fleet-level fault** (B5), not an
  aggregation of worker health; see fault containment below.

```text
fleet_ready       = !draining && !shared_integrity_latched
                    && healthy_workers > 0
admission_allowed = fleet_ready && eligible_workers > 0
```

## Worker state machine

| State | Healthy | Admission-eligible |
|---|---|---|
| Starting | no | no |
| Ready | yes | yes |
| Saturated | yes | no |
| Quarantined | no | no |
| Recovering | no | no |
| Draining | no | no |
| Stopped | no | no |

| From | Event | To | Admission |
|---|---|---|---|
| Starting | init + self-check ok | Ready | only after transition |
| Starting | init fail | Quarantined | never admitted |
| Ready | slot/queue high watermark reached | Saturated | skip; try next eligible |
| Saturated | at/below low watermark (P1.5) | Ready | resumes |
| Ready/Saturated | quarantine-class fault (P1.8) | Quarantined | stops at linearization point |
| Quarantined | replacement build begins | Recovering | none |
| Recovering | build + self-check ok | Ready (new generation) | only after Ready |
| Recovering | build/self-check fail | Quarantined (backoff, P1.4) | none |
| any non-Stopped | shutdown signal | Draining | no new admission fleet-wide |
| Draining | logical drain settled (B3) | Stopped | none |
| Recovering | shutdown | Draining (shutdown dominates) | none; recovery abandoned |

Illegal transitions are contract violations: log + shared-integrity
evaluation, never silently coerce. `Quarantined → Ready` directly is
illegal; recovery always passes `Recovering` with replacement +
self-check (P1.3). Self-check = load pack, verify artifact identity,
run trivial handler, verify slot/queue accounting at zero.

Saturation hysteresis (P1.5 defaults): enter `Saturated` when live
slots reach capacity **or** queue depth reaches its bound; leave only
when live slots ≤ floor(0.8 × capacity) **and** queue depth ≤
floor(0.8 × queue bound). No time-based flapping guard beyond the
watermark gap; transitions are counted in metrics.

## Admission and linearization (B2)

Admission is one logically atomic operation. It must linearize against
**all** of: fleet drain gate, shared-integrity latch, worker generation,
worker state, slot + queue capacity reservation, and invocation
ownership bind. No global mutex is mandated; any synchronization is
acceptable if the invariant is provable by the race tests below.
The drain gate is re-read live under the coordinator lock at
admit/start (never a caller-sampled boolean): a request that
sampled `false` before the flip but acquires the lock after it
refuses; a flip after the re-read linearizes after that decision
(in-flight work the drain waits on).

- Selection considers only eligible workers; round-robin cursor advances
  over the eligible set, never blindly over all workers.
- Admission coordinator scans and reserves against one consistent
  snapshot (P1-D): every rejection has a valid linearization point in
  that snapshot, so the reported reason is always supported by it.
  Bounded re-selection under churn must never report `saturated` or
  `no-eligible-worker` contradicted by the final snapshot; if attempts
  exhaust while the snapshot still shows eligible capacity, the
  coordinator re-scans once under snapshot consistency before rejecting
  with the reason that snapshot proves.
- Admission atomically **reserves one physical-ledger unit** in the
  same linearization as ownership bind (round-4 R2): reservation
  succeeds only if
  `aggregate_physical_live + aggregate_physical_reserved < aggregate_physical_bound`
  at that instant, and increments `aggregate_physical_reserved` by
  one. Check-then-reserve as separate steps is forbidden — concurrent
  admissions racing for the last unit produce exactly one reservation
  and typed `saturated`/`physical-capacity` rejection for the rest,
  with no overshoot and no leaked reservation from a failed bind
  (a bind that loses any other linearization releases its reservation
  in the same atomic step).
- If quarantine/drain/shared-integrity linearizes first, admission must
  not bind (re-select over remaining eligible, bounded attempts = fleet
  size; then bounded rejection). If admission linearizes first, the job
  is owned by that generation and follows queued/in-flight fate — never
  silently moved.
- `Queued → Running` is a second linearization point against
  quarantine: a queued job must not start after quarantine of its
  generation wins; it settles typed instead (below).
- No admission → immediate typed 503 + `Retry-After`, rejection counter
  by reason. No unbounded queueing waiting for recovery.

Rejection reason precedence (P1.6, deterministic under simultaneity):
`shared-integrity` > `draining` > `physical-capacity` (≥1
admission-eligible worker exists but the aggregate physical bound
has no headroom; reported as typed `saturated` with reason detail
`physical-capacity`) > `saturated` (healthy workers exist but all
saturated) > `no-eligible-worker` (zero healthy: all
quarantined/recovering/starting/stopped). `physical-capacity`
never masks `no-eligible-worker`: with zero eligible workers the
worker-state reason wins even if the bound is also exhausted.
Mixed quarantine+saturation with ≥1 healthy saturated worker
reports `saturated`; degraded counts in the readiness body still
show quarantined workers.

## Queued and in-flight fate

- `Queued → Running` converts the admission reservation to live
  (`aggregate_physical_reserved -= 1`, `aggregate_physical_live += 1`)
  atomically at the start linearization point — a transfer within the
  ledger, never a second charge, so committed total is unchanged by
  starting. A job that never starts never becomes live.
- Cancellation (or any terminal settlement) **before execution
  starts** releases the reservation exactly once
  (`aggregate_physical_reserved -= 1`), by the terminal-CAS owner
  bound to the origin generation; a racing start either linearizes
  first (reservation already converted, cancel then follows in-flight
  fate and releases only on physical return) or loses (no execution,
  reservation released once). No path releases both a reservation and
  a live unit for one invocation, and none releases neither.
- Queued (admitted, not started) on quarantined generation: settle
  exactly once, typed worker-unavailable, releasing its reservation
  exactly once as above. No automatic re-dispatch:
  side-effect safety is unknown at this layer. (Future opt-in
  idempotent-replay needs its own spec.)
- In-flight, graceful-severity quarantine (P1.8): may finish until its
  request deadline; result delivered only if it completes before
  teardown begins.
- In-flight, immediate-teardown severity or shared-integrity: abort /
  interrupt per B3 contract; unpublished results are suppressed (B5).
- Cancellation vs completion (P1.7): precedence applies only **before**
  the terminal CAS. Exactly one terminal outcome linearizes; it is then
  immutable — cancellation cannot overturn a linearized success, and a
  late completion cannot overturn a linearized cancellation.
- Three distinct points (R1): **execution completion** (handler
  returned), **terminal settlement** (terminal CAS commits the logical
  outcome), **result publication** (response bytes committed to the
  client). Publication has its own linearization point against the
  shared-integrity latch: if publication linearizes first, the result
  is delivered and cannot be retracted; if the latch linearizes first,
  an unpublished result is suppressed and the client receives typed
  shared-integrity failure. Suppression never rewrites the committed
  terminal outcome: settlement stays as linearized (e.g. `Success`),
  delivery is recorded independently (`delivered` vs
  `suppressed_untrusted`), and metrics count both. A suppressed result
  is never resurrected by later revalidation; the invocation is over,
  the client must issue a new request.
- Logical slot release (R2): terminal settlement releases **logical**
  ownership exactly once, by the terminal transition owner, bound to
  the origin generation (B4). It does not release physical execution
  ownership (below).

## Precedence

`shutdown/drain > shared-integrity latch > quarantine > cancellation >
saturation > admission`, subject to P1.7 (nothing overturns a
linearized terminal outcome). Drain never reopens admission; quarantine
during drain does not extend the drain deadline; recovery during drain
is abandoned.

## Bounded shutdown contract (B3)

Three distinct guarantees; never conflate them:

1. **Logical settlement** (guaranteed, bounded): every invocation
   reaches exactly one terminal outcome within drain window +
   interruption budget. `pending == 0` proves only this.
2. **Execution interruption** (best-effort, bounded attempt): QuickJS
   interrupt handler is armed at drain expiry / immediate teardown;
   JS execution is expected to unwind at the next interrupt poll.
   Blocking host capabilities must carry their own deadlines and
   cancellation; a host call that cannot be cancelled is accounted as
   detached work owned by its generation until it returns.
3. **Physical termination** (not guaranteed by drain): worker thread
   joined and resources reclaimed only after the thread actually
   exits. Resources still used by a live generation are never
   reclaimed, freed, or reused.

Runtime teardown is bounded separately from all three: after the
host drain, engine mutex acquisition and worker join share one
teardown deadline (2s fleet-wide). A worker not exited by then is
reported explicitly as incomplete teardown
(`engineTeardown.incompleteWorkers` in `shutdown.complete`), its
thread is detached and never re-joined, the process exits without
unwinding into unbounded joins, and its physical charge stays on
the books — logical settlement is never equated with worker exit,
and physical accounting is never released early. The worker join
itself runs on a separate joiner thread with a bounded channel
wait: `is_finished()` can precede thread-local destructor
completion, so joining on the teardown caller could still block
past the deadline; on expiry the joiner and worker detach and
teardown reports incomplete.

Connection cleanup is a fourth separate fact: aborting straggler
connections at the force boundary runs their cleanup drops on
Tokio worker tasks, and the host reap wait is capped by an
absolute reap deadline (force deadline + `FORCE_REAP_BUDGET`,
fixed before the abort). Only joins proven at or before that
deadline are accounted, on EVERY join path — the serving loop's
join arm at the serving→drain transition (the serving select is
biased so the shutdown signal wins reliably when signal and join
are both ready, and a transition join is rechecked against the
published cutoff), the drain select arm, the deadline
`try_join_next` sweep, and the post-abort reaper share one
classification: cleanup finishing late, or the
serve/reap futures only resuming after the deadline (result and
timer both already ready), can never retroactively complete the
reap, and an empty connection set after such a late observation
proves nothing. An abnormal cleanup failure actually observed
is preserved as failed on either side of the cutoff. The cutoff
classifies PROOF, not the task's true finish time and not the
serve future's wake/return time: under runtime starvation a
task that finished before the deadline but was first observed
after it is reported unfinished, and a return delayed past the
deadline never upgrades the outcome. Cleanup still unfinished at
the deadline is reported explicitly
(`connectionCleanup.complete=false` + `unfinished` count in
`shutdown.complete`, propagated from
`ServeDrain.reap_complete`/`reap_unfinished`) — it is never
silently detached. Cleanup that fails abnormally (a panicked
cleanup drop) is accounted separately (`reap_failed` /
`connectionCleanup.failed`) across BOTH the serving phase and
drain — a failure reaped while serving reaches the final
outcome and blocks exit `0`: expected cancellation counts as
joined, a finished reap task never upgrades unaccounted or
failed cleanup, and completeness is derived from accounted
joins alone. Startup/shutdown logging likewise never blocks
the path to exit: the `ready` line (emitted after signal
registration) and drain logs go through a detached writer, so
an undrained stdout cannot stall the main future before
`serve()` or the shutdown driver before its boundaries. Any incomplete kind (logical pending, engine
teardown, or connection cleanup) triggers the same bounded
forced exit, because normal Tokio runtime drop can wait on a
blocked cleanup worker even when every engine exited cleanly; a
complete shutdown instead shuts the runtime down with a bounded
timeout. Operator exit contract: `0` only when logical
settlement (`logical_pending == 0`, part of the predicate
directly), engine exit, and connection cleanup all complete;
`2` startup rejected; `3` bundle-load failure; `4`
bounded-but-incomplete shutdown — a supervisor must not read `4`
as graceful success. Reporting never blocks exit for either
outcome: the `shutdown.complete` write runs on a writer thread
under one absolute report deadline; for an incomplete outcome a
single forced-exit watchdog is armed for that same deadline
before the write starts. The report is best-effort within the
deadline — exit `0` attests shutdown completeness, not report
delivery, so a blocked stdout may truncate the report while the
exit code stays truthful. The bounded worker join likewise
carries its completion timestamp and fails closed when it cannot
prove completion by the teardown deadline (including an
already-expired deadline). Coordinator drain classification runs
on a nanosecond clock derived from the plan's single start
instant, so flooring the plan start to whole milliseconds can
never arm interrupt marking before the precise interrupt
`Instant` the worker/HTTP paths use (snapshot fields report ms).
The worker interrupt deadline is stored at nanosecond precision,
matching coordinator classification: flooring it to whole
milliseconds could interrupt synchronous JS almost 1ms before the
plan's precise interrupt instant, and that early kill would be
counted a completion. Dispatch likewise linearizes against
coordinator terminal state: the engine enqueue runs under the
coordinator mutex only while the admission is still logically
live (expiry observed by the dispatch call itself force-settles
first), so work force-settled while its pipeline waited on a
contended engine lock — where the driver could not claim cancel
— never executes after the force boundary. The same dispatch
linearization covers the shared-integrity latch (B5): work
started before the latch but not yet dispatched settles typed
`SharedIntegrityFailure` at the dispatch gate and never
executes on the untrusted fleet. The gate fences on the
record's durable disposition stamped at latch time, not only on
the latch still being set: a clearable latch validly
revalidated before that admission's first dispatch does not
resurrect it (result suppression alone would not prevent
handler side effects), while fresh admissions bound after
reopen dispatch normally. Only `Unpublished` delivery may
dispatch: a record abandoned before the latch keeps `Abandoned`
delivery across it, so the latch additionally stamps a durable
integrity taint on every unsettled record, and tainted work
refuses typed `SharedIntegrityFailure` forever. The dispatch
outcome is typed, so an integrity refusal is labelled
`503 shared-integrity`, never misreported as draining. Finally, shutdown signals are consumed by a dedicated OS
thread (`sigwait`; SIGTERM/SIGINT are blocked in `run()` before
any worker thread exists, so all threads inherit the mask, and
the sigwait thread itself is spawned at the top of `run()`,
before pack/bundle load and listen — a startup hung in those
stages still arms the watchdog and is bounded, instead of the
signal staying pending with no consumer),
never by a Tokio task: a pool starved before SIGTERM cannot
delay signal handling. A signal captured before health exists
is recorded in a shared slot; startup applies
fence/interrupt/begin-drain from it when health is created, so
serve starts already draining under the published plan. That thread arms a process watchdog
FIRST — if the watchdog thread cannot spawn, the process exits
incomplete (`4`) immediately rather than proceed without the
only starvation-proof bound — then flips the lock-free drain
gate and publishes the plan and host force deadline BEFORE
taking the coordinator drain lock, so a contended coordinator
mutex cannot delay the host cutoff or leave host joins
classified with no deadline published. Before the gate flip it
also stores the plan in the coordinator's lock-free
published-plan fence: every expiry-sensitive coordinator
mutation (latch, settle, publish, admit/start, dispatch)
installs the drain record from that fence under the
coordinator mutex before deciding, so contention carrying
past the force deadline cannot let a latch that wins the mutex
before either `begin_drain` caller settle queued work as
shared-integrity instead of forced-cancelled. The same
deadline preflight (install from the fence, advance expiry to
now) runs on EVERY external terminal-entry path — admission
Drop, start refusal, detach, delivery abandon, and both
terminal-ack entry points — before any of them writes a
terminal outcome: a late Drop/ack/refusal that wins the mutex
after the force deadline observes the forced settlement
(`drain_forced`, aborted counted exactly once) instead of
settling directly with `pending_at_drain` still false and
undercounting aborted work in the shutdown report. Only the
internal force-settlement loop and the latch's queued
settlement write terminal outcomes without the preflight, and
both already advanced expiry in the same lock acquisition.
First fence publication wins: a later `begin_drain_plan`
anchors at the winner's start instant, never its own. A racing
admit/start sampling the drain signal in that window refuses
without starting the coordinator drain clock; deadlines anchor
only at the plan. The watchdog exits incomplete at `force_at + 13s`
(reap cap + fetch-pool drain + engine teardown + report grace
+ bounded runtime shutdown + slack) if the process has not
already exited: every Tokio worker stuck before the force
boundary can starve the host abort timer and the reap cap
(spawned after the abort), and a contended coordinator lock can
stall the signal thread after arming, but neither can starve
the watchdog. The guarantee is scoped to a watchdog that
successfully armed; failure to spawn the signal thread rejects
startup with exit `2` and NO stderr I/O (signals are already
blocked with no consumer or watchdog, so a write must never
stall the rejection: a full pipe blocks a blocking write, and
`O_NONBLOCK` does not make regular-file writes nonblocking;
exit `2` is the only signal and the supervisor logs it), and a
shutdown completing normally exits first so the
watchdog never fires. A watchdog exit may carry no
`shutdown.complete` report (a report may already have been
emitted before a later teardown stall) — exit `4` is the
authoritative bounded-but-incomplete signal either way, never
graceful success.
Cancel delivery is claimed exactly once per invocation through
the ownership registry — shutdown driver, connection-drop guard,
and outer-timeout notify share one claim gate, so no
interleaving delivers cancel twice. Claim and publication are
one linearization: the winning claimant enqueues the cancel
(bounded, non-blocking channel send) while still holding the
registry lock, before any coordinator settlement. No claimant
may claim first and publish later — a claimed-but-unpublished
cancel could be skipped by the shared-integrity latch sweep and
then overtaken in the worker FIFO by a post-reopen fresh
clear/invoke, erasing the latch interrupt while the old async
work was still alive. A claim landing before
dispatch (admission started, invocation not yet enqueued to the
engine) is durable, never spent: dispatch commits through the
registry under the engine lock — the same lock the shutdown
driver claims under — so a pre-dispatch claim refuses the
enqueue and the invocation settles cancelled without running;
the worker independently tombstones a Cancel that arrives
before its Invoke (bounded set, monotonic ids) and refuses the
later Invoke. Either ordering yields exactly one effective
cancellation: refused before execution, or delivered to a
worker that observes the invocation ahead of the cancel. Report units stay separate:
`drain.aborted` counts aborted connections, defensive-sweep
invocation bindings are reported as `drain.sweptInvocations`
(never folded into the connection count), and coordinator drain
facts in `shutdown.complete` are sampled after engine teardown
(`drain.snapshotBoundary: "after-engine-teardown"`), so worker
acks landing during teardown are reflected instead of a stale
pre-teardown snapshot. Detector/operator wiring: an artifact-fingerprint detector
(driver-loop poll of every current generation's loaded
fingerprint against the frozen pack, plus replacement
self-check mismatch) latches `ArtifactIdentity`; the operator
surface is authenticated `/ops/worker/*` (integrity snapshot,
scope-matched revalidation, restart-budget reset), existing
only when `VELQU_OPERATOR_TOKEN` (env-only secret, >=32 chars)
is set — no unauthenticated surface, actions audit-logged
without the token. Artifact-identity revalidation verifies
current runtime evidence before honoring attestation: every
current generation must report the frozen fingerprint loaded
AND every slot's coordinator-committed generation must have
advanced past the incident-bound baseline of committed
generations captured at latch time (replaced + self-checked
after that incident; a tentative health-handle install before
the coordinator commits RecoveryOk, or its rollback, never
counts; a later same-scope incident resets the baseline, and
baseline publish/clear are bound to their incident generation
so an older incident can neither overwrite nor erase a newer
incident's evidence), else the attempt is rejected
`RepairNotVerified` with the latch standing. Fingerprint
equality of the retained set alone is not repair — the latch
may come from a replacement self-check mismatch that was
never installed — and a still-Ready mismatched generation is
not repaired by the replacement driver, which only rebuilds
quarantined slots; recovery is generation replacement +
self-check or restart (restart-only where no in-process
repair path exists). Operator bodies reject duplicate JSON
fields at decode, before strict shape validation or mutation. Coordinator identity mixes a
per-process incarnation nonce, so proof bound to a snapshot
from before a restart is stale in the new process; the id
spans the full u64 range and travels in JSON as a decimal
string, never a number. Registry/ownership/host/unknown detectors
do not exist yet; no production-readiness claim follows.

Physical resource accounting (R2), tracked separately per generation:

```text
logical_pending        admitted, not terminally settled
logical_slots_live     logical slot ownership not yet released
physical_execution_live  handler/host work actually running
detached_work_live     physical work whose invocation already settled
                       logically (cancel/timeout/drain) but not returned
```

Terminal settlement releases logical ownership only. Physical resources
(memory, host-call concurrency, thread) stay owned by the origin
generation until execution truly returns; replacement never erases a
predecessor's live accounting. A generation with
`detached_work_live > 0` is not admission-eligible unless a separate
explicit detached-work bound proves safe capacity remains; default:
detached work counts against the same capacity as live execution, so
cancelled-but-running host calls cannot be overcommitted by new
admissions. Retired generations keep accounting until
`physical_execution_live == 0`.

Aggregate physical capacity bound (round-3 R2): accounting alone is
not a bound. Across **all** generations — current, recovering,
retired, and stuck — the fleet enforces one hard aggregate cap:

```text
aggregate_physical_live =
  Σ physical_execution_live over every generation not yet at zero
  + built replacement base footprints currently occupying resources
  (detached_work_live is a subset, never double-counted, never free)
aggregate_physical_reserved =
  physical units promised but not yet occupying resources:
  admitted queued invocations (one unit each) + replacement base
  footprints reserved before/during build. Every ledger unit is in
  exactly one state — reserved, live, or released — never two.
aggregate_physical_bound =
  nominal_fleet_slot_capacity + detached_allowance
  detached_allowance default = one worker's slot capacity
  (configurable, validated ≥ 0; hard cap, not a target)
invariant (round-4 R2, at every linearization point):
  aggregate_physical_live + aggregate_physical_reserved
    ≤ aggregate_physical_bound
```

- **Admission** atomically reserves against the invariant above (see
  Admission): it binds only if the reservation keeps
  `live + reserved ≤ bound`. Counting only live is insufficient —
  queued reservations already promised the capacity, so detached work
  plus queued work together block new admissions at the cap even when
  an eligible worker shows logical capacity. Rejection is typed
  `saturated` with reason detail `physical-capacity`.
- **Replacement** reserves its base physical footprint (thread +
  runtime, charged in slot-equivalent ledger units) in the **same
  ledger** before build starts — atomically, under the same
  `live + reserved ≤ bound` invariant as admission, so replacement
  and admission racing for the last unit cannot both win. The
  reservation converts reserved → live when the built generation
  occupies its resources (no double count); slot units for its
  future invocations are reserved per admission like any worker's,
  not pre-charged. Build failure/abandonment releases the
  reservation exactly once; a stopped/retired generation releases
  its live base footprint only when its request accounting reaches
  zero AND its thread/runtime is proven joined — ack-zero alone
  never frees base capacity while the retired generation is still
  resident (deferred cleanup/TLS teardown included). If
  the reservation would exceed the bound — typically because a stuck
  predecessor still holds detached work — replacement is **rejected /
  deferred**: the slot stays `Quarantined`, no partial build, no
  reclamation of predecessor resources, operator metric
  `replacement_deferred_physical_capacity` increments, and retry is
  allowed only after predecessor `physical_execution_live` falls
  enough to fit the reservation (checked on accounting change, plus
  restart-budget backoff; deferred attempts do not consume restart
  budget). Healthy workers keep serving meanwhile (D3 isolation).
- Host-call concurrency is a sub-bound of the same aggregate: a
  detached host call holds its unit until it returns, so replacement
  generations cannot multiply host-call parallelism past the cap.
- The bound is never raised implicitly by replacement, recovery, or
  config reload at runtime; raising it is an explicit operator config
  change. **Runtime bound reduction (round-5 P0):** a reduction is
  **rejected or deferred** — never activated — while
  `new_bound < aggregate_physical_live + aggregate_physical_reserved`;
  activating it would break the invariant at that instant, and
  "only blocks new admission" does not excuse a committed total above
  the bound. The reduction may activate only once
  `new_bound ≥ live + reserved`. Validation and activation are one
  atomic step against the ledger (same synchronization as admission /
  replacement reservation): no admission, replacement reservation, or
  reserved→live conversion may linearize between checking
  `new_bound ≥ live + reserved` and installing `new_bound`, and a
  reduction racing a reservation for the last unit has exactly one
  winner — either the reservation commits under the old bound and the
  reduction defers, or the reduction activates first and the
  reservation is judged against the new bound. A deferred reduction
  is re-evaluated on ledger change (release/conversion), keeps the
  old bound in force meanwhile, and surfaces an operator signal +
  metric (`physical_bound_reduction_deferred`); it never forces
  reclaim, cancellation, or eviction of live/reserved units to fit.

Escalation: drain window (default 10s, configurable) → interrupt
budget (default 2s) → logical settlement completes, generation marked
`stuck` with operator signal + metric; process-level termination is
the external supervisor's decision (SIGKILL after its grace period).
Config must satisfy `drain_window + interruption_budget + cleanup
margin < external_termination_grace_period`. A stuck handler cannot
deadlock **logical** shutdown; it can delay physical thread exit, and
the spec says so explicitly. Drain accounting distinguishes completed
vs aborted (join during window; normally-completed work is not counted
as aborted).

## Shared-integrity fault containment (B5)

On latch: evidence conversion runs before the coordinator mutex
(caller code may read the coordinator); the precise nanosecond
clock is sampled only after conversion, under the mutation lock.
Drain expiry then linearizes first — a latch whose conversion or
lock wait crosses the logical deadline is first observed after it
and does
not rewrite already-due force-settlement (queued work settles
forced `Cancelled`, counted aborted, exactly as a poll at that
instant would have done). Then: new admission rejected
(`shared-integrity`); remaining queued invocations settle typed
failure; in-flight aborted/interrupted per B3 — the runtime
latch entry point arms the recoverable, epoch-fenced latch
interrupt at the latch instant on every worker and delivers
exactly one cancel per in-flight invocation through the
ownership claim gate, the in-flight set captured under the
same coordinator lock as the latch mutation and the whole
arm + cancel-enqueue sweep completed before that lock is
released (a separate snapshot could interleave a valid reopen
and sweep fresh work, and a sweep deferred past lock release
could lose to a reopen + fresh dispatch whose clear refuses
the delayed arm and whose invoke queues ahead of the latch
cancel, leaving a tainted continuation free to enter a
synchronous loop nothing can reach; suppression alone does
not stop execution; physical units stay charged until worker
terminal ack). Reopen, admission, start, and dispatch
therefore cannot linearize between latch mutation and sweep
completion: every latch cancel precedes any fresh clear/invoke
in the worker FIFO, and the armed interrupt stays live until
that clear is processed. The same FIFO order holds against a
prior non-latch claimant (drop guard / outer timeout): its
claim+publish is indivisible, so either its cancel is already
enqueued ahead of the fresh clear or the sweep wins both —
"claimed" always means "enqueued". The latch
interrupt is NOT the one-way shutdown deadline: it is fenced
to the latch epoch, and a fresh (post-reopen, untainted)
dispatch clears exactly the episodes linearized before it
through the worker FIFO immediately ahead of its invoke, so
retained workers run fresh work after a valid reopen while a
later episode is never disarmed by an earlier clear. The
clear durably advances a per-worker cleared-through watermark
even when no deadline is armed yet, and arm/clear transitions
are serialized, as defense in depth behind the sweep
serialization above: any delayed arm of an episode a fresh
dispatch already cleared is refused by the watermark and never
interrupts fresh work, while a later episode above the
watermark still arms. The shutdown interrupt stays
independent of the latch interrupt throughout. A
latch-sweep cancel claim consumed before dispatch refuses at
the dispatch gate typed `shared-integrity` /
`SharedIntegrityFailure` — the consumed claim never degrades
the refusal to draining/Cancelled. Both refusal branches
(dispatch observing non-live/tainted state, and prior-claim)
classify through one authoritative classifier that mirrors a
committed terminal outcome: force-`Cancelled` plus latch, in
either order, refuses draining/not-live on both branches, and
committed `SharedIntegrityFailure` refuses shared-integrity on
both — classification never depends on who claimed cancel
first. A latch interrupting in-flight work inside the drain
window counts that work aborted in drain accounting, never
completed, even when it settles through the normal outcome
path before the drain interrupt boundary; work settled before
the latch keeps its completed count;
results whose publication has not linearized before the latch are
suppressed as untrusted (R1: committed terminal outcome unchanged,
delivery recorded `suppressed_untrusted`, never resurrected by
revalidation); worker recovery
does **not** clear the latch or reopen admission. Reopening requires
explicit trusted revalidation **matched to the failure scope**
(round-3 R3) or process restart — never automatic. The latch record
stores cause scope + evidence at latch time; a revalidation request
must present proof for that exact scope, and scope-mismatched proof
is rejected with the latch unchanged. Artifact/registry verification
proves only artifact/registry integrity — it is **insufficient** for
ownership, host, or unknown-scope causes:

| Cause scope | Proof required to reopen |
|---|---|
| Frozen pack / artifact identity mismatch | Artifact identity re-verified against frozen pack, every generation replaced + self-check on the verified artifact |
| Shared schema/contract registry corruption | Registry rebuilt from frozen source, checksum + cross-worker consistency verified, generations replaced + self-check |
| Ownership-tracking contract violation | In-process revalidation **cannot** clear: root cause identified and fixed, process restart on fixed build, ownership invariant audit + self-test pass. Artifact check alone never opens |
| Host bug affecting all workers | Restart on patched host/build with version attestation + regression self-check; same host/build cannot clear |
| Unknown integrity scope | Fail-closed: no in-process reopen. Restart only after scope is proven worker-local or cause eliminated; if still unknown, latch persists across restart attempts until proven |

Reopen is one atomic linearization against admission (no admission
binds against a half-cleared latch), requires operator authorization,
and emits latch duration + proof scope for audit. If proof for the
cause scope cannot be produced, the fleet stays fail-closed —
availability never substitutes for integrity proof.
Results already published before detection cannot be retracted; that
boundary is documented behavior, and the latch timestamp + affected
invocation count are emitted for operator reconciliation.

## Fault classification, thresholds, poison-pill (P1.1, P1.2, P1.8)

Application failure is not automatically infrastructure failure.

| Fault | Default action |
|---|---|
| Application exception / validation failure | request failure only; never counts toward quarantine |
| Handler timeout | request failure + health evaluation (below) |
| Engine invariant violation, poison flag, OOM | immediate quarantine, immediate-teardown severity |
| Worker-local corruption, canonical artifact verified intact | immediate quarantine (R3) |
| Canonical artifact mismatch / shared registry corruption / unknown integrity scope | fleet latch (R3) |
| Repeated handler timeout | quarantine (graceful severity) only at threshold |
| Shared-integrity class | fleet latch (B5) |

Repeated-timeout threshold (P1.1/P1-C default): **5 handler timeouts
on one generation within 60s with no intervening success** → quarantine
(not 5 strictly consecutive outcomes: an intervening application
exception neither resets nor increments; ordering is by terminal
linearization on that generation). Counter resets on any success on
that generation or window expiry. Deterministic exceptions on every
worker therefore cannot exhaust the fleet.

Severity (P1.8, P1-E): graceful = threshold quarantine, recoverable
engine error with invariants verified intact (in-flight may finish to
deadline). Immediate teardown = poison/invariant/OOM/integrity/
stuck-interrupt (abort + suppress unpublished results). Saturation is
a healthy load state, never a fault severity.

Poison-pill (P1-A): no automatic cross-worker retry by default (D3).
Internal no-retry does not stop client resubmission (P1.2), and a
20/60s breaker cannot protect a small fleet: 4 workers can be
quarantined by 4 poison requests before it opens. Therefore:
- **Pre-execution matching key**: circuit matches before handler runs
  on `(route, request fingerprint class)` — route + declared
  idempotency/tenant key class where available, else route + payload
  shape hash; fault signature learned post-execution is bound to that
  key for subsequent requests. Unmatchable requests are not claimed
  protected.
- **Quarantine-inducing failures** (immediate-quarantine class) use a
  fleet-scaled threshold: circuit opens after
  `max(2, ceil(eligible_workers / 2))` same-key quarantine events in
  60s; application failures keep 20/60s and never quarantine.
- Open circuit: typed 503 + `Retry-After` for 30s, one half-open
  probe; success closes, failure reopens 30s. Circuit state never
  quarantines workers. Honest bound: this limits cascade rate and
  stops repeat poison after the threshold; first-hit quarantine of
  individual workers is contained by per-worker isolation, not
  prevented. If a retry class is ever enabled: hard cap ≤1, only
  provably-not-started or declared-idempotent work.

## Recovery and restart budget (P1.3, P1.4)

Replacement built fresh (new generation, new runtime, empty per-worker
state — state loss is documented), `Quarantined → Recovering → Ready`
with self-check in Recovering. Recovery of one worker never blocks
admission to healthy workers; shutdown abandons recovery.

Restart budget defaults (P1-B): per worker slot **5 replacements per
rolling 10 minutes**, backoff 1s/2s/4s/8s/16s capped 30s with jitter;
fleet cap **20 replacements per rolling 10 minutes**. Stability reset:
budget counter resets after a generation stays continuously **Healthy
(`Ready` or `Saturated` — saturation is not health failure)** for 10
minutes. Exhaustion latches: once exhausted, slot stays `Quarantined`
with operator signal and no rebuild loop even after the rolling window
passes; only manual/operator reset clears latched exhaustion.
Rolling-window expiry alone never unlatches.

Implementation status (Phase 4): the coordinator owns the
replacement contract — `begin_replacement` linearizes budget
(per-slot 5/rolling 10min latched exhaustion, fleet 20/rolling
10min), failure backoff (1s/2s/4s/8s/16s cap 30s + bounded
deterministic jitter), stability reset (10min continuously
healthy, evaluated at quarantine), and the footprint reservation
(one worker's slot capacity, bound = nominal + one worker's
capacity detached allowance) in one lock acquisition against
admission/drain/ledger. Deferred-by-bound attempts consume no
budget and increment `replacement_deferred_physical_capacity`.
Completion requires the full self-check proof (pack loaded,
artifact identity, trivial handler, accounting zero) and flips
`Recovering -> Ready` with the generation increment atomically;
the footprint charge stays live against the predecessor generation
until BOTH its started-unacked work acks to zero AND join proof
for that generation is reported (`report_generation_joined` —
driver-reported on bounded predecessor reap, reconciled on
admission/replacement decisions for late joins); ack-zero alone
never reclaims an idle-but-resident predecessor's base capacity.
Charges are keyed per predecessor generation, so a second
replacement never orphans the first predecessor's charge.
Cumulative poison/native-task counters roll pruned retired
handles into a fleet baseline, so replacement never makes them
decrease. Pruned join proofs stay in a pending set, visible to
every caller, until recorded by the coordinator — a caller
pausing between prune and report cannot hide the proof from
the next admission decision (re-reports are idempotent). A
fresh handle discarded by rollback is retained until its
worker joins, so teardown counter increments roll into the
baseline at join instead of being absorbed early or lost; it
is never reported as a generation join proof (its generation
number may be reused by the next attempt).
Stale-generation dispatch refuses typed `WorkerUnavailable` and
never runs on the replacement; started predecessor work reaching
the dispatch gate during `Recovering` (identity still
predecessor) likewise refuses — the gate requires a healthy
(`Ready`/`Saturated`) slot under exactly the bound generation.
The runtime driver thread builds the fresh generation from the
identical frozen bundle/bytecode/load plan under a bounded load
(10s; timeout interrupts synchronous JS), self-checks it with
worker-reported evidence (fingerprint of the artifact the worker
actually loaded vs the frozen artifact, a trivial handler
exercised through the real registration table, accounting zero),
and publishes health install + engine swap + coordinator Ready
flip under the slot engine mutex, rolling engine + health back
under the same mutex if resolution fails (e.g. drain linearized
first). A failed build whose worker cannot be reaped keeps its
footprint charged live permanently (detached), never reclaimed
on hope. Predecessor health handles stay retired and
generation-keyed — cancel/interrupt (drop, timeout, latch sweep,
drain) route by recorded owner generation, not slot index —
until the predecessor worker is provably reaped (loop
termination sets `exited` via an unwind-safe guard, including
panic; only setting `joined` after `join` returns — by the
bounded joiner or by the blocking shutdown path that joins
inline — is reaping proof, and retired handles prune / stop counting
as `replacementBuilds.retiredWorkersUnreaped` only then). Poison observations are generation-fenced:
a sample read from a predecessor, applied after `RecoveryOk`
publishes the successor, is dropped under the coordinator lock
and never quarantines the healthy generation. Drain revokes a
build's publish eligibility only — physical ownership (ticket +
footprint charge) stays until the driver resolves teardown
joined (charge released) or detached (charge stays live and is
reported as `replacementBuilds.detachedFootprintUnits`).
Active builds, detached builds, and retired-unreaped
generations are sampled in one final snapshot feeding both
the exit predicate and the report: any of
`replacementBuilds.unresolved`, `detachedBuilds`, or
`retiredWorkersUnreaped` nonzero keeps shutdown incomplete
(exit contract) — detaching before the report never reads as
graceful exit 0. Worker-thread
spawn is fallible in the driver: a spawn error resolves that
ticket with backoff and recovery proceeds to the next slot.
Self-check uses no scratch globals (probe state in a
Rust-held box) and restores any previous handler-table entry
on every outcome. Honest gaps at Phase 4: no env knob for
restart policy; detector/operator wiring landed after
Phase 5 (artifact detector + authenticated operator surface,
see B5).

## Metrics (eligible-capacity truth)

Per fleet and per worker, from one consistent snapshot; numerator and
denominator always from the same worker population; zero denominators
reported as null, never NaN/∞:

```text
workers_total, workers_healthy, workers_eligible, workers_saturated,
workers_quarantined, workers_recovering, workers_draining
slots_live_total (current generations only), slots_live_eligible,
slots_live_noneligible (current only), slots_live_retired,
slots_live_eligible_known_capacity, slots_live_eligible_unknown_capacity,
queue_pending_total (current only), queue_pending_retired
slots_capacity_total, slots_capacity_healthy, slots_capacity_eligible
  (configured/known capacity only; unknown-capacity workers excluded)
slots_available_for_admission_known
  (= capacity_eligible - live_eligible_known_capacity, bounded by
   aggregate physical headroom), admission_capacity_unknown
queue_pending per worker, quarantine events by severity/class,
recovery attempts/failures, restart budget remaining,
rejections by reason, drain completed/aborted, stuck generations,
shared-integrity latch state + timestamp, circuit-breaker state per route,
logical_pending, logical_slots_live, physical_execution_live,
detached_work_live, generations_retired_live, generations_stuck,
aggregate_physical_live, aggregate_physical_reserved,
aggregate_physical_committed (= live + reserved), aggregate_physical_bound,
aggregate_physical_headroom (= bound - committed), replacement_deferred_physical_capacity,
physical_bound_reduction_deferred,
shared-integrity latch cause scope + revalidation proof scope/result,
delivery delivered vs suppressed_untrusted counts
```

Retired-generation capacity never enters admission denominators (P1-F);
its physical consumption is reported separately until it reaches zero.
Retired-generation committed units likewise never enter a
current-generation numerator: `slots_live_total`/`queue_pending_total`
are current-only and retired units are `slots_live_retired`/
`queue_pending_retired`. The pre-existing bridge request-store gauges
(`velqu_request_slots_live`/`velqu_request_slots_capacity`, ops
`slots.live`/`slots.capacity`) keep their original population and are
never mixed with fleet committed load, which is exposed under its own
names (`velqu_slots_live{population=...}`, ops `slots.currentCommitted`/
`slots.retiredCommitted`, `fleet.slotsLive.retired`).

Unknown capacity: a Ready worker with unconfigured capacity (0) still
admits, but its live units are `slots_live_eligible_unknown_capacity`,
never subtracted from known capacity. Reported admission headroom is
known-capacity headroom only; `admission_capacity_unknown` flags that
true headroom may exceed it by an unknown amount, so a mixed or
all-unknown fleet never falsely reports zero total headroom. The flag
is false when the hard physical bound (or draining/latch) already caps
true headroom at exactly the known figure — unknown capacity cannot
create headroom past the bound.

Nominal capacity is never presented as admission-available capacity.
Readiness: `fleet_ready` per B1 formula; body reports healthy/eligible/
total so degraded or saturated capacity is visible without failing
health. Liveness stays process/listener only.

Implementation status (Phase 5): `AdmissionCoordinator::metrics_snapshot`
samples the fleet under ONE coordinator lock acquisition (time sampled
inside that lock; the observation never prunes restart-attempt
retention, but saturation hysteresis sync is a decision point and may
apply Ready<->Saturated transitions, counted in
`saturation_transitions`) after syncing saturation hysteresis from committed load
(per-slot capacities configured by the runtime; heterogeneous
capacities supported; capacity 0 = unconfigured, saturation undriven,
capacity unknown, never guessed). Worker counts, slot capacities, and
live units (reserved queued + started unacked, bound to the current
generation) partition by the same sampled states; retired-generation
committed units and footprint report separately
(`slots_live_retired` / `retired_footprint_units`), never in current
numerators or admission denominators. Known admission headroom =
`min(capacity_eligible - live_eligible_known_capacity, aggregate
physical headroom)`, zero while draining/latched, with
`admission_capacity_unknown` only when an eligible worker's capacity
is unknown AND true headroom may exceed the known figure (physical
bound not full, not draining/latched). Committed load is maintained as incremental per-generation
counters updated at reservation/start/physical-ack (entries removed at
zero), so admission/gates/metrics are O(workers + generations with
outstanding work) under the coordinator mutex — no per-request record
scans; the remaining record sweeps are once-per-event (drain begin,
interrupt marking, force settlement, latch). The snapshot
also carries logical pending, the physical ledger + headroom, detached
work, replacement builds/deferred/detached footprint, saturation
transitions, delivery delivered/suppressed, rejections by typed reason,
drain completed/aborted, latch state/epoch/timestamp/cause scopes, and
per-worker queue pending + restart-budget remaining. Surfaces:
`GET /health/ready` body (healthy/eligible/saturated/quarantined/
recovering/total + admissionAllowed + known headroom/unknown flag,
status decided by the same snapshot; the 503 problem body carries the
actual reason — `shared-integrity-latched` / `draining` /
`engine-quarantined` / `no-healthy-workers` — plus structured counts
mirroring the success body), the drain-time `ops.worker.status`
`fleet` object (bridge `slots.live`/`slots.capacity` keep the
request-store population; fleet current/retired committed separate),
and native `/metrics` fleet gauges with closed label sets (still no
engine mutex on the scrape path). Per-worker state divergence is documented in
`docs/beta/RUNTIME-PROFILES.md`. Honest gaps: circuit-breaker state per
route and quarantine events by severity/class are not in this snapshot
(cumulative quarantine transitions are in the snapshot as
`quarantine_events` / `velqu_quarantine_events_total`, repeats not
counted; cumulative poison events remain in ops status);
`physical_bound_reduction_deferred` has no bound-reduction API yet;
stuck-generation count remains on the drain snapshot, not the fleet
snapshot. Detector/operator wiring landed after Phase 5:
artifact-fingerprint detector + authenticated
`/ops/worker/*` revalidation/reset surface (token-gated,
absent when unset); other cause-scope detectors remain
absent. Acceptance
rows closed by this phase: `eligible_capacity_metrics`,
`capacity_with_quarantined_live_slots`, `all_saturated_health_readiness`
(coordinator level), `saturation_hysteresis` (load-driven), degraded
readiness counts; earlier phases closed their rows as implemented, and
rows without a named test in tree remain open — no production-readiness
claim.

## Gap analysis vs PR #1436 head a7c15f45

Revalidate after rebase onto current master before implementation.

1. Readiness all-workers (`serve.rs:341-343`), quarantine any-worker
   (`serve.rs:336-338`) — one quarantined worker fails fleet readiness
   (Dot 88 blocking). Spec: B1 health/admission separation.
2. Admission quarantine/saturation-blind round-robin
   (`serve.rs:1173-1174`); dispatcher quarantine
   (`q-capabilities/src/dispatch.rs:258-451`) not consulted by serving.
   Spec: B2 atomic admission over eligible set.
3. Slot metric mismatch: `slots.live` fleet-summed
   (`serve.rs:432-436`) vs single `request_slot_capacity = max_queue`
   (`lib.rs:329,541`). Spec: same-population metrics above.
4. Engine health binary poison flag (`q-engine-quickjs/src/lib.rs:61-70`);
   no Starting/Recovering/Draining/Saturated, no generation identity,
   no recovery path in serving.
5. Per-worker state semantics undocumented for `service:N`.
6. Conformance covers spawn + graceful drain
   (`runtime_conformance.rs:4550,4602`), not quarantine isolation,
   races, generation fencing, or capacity metrics.

## Acceptance test matrix

Race tests use deterministic synchronization (barriers/controlled
hooks), not sleep-only probabilistic stress. Tests are written with
their implementation phase, not deferred to the end.

| Invariant | Test | Priority |
|---|---|---|
| 1/4 quarantined, 3 keep serving, readiness ready degraded | new `fleet_quarantine_isolation` | P0 |
| All saturated: health ready, admission 503 `saturated` | new `all_saturated_health_readiness` | P0 |
| No bind after drain gate wins | new `admission_shutdown_race` | P0 |
| No bind after shared-integrity latch | new `admission_shared_integrity_race` | P0 |
| No bind after quarantine linearization | new `admission_quarantine_race` | P0 |
| Queued job does not start after quarantine wins | new `quarantine_queue_start_race` | P0 |
| Late completion of stale generation harmless | new `stale_generation_completion` | P0 |
| No cross-generation slot release | new `stale_generation_slot_release` | P0 |
| Stuck handler: bounded logical drain, no unsafe reclaim | new `stuck_handler_bounded_drain` | P0 |
| Shared-integrity suppresses unpublished result, latch holds | new `shared_integrity_result_suppression` | P0 |
| Queued on quarantined settles once, typed, no re-dispatch | dispatcher test exists; extend to serving | P0 |
| Cancel vs completion: one outcome, slot freed once | new `cancel_completion_race` | P0 |
| All quarantined → bounded 503, pending zero | extend `all_quarantined_means_no_selection` | P0 |
| Mixed quarantine+saturation reason deterministic | new `mixed_quarantine_saturation` | P1 |
| Saturation hysteresis watermarks | new `saturation_hysteresis` | P1 |
| Deterministic app exception never quarantines fleet | new `deterministic_handler_failure_isolation` | P1 |
| Timeout threshold 5/60s, reset on success | new `handler_timeout_threshold` | P1 |
| Client poison resubmission bounded by circuit breaker | new `poison_pill_no_cascade` | P1 |
| Restart budget exhaustion, no rebuild loop | new `restart_budget_exhaustion` | P1 |
| Capacity metrics same-population incl. quarantined live slots, heterogeneous | new `eligible_capacity_metrics`, `capacity_with_quarantined_live_slots` | P1 |
| Drain + quarantine precedence, deadline holds | new `drain_quarantine_precedence` | P1 |
| Recovery + shutdown: shutdown dominates | new `recovery_shutdown_dominance` | P1 |
| Per-worker state divergence documented + probed | extend service:4 conformance | P1 |
| Graceful drain in-flight completes | existing runtime_conformance drain test | — |
| Terminal success before latch stays committed | new `terminal_success_before_integrity_latch` | P0 |
| Latch before publication suppresses, outcome unchanged | new `integrity_latch_before_result_publication` | P0 |
| Suppressed result not resurrected by revalidation | new `suppressed_result_after_revalidation` | P0 |
| Cancelled host calls still consume capacity | new `cancelled_host_call_capacity_accounting` | P0 |
| Detached generation resources fenced | new `detached_generation_resource_fencing` | P0 |
| Replacement with stuck predecessor bounded | new `replacement_with_stuck_predecessor` | P0 |
| Canonical artifact mismatch latches fleet | new `canonical_artifact_mismatch_fleet_latch` | P0 |
| Worker-local integrity fault isolated | new `worker_local_integrity_fault_isolation` | P0 |
| Unknown integrity scope fails closed | new `unknown_integrity_scope_fail_closed` | P0 |
| Poison breaker protects small fleet | new `poison_breaker_small_fleet` | P1 |
| Restart reset while healthy-saturated | new `restart_budget_healthy_saturated_reset` | P1 |
| Timeout count with intervening exception | new `timeout_with_intervening_exception` | P1 |
| Selection exhaustion rejection reason truthful | new `admission_selection_exhaustion` | P1 |
| Aggregate physical live never exceeds bound across generations | new `aggregate_physical_capacity_bound` | P0 |
| Concurrent admissions race last physical unit: exactly one reserves, invariant holds, no leak | new `concurrent_admission_last_physical_unit` | P0 |
| Queued→Running converts reservation to live, committed unchanged | new `queued_running_reservation_conversion` | P0 |
| Cancel before execution releases reservation exactly once | new `cancel_before_execution_releases_reservation` | P0 |
| Admission vs replacement race last unit: one ledger winner | new `admission_replacement_last_unit_race` | P0 |
| Replacement rejected/deferred at bound, resumes after predecessor releases | new `replacement_rejected_at_physical_bound` | P0 |
| Bound reduction below live+reserved rejected/deferred, activates atomically once committed fits, race with reservation has one winner | new `physical_bound_reduction_with_outstanding_reservations` | P0 |
| Detached work blocks admission at aggregate cap | new `detached_work_blocks_admission_at_cap` | P0 |
| Deferred replacement does not consume restart budget | new `deferred_replacement_budget_untouched` | P1 |
| Artifact proof does not clear ownership latch | new `ownership_latch_not_cleared_by_artifact_check` | P0 |
| Unknown scope: no in-process reopen, fail-closed | new `unknown_scope_revalidation_fail_closed` | P0 |
| Host-bug latch requires patched restart attestation | new `host_bug_latch_requires_patched_restart` | P0 |
| Scope-matched artifact revalidation reopens atomically | new `artifact_revalidation_reopens_fleet` | P0 |
| Scope-mismatched revalidation rejected, latch unchanged | new `revalidation_scope_mismatch_rejected` | P0 |

Temporal tests use an injectable monotonic clock (thresholds, backoff,
drain, breaker) — no real-time waits.

## Implementation order

0. D3 approved (2026-12-15); revisions close B1–B5/P1 and R1–R3/P1-A–F;
   rebase
   #1436 onto current master, revalidate gaps, baseline conformance+CI.
1. State machine + generation identity + fleet gates + terminal CAS +
   exactly-once slot ownership + consistent accounting primitives.
2. Atomic admission, eligible round-robin, capacity reservation, typed
   rejection, queued→running linearization, quarantine isolation.
3. Shutdown linearization, bounded logical drain, interruption,
   shared-integrity latch + result suppression, escalation.
4. Fresh replacement, self-check, generation fencing, backoff, restart
   budget, recovery/shutdown races.
5. Readiness/metrics, state-divergence docs, full acceptance matrix,
   race verification.

Do not start by flipping readiness `all()` → `any()`: that fixes the
symptom while admission/ownership races remain.
