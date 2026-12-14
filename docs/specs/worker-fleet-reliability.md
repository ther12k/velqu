# Worker fleet reliability spec (Packet 2, #1423 → PR #1436)

Status: DRAFT for owner decision D3. Local drafting only; based on PR #1436
head `a7c15f45` (pre-P0-merge master — rebase onto current master required
before implementation). No behavior in this document is implemented by
writing it. Trusted-code runtime: these are reliability controls, not a
sandbox guarantee.

## D3 default proposal (owner decision)

**Per-worker isolation by default; fleet-wide fail-closed only for
shared-integrity failure.** One quarantined worker must not fail readiness
or admission for healthy workers. The fleet rejects new work only when
(a) no eligible worker remains, or (b) a shared-integrity failure (below)
makes every worker's results untrustworthy. Alternatives rejected:
any-quarantined fleet failure (current #1436 readiness, wastes healthy
capacity) and silent retry-to-another-worker for arbitrary failures
(duplicate side effects, poison-pill cascade).

## Definitions

- Worker: one engine thread + its QuickJS runtime + bounded job queue +
  request-slot pool. Per-worker JS state is **not shared**: module-level
  state, caches, and counters exist once per worker and may diverge.
  Handlers must not assume cross-request state affinity or consistency;
  shared state belongs in external stores (DB/cache) with their own
  concurrency semantics. Round-robin gives no session affinity.
- Eligible worker: state `Ready` (below) and below its saturation bound.
- Saturation: eligible but at slot/queue bound; a load condition, never
  a health/quarantine condition.
- Shared-integrity failure: pack/artifact mismatch detected at runtime,
  schema/contract registry corruption, ownership-tracking contract
  violation, or a host bug affecting all workers identically. A single
  worker's poison, OOM, deadline, or handler fault is not shared.

## Worker state machine

States: `Starting`, `Ready`, `Saturated` (sub-state of Ready),
`Quarantined`, `Recovering`, `Draining`, `Stopped`.

| From | Event | To | Admission |
|---|---|---|---|
| Starting | init + self-check ok | Ready | only after transition |
| Starting | init fail | Quarantined | never admitted |
| Ready | slot/queue bound reached | Saturated | skip; try next eligible |
| Saturated | below bound (hysteresis) | Ready | resumes |
| Ready/Saturated | poison / integrity fault in worker | Quarantined | stops at linearization point |
| Quarantined | replacement built + self-check ok | Recovering → Ready | only after Ready |
| Quarantined | replacement fails | Quarantined (backoff) | none |
| any non-Stopped | shutdown signal | Draining | no new admission fleet-wide |
| Draining | in-flight settled or drain deadline | Stopped | none |
| Recovering | shutdown | Draining (shutdown dominates) | none; recovery abandoned |

Illegal transitions are contract violations: log + shared-integrity
evaluation, never silently coerce. `Quarantined → Ready` directly is
illegal; recovery always passes replacement + self-check.

## Admission and linearization

- Selection considers only eligible workers; round-robin cursor advances
  over the eligible set, never blindly over all workers.
- Linearization point: admission to worker W is effective at the atomic
  ownership bind to W, checked against W's state at that instant. If
  quarantine of W linearizes first, admission must not bind to W (retry
  selection over remaining eligible, bounded attempts = fleet size).
  If admission linearizes first, the job is in-flight on W and follows
  in-flight fate below — it is never silently moved.
- No eligible worker → bounded rejection: immediate typed 503 +
  `Retry-After`, load-shed counter by reason (`no-eligible-worker` vs
  `saturated` vs `draining` vs `shared-integrity`). No unbounded queueing
  waiting for recovery.
- Saturation of all eligible workers is also bounded rejection, with a
  distinct reason/metric from quarantine.

## Queued and in-flight fate on quarantine

- Queued (admitted, not started) on quarantined worker: settle exactly
  once with typed worker-unavailable error. No automatic re-dispatch:
  the handler may have been about to run and side-effect safety is
  unknown at this layer. (A future opt-in idempotent-replay class would
  need its own spec.)
- In-flight: allowed to finish until its request deadline; on deadline
  or worker teardown, aborted and settled exactly once. Result delivered
  only if it completes before teardown begins.
- Cancellation racing completion: exactly one terminal outcome wins
  (CAS on invocation state); the loser observes the settled outcome.
  Slot release happens exactly once, by the terminal transition owner.

## Precedence

`shutdown/drain > quarantine > cancellation > saturation > admission`.
Drain never reopens admission; quarantine during drain does not extend
the drain deadline; recovery during drain is abandoned; cancellation
never resurrects a settled invocation.

## Drain and shutdown bounds

- Shutdown flips the drain gate atomically: new admission refused from
  that instant (typed 503, reason `draining`).
- In-flight + queued work gets a bounded drain window (config, default
  to be set with D3; proposal 10s). At expiry: force-abort remaining,
  settle each exactly once, pending count must reach zero — a stuck
  handler cannot deadlock shutdown.
