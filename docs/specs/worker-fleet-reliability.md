# Worker fleet reliability spec (Packet 2, #1423 → PR #1436)

Status: D3 APPROVED by Rizky 2026-12-15. Revised after Astra final review
(correctness 87, readiness 78; blockers B1–B5, findings P1.1–P1.8).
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
- Shared-integrity failure: pack/artifact mismatch detected at runtime,
  schema/contract registry corruption, ownership-tracking contract
  violation, or a host bug affecting all workers identically. A single
  worker's poison, OOM, deadline, or handler fault is not shared. It is
  a **latched fleet-level fault** (B5), not an aggregation of worker
  health; see fault containment below.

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

- Selection considers only eligible workers; round-robin cursor advances
  over the eligible set, never blindly over all workers.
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
`shared-integrity` > `draining` > `saturated` (healthy workers exist
but all saturated) > `no-eligible-worker` (zero healthy: all
quarantined/recovering/starting/stopped). Mixed quarantine+saturation
with ≥1 healthy saturated worker reports `saturated`; degraded counts
in the readiness body still show quarantined workers.

## Queued and in-flight fate

- Queued (admitted, not started) on quarantined generation: settle
  exactly once, typed worker-unavailable. No automatic re-dispatch:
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
  late completion cannot overturn a linearized cancellation. Slot
  release happens exactly once, by the terminal transition owner, bound
  to the origin generation (B4).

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

On latch: new admission rejected (`shared-integrity`); queued
invocations settle typed failure; in-flight aborted/interrupted per B3;
results not yet published are suppressed as untrusted; worker recovery
does **not** clear the latch or reopen admission. Reopening requires
explicit trusted revalidation (artifact/registry identity re-verified
against the frozen pack) or process restart — never automatic.
Results already published before detection cannot be retracted; that
boundary is documented behavior, and the latch timestamp + affected
invocation count are emitted for operator reconciliation.

## Fault classification, thresholds, poison-pill (P1.1, P1.2, P1.8)

Application failure is not automatically infrastructure failure.

| Fault | Default action |
|---|---|
| Application exception / validation failure | request failure only; never counts toward quarantine |
| Handler timeout | request failure + health evaluation (below) |
| Engine invariant violation, poison flag, OOM, artifact mismatch in worker | immediate quarantine, immediate-teardown severity |
| Repeated handler timeout | quarantine (graceful severity) only at threshold |
| Shared-integrity class | fleet latch (B5) |

Repeated-timeout threshold (P1.1 default): **5 consecutive handler
timeouts on one generation within 60s with no intervening success** →
quarantine. Counter resets on any success on that generation or window
expiry. Deterministic exceptions on every worker therefore cannot
exhaust the fleet.

Severity (P1.8): graceful = threshold quarantine, saturation,
recoverable engine error with invariants verified intact (in-flight may
finish to deadline). Immediate teardown = poison/invariant/OOM/
integrity/stuck-interrupt (abort + suppress unpublished results).

Poison-pill: no automatic cross-worker retry by default (D3). Internal
no-retry does not stop client resubmission (P1.2): a per-route +
fault-signature circuit breaker bounds external cascade — default
**20 same-signature failures in 60s → circuit open 30s** (typed 503,
`Retry-After`), then one half-open probe; probe success closes, failure
reopens for 30s. Circuit state never quarantines workers. If a retry
class is ever enabled: hard cap ≤1, only provably-not-started or
declared-idempotent work, fleet breaker after K quarantines in window T.

## Recovery and restart budget (P1.3, P1.4)

Replacement built fresh (new generation, new runtime, empty per-worker
state — state loss is documented), `Quarantined → Recovering → Ready`
with self-check in Recovering. Recovery of one worker never blocks
admission to healthy workers; shutdown abandons recovery.

Restart budget defaults: per worker slot **5 replacements per 10
minutes**, backoff 1s/2s/4s/8s/16s capped 30s with jitter; fleet cap
**20 replacements per 10 minutes**. Budget resets after a generation
stays `Ready` continuously for 10 minutes. Exhaustion: slot stays
`Quarantined`, operator signal raised, no rebuild loop; manual/operator
reset only.

## Metrics (eligible-capacity truth)

Per fleet and per worker, from one consistent snapshot; numerator and
denominator always from the same worker population; zero denominators
reported as null, never NaN/∞:

```text
workers_total, workers_healthy, workers_eligible, workers_saturated,
workers_quarantined, workers_recovering, workers_draining
slots_live_total, slots_live_eligible, slots_live_noneligible
slots_capacity_total, slots_capacity_healthy, slots_capacity_eligible
slots_available_for_admission   (= capacity_eligible - live_eligible)
queue_pending per worker, quarantine events by severity/class,
recovery attempts/failures, restart budget remaining,
rejections by reason, drain completed/aborted, stuck generations,
shared-integrity latch state + timestamp, circuit-breaker state per route
```

Nominal capacity is never presented as admission-available capacity.
Readiness: `fleet_ready` per B1 formula; body reports healthy/eligible/
total so degraded or saturated capacity is visible without failing
health. Liveness stays process/listener only.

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

## Implementation order

0. D3 approved (2026-12-15); this revision closes B1–B5/P1; rebase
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