- Drain accounting distinguishes completed vs aborted (join during the
  window; do not count normally-completed work as aborted).

## Poison-pill classification and retry cap

- Classify fault origin: worker-fault (engine/host), handler-fault
  (app code throws/times out), request-fault (poison input). Only
  worker-fault and repeated handler-fault quarantine the worker;
  a single request-fault settles that request, worker stays Ready.
- No automatic cross-worker retry of a failed request by default.
  If a retry class is ever enabled: hard cap (proposal ≤1 retry),
  only for provably-not-started or declared-idempotent work, and a
  fleet circuit breaker stops retries after K quarantines in window T
  so one poison request cannot cascade-quarantine the fleet.
- Quarantine rate limit: replacement backoff with cap; exceeding the
  restart budget keeps the worker Quarantined and raises an operator
  signal instead of rebuild-looping.

## Recovery

Replacement worker built fresh (new runtime, empty per-worker state —
state loss is documented behavior), self-check (load pack, run trivial
handler) before `Ready`. Recovery of one worker never blocks admission
to healthy workers. Failed recovery retries with bounded backoff.

## Metrics (eligible-capacity truth)

Report per fleet and per worker: `workers_total`, `workers_eligible`,
`workers_quarantined`, `workers_draining`, `slots_live`,
`slots_capacity_eligible` (= Σ per-worker capacity over eligible workers
only), `slots_capacity_total`, queue pending per worker, quarantine
events, recovery attempts/failures, rejections by reason, drain
completed/aborted. A fleet-summed live-slot count must never be compared
against a single worker's capacity. Readiness endpoint: ready iff
≥1 eligible worker and no shared-integrity failure; body reports
eligible/total so degraded capacity is visible without failing ready.
Liveness stays process/listener only.

## Gap analysis vs PR #1436 head a7c15f45

1. Readiness is all-workers: `MultiEngineHealth::is_ready` requires
   `workers.iter().all(is_ready)` (`crates/q-runtime/src/serve.rs:341-343`)
   and `is_quarantined` is any-worker (`serve.rs:336-338`) — one
   quarantined worker fails fleet readiness despite healthy workers
   (Dot 88 blocking finding). Spec: ≥1 eligible.
2. Admission is quarantine/saturation-blind round-robin:
   `next_worker.fetch_add % worker_count` (`serve.rs:1173-1174`) binds
   ownership to possibly-quarantined workers; no eligible-set selection,
   no linearization check at bind. Dispatcher-level quarantine exists in
   `crates/q-capabilities/src/dispatch.rs:258-451` but serving path does
   not consult it.
3. Slot metric mismatch: `slots.live` sums all workers
   (`serve.rs:432-436`, `total_live_slots`) while `capacity` is
   `request_slot_capacity = limits.max_queue` single value
   (`crates/q-runtime/src/lib.rs:329,541`) — fleet live vs per-worker
   capacity (Dot finding). No eligible-capacity metric.
4. Engine health is binary poison flag only
   (`crates/q-engine-quickjs/src/lib.rs:61-70`): no Starting/Recovering/
   Draining/Saturated states, no recovery/replacement path in serving.
5. Per-worker state semantics undocumented for `service:N` handlers.
6. Existing conformance covers spawn + graceful drain
   (`crates/q-runtime/tests/runtime_conformance.rs:4550,4602`) but not
   quarantine isolation, admission race, or capacity metrics.

## Acceptance test matrix

| Invariant | Test |
|---|---|
| 1/4 quarantined, 3 keep serving, readiness stays ready degraded | new `fleet_quarantine_isolation` |
| No admission binds after quarantine linearization point | new `admission_quarantine_race` |
| Queued on quarantined settles once, typed, no re-dispatch | new (dispatcher: `settle_quarantined_drains_pending_jobs_for_typed_failure` exists) |
| Cancel vs completion: one terminal outcome, slot freed once | new `cancel_completion_race` |
| All quarantined → bounded 503 + reason, pending zero | extend `all_quarantined_means_no_selection` to serving |
| Saturation ≠ quarantine (reason + metric distinct) | new `saturation_not_quarantine` |
| Drain + quarantine: no admission reopen, deadline holds | new `drain_quarantine_precedence` |
| Recovery + shutdown: shutdown dominates | new `recovery_shutdown_dominance` |
| Poison request cannot cascade (retry cap / no retry) | new `poison_pill_no_cascade` |
| Eligible capacity metric correct incl. heterogeneous workers | new `eligible_capacity_metrics` |
| Per-worker state divergence documented + probed | extend service:4 conformance (state `[1,1,1,1,2,2,2,2]` probe exists) |
| Graceful drain in-flight completes | existing runtime_conformance drain test |

## D3 decision summary for owner

Approve default (per-worker isolation, fleet fail-closed only
shared-integrity / zero eligible), drain window default, and no-retry
posture — or choose stricter fleet failure knowing healthy capacity is
wasted on single-worker faults. Implementation starts after D3 +
rebase of #1436 onto current master; push/merge remain separate gates.
