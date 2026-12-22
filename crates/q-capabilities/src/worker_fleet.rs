//! Worker fleet reliability primitives (Packet 2 Phase 1, #1423).
//!
//! Spec: `docs/specs/worker-fleet-reliability.md` (D3 approved,
//! Astra 99/98). Phase 1 lands the contract primitives: the
//! per-worker state machine, generation-fenced identity, terminal
//! CAS settle-once, and invocation ownership binding. Phase 2 adds
//! the atomic AdmissionCoordinator + physical ledger. Phase 3 adds
//! bounded shutdown (B3: drain window, interrupt budget, forced
//! logical settlement; physical units stay charged until the worker
//! terminal ack) and the shared-integrity latch (B5/R1/R3: cause
//! scope, publication suppression, scope-matched revalidation only,
//! never automatic reopen). Replacement/backoff is Phase 4.
//!
//! Detector/operator wiring lives in q-runtime: an artifact
//! fingerprint detector latches `ArtifactIdentity` on mismatch,
//! and the authenticated operator surface (only when
//! `VELQU_OPERATOR_TOKEN` is set) produces revalidation proof
//! and restart-budget resets against this contract.
//! Phase 4 adds fresh replacement: a quarantined slot rebuilds as a
//! new generation through `Recovering` + self-check, under a
//! per-slot/fleet restart budget with backoff, reserving its base
//! physical footprint in the same ledger as admission so a stuck
//! predecessor defers replacement instead of oversubscribing the
//! aggregate bound (spec P1.3/P1.4, round-3/4 R2).

use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Mutex;

use crate::drain::DrainGate;

/// Generation-fenced worker identity (spec B4). `generation`
/// increments on every replacement; events bound to a stale
/// generation may settle only their own accounting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct WorkerIdentity {
    pub worker_index: usize,
    pub generation: u64,
}

/// Invocation ownership binding (spec B4): the exact generation that
/// owns one invocation. Invocation ids are never reused in-process.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct InvocationOwner {
    pub identity: WorkerIdentity,
    pub invocation_id: u64,
}

/// Per-worker state (spec state machine table).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkerState {
    Starting,
    Ready,
    Saturated,
    Quarantined,
    Recovering,
    Draining,
    Stopped,
}

impl WorkerState {
    /// Healthy = Ready or Saturated (saturation is load, not health).
    pub fn is_healthy(self) -> bool {
        matches!(self, WorkerState::Ready | WorkerState::Saturated)
    }

    /// Admission-eligible = Ready only.
    pub fn is_admission_eligible(self) -> bool {
        matches!(self, WorkerState::Ready)
    }
}

/// Events driving the worker state machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkerEvent {
    InitOk,
    InitFail,
    SaturationHighWatermark,
    SaturationLowWatermark,
    QuarantineFault,
    ReplacementBuildBegins,
    RecoveryOk,
    RecoveryFail,
    ShutdownSignal,
    DrainSettled,
}

/// Illegal transition: a contract violation, never silently coerced
/// (spec: log + shared-integrity evaluation at the call site).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IllegalTransition {
    pub from: WorkerState,
    pub event: WorkerEvent,
}

impl std::fmt::Display for IllegalTransition {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "illegal worker transition: {:?} on {:?}",
            self.from, self.event
        )
    }
}

impl std::error::Error for IllegalTransition {}

/// The normative transition table. `Quarantined -> Ready` directly
/// is illegal: recovery always passes Recovering (spec P1.3).
/// Shutdown dominates every non-Stopped state.
pub fn transition(from: WorkerState, event: WorkerEvent) -> Result<WorkerState, IllegalTransition> {
    use WorkerEvent as E;
    use WorkerState as S;
    let to = match (from, event) {
        (S::Starting, E::InitOk) => S::Ready,
        (S::Starting, E::InitFail) => S::Quarantined,
        (S::Ready, E::SaturationHighWatermark) => S::Saturated,
        (S::Saturated, E::SaturationLowWatermark) => S::Ready,
        (S::Ready | S::Saturated, E::QuarantineFault) => S::Quarantined,
        (S::Quarantined, E::ReplacementBuildBegins) => S::Recovering,
        (S::Recovering, E::RecoveryOk) => S::Ready,
        (S::Recovering, E::RecoveryFail) => S::Quarantined,
        (S::Draining, E::DrainSettled) => S::Stopped,
        // Shutdown dominates, including Recovering (recovery abandoned).
        (S::Stopped, E::ShutdownSignal) => S::Stopped,
        (_, E::ShutdownSignal) => S::Draining,
        _ => return Err(IllegalTransition { from, event }),
    };
    Ok(to)
}

/// Saturation hysteresis (spec P1.5): enter at capacity/queue bound,
/// leave only at or below floor(0.8 * bound) on both dimensions.
/// Returns the event to apply, if any, for the current state.
pub fn saturation_event(
    state: WorkerState,
    live_slots: u64,
    slot_capacity: u64,
    queue_depth: u64,
    queue_bound: u64,
) -> Option<WorkerEvent> {
    match state {
        WorkerState::Ready
            if (slot_capacity > 0 && live_slots >= slot_capacity)
                || (queue_bound > 0 && queue_depth >= queue_bound) =>
        {
            Some(WorkerEvent::SaturationHighWatermark)
        }
        WorkerState::Saturated
            if live_slots <= low_watermark(slot_capacity)
                && queue_depth <= low_watermark(queue_bound) =>
        {
            Some(WorkerEvent::SaturationLowWatermark)
        }
        _ => None,
    }
}

/// floor(0.8 * bound) without overflow at u64 extremes.
fn low_watermark(bound: u64) -> u64 {
    (bound / 5) * 4 + (bound % 5) * 4 / 5
}

/// One worker slot: identity + state, interior-synchronized so health
/// queries never take an engine mutex. Generation increments exactly
/// when a replacement completes recovery (Recovering -> Ready); the
/// recovering slot still carries the predecessor identity until then,
/// so stale-generation events stay fenced throughout the build.
pub struct WorkerSlot {
    inner: Mutex<(WorkerIdentity, WorkerState)>,
    transitions: std::sync::atomic::AtomicU64,
    illegal_transitions: std::sync::atomic::AtomicU64,
}

impl WorkerSlot {
    pub fn new(worker_index: usize) -> Self {
        WorkerSlot {
            inner: Mutex::new((
                WorkerIdentity {
                    worker_index,
                    generation: 0,
                },
                WorkerState::Starting,
            )),
            transitions: std::sync::atomic::AtomicU64::new(0),
            illegal_transitions: std::sync::atomic::AtomicU64::new(0),
        }
    }

    pub fn identity(&self) -> WorkerIdentity {
        self.inner.lock().unwrap().0
    }

    pub fn state(&self) -> WorkerState {
        self.inner.lock().unwrap().1
    }

    pub fn snapshot(&self) -> (WorkerIdentity, WorkerState) {
        *self.inner.lock().unwrap()
    }

    /// Apply one event atomically against identity+state. On
    /// RecoveryOk the generation increments in the same step, so no
    /// observer sees Ready under the predecessor generation.
    pub fn apply(
        &self,
        event: WorkerEvent,
    ) -> Result<(WorkerIdentity, WorkerState), IllegalTransition> {
        self.apply_inner(None, event)
    }

    /// Generation-aware transition (spec B4): an event bound to a
    /// stale generation must never mutate the replacement's state.
    pub fn apply_as(
        &self,
        identity: WorkerIdentity,
        event: WorkerEvent,
    ) -> Result<(WorkerIdentity, WorkerState), IllegalTransition> {
        self.apply_inner(Some(identity), event)
    }

    fn apply_inner(
        &self,
        expected: Option<WorkerIdentity>,
        event: WorkerEvent,
    ) -> Result<(WorkerIdentity, WorkerState), IllegalTransition> {
        let mut g = self.inner.lock().unwrap();
        if let Some(expected) = expected {
            if g.0 != expected {
                self.illegal_transitions.fetch_add(1, Ordering::Relaxed);
                return Err(IllegalTransition { from: g.1, event });
            }
        }
        match transition(g.1, event) {
            Ok(to) => {
                if event == WorkerEvent::RecoveryOk {
                    g.0.generation = g.0.generation.saturating_add(1);
                }
                g.1 = to;
                self.transitions.fetch_add(1, Ordering::Relaxed);
                Ok(*g)
            }
            Err(e) => {
                self.illegal_transitions.fetch_add(1, Ordering::Relaxed);
                Err(e)
            }
        }
    }

    /// True only if `owner` names this slot's current generation.
    /// A stale generation must never release a replacement's slots,
    /// alter its health, or settle its invocations (spec B4).
    pub fn is_current(&self, owner: InvocationOwner) -> bool {
        self.identity() == owner.identity
    }

    pub fn transition_count(&self) -> u64 {
        self.transitions.load(Ordering::Relaxed)
    }

    pub fn illegal_transition_count(&self) -> u64 {
        self.illegal_transitions.load(Ordering::Relaxed)
    }
}

/// Fleet gate snapshot (spec B1 formulas). Phase 1 computes the
/// gates from worker states; Phase 2 wires admission to them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FleetGateSnapshot {
    pub healthy_workers: usize,
    pub eligible_workers: usize,
    pub fleet_ready: bool,
    pub admission_allowed: bool,
}

pub fn fleet_gates(
    states: impl IntoIterator<Item = WorkerState>,
    draining: bool,
    shared_integrity_latched: bool,
) -> FleetGateSnapshot {
    let mut healthy = 0usize;
    let mut eligible = 0usize;
    for s in states {
        healthy += usize::from(s.is_healthy());
        eligible += usize::from(s.is_admission_eligible());
    }
    let fleet_ready = !draining && !shared_integrity_latched && healthy > 0;
    FleetGateSnapshot {
        healthy_workers: healthy,
        eligible_workers: eligible,
        fleet_ready,
        admission_allowed: fleet_ready && eligible > 0,
    }
}

/// Terminal outcome of one invocation (spec P1.7): exactly one
/// linearizes via CAS and is then immutable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalOutcome {
    Success,
    Failure,
    Cancelled,
    WorkerUnavailable,
    SharedIntegrityFailure,
}

impl TerminalOutcome {
    fn code(self) -> u8 {
        match self {
            TerminalOutcome::Success => 1,
            TerminalOutcome::Failure => 2,
            TerminalOutcome::Cancelled => 3,
            TerminalOutcome::WorkerUnavailable => 4,
            TerminalOutcome::SharedIntegrityFailure => 5,
        }
    }

    fn from_code(code: u8) -> Option<Self> {
        Some(match code {
            1 => TerminalOutcome::Success,
            2 => TerminalOutcome::Failure,
            3 => TerminalOutcome::Cancelled,
            4 => TerminalOutcome::WorkerUnavailable,
            5 => TerminalOutcome::SharedIntegrityFailure,
            _ => return None,
        })
    }
}

/// Terminal CAS cell: `try_settle` wins exactly once; every later
/// attempt observes the linearized outcome and cannot overturn it
/// (cancellation cannot overturn success and vice versa).
pub struct TerminalSettlement {
    code: AtomicU8,
}

impl Default for TerminalSettlement {
    fn default() -> Self {
        Self::new()
    }
}

impl TerminalSettlement {
    pub fn new() -> Self {
        TerminalSettlement {
            code: AtomicU8::new(0),
        }
    }

    /// Attempt the terminal transition. `Ok(outcome)` for the single
    /// winner; `Err(linearized)` for everyone else.
    pub fn try_settle(&self, outcome: TerminalOutcome) -> Result<TerminalOutcome, TerminalOutcome> {
        match self
            .code
            .compare_exchange(0, outcome.code(), Ordering::AcqRel, Ordering::Acquire)
        {
            Ok(_) => Ok(outcome),
            Err(existing) => Err(TerminalOutcome::from_code(existing)
                .expect("terminal code is only written by try_settle")),
        }
    }

    pub fn outcome(&self) -> Option<TerminalOutcome> {
        TerminalOutcome::from_code(self.code.load(Ordering::Acquire))
    }

    pub fn is_settled(&self) -> bool {
        self.outcome().is_some()
    }
}

/// Typed admission rejection (spec P1.6). Precedence under
/// simultaneity, highest first: shared-integrity > draining >
/// physical-capacity > saturated > no-eligible-worker.
/// Physical-capacity never masks no-eligible-worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AdmissionRejection {
    SharedIntegrity,
    Draining,
    PhysicalCapacity,
    Saturated,
    NoEligibleWorker,
    /// Start-time (Queued -> Running) revalidation failed: the
    /// reserved worker's generation moved or it left the eligible
    /// set between admission and dispatch. Start-only; never an
    /// admission-precedence reason.
    WorkerIneligible,
}

impl AdmissionRejection {
    pub fn as_str(self) -> &'static str {
        match self {
            AdmissionRejection::SharedIntegrity => "shared-integrity",
            AdmissionRejection::Draining => "draining",
            AdmissionRejection::PhysicalCapacity => "physical-capacity",
            AdmissionRejection::Saturated => "saturated",
            AdmissionRejection::NoEligibleWorker => "no-eligible-worker",
            AdmissionRejection::WorkerIneligible => "worker-ineligible",
        }
    }

    fn index(self) -> usize {
        match self {
            AdmissionRejection::SharedIntegrity => 0,
            AdmissionRejection::Draining => 1,
            AdmissionRejection::PhysicalCapacity => 2,
            AdmissionRejection::Saturated => 3,
            AdmissionRejection::NoEligibleWorker => 4,
            AdmissionRejection::WorkerIneligible => 5,
        }
    }
}

impl std::fmt::Display for AdmissionRejection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::error::Error for AdmissionRejection {}

/// Physical ledger snapshot. Invariant at every linearization
/// point: `live + reserved <= bound` (spec round-4 R2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LedgerSnapshot {
    /// Live units, including units whose caller already timed out /
    /// dropped but whose worker terminal ack has not arrived yet
    /// (`awaiting_ack` subset). A physical unit is released only
    /// by the worker terminal ack, never by caller abandonment.
    pub live: u64,
    pub reserved: u64,
    pub awaiting_ack: u64,
    pub bound: u64,
}

impl LedgerSnapshot {
    pub fn committed(self) -> u64 {
        self.live.saturating_add(self.reserved)
    }

    pub fn has_headroom(self) -> bool {
        self.committed() < self.bound
    }
}

/// Default drain window (spec D3/B3): 10s, configurable via
/// [`DrainConfig`].
pub const DEFAULT_DRAIN_WINDOW_MS: u64 = 10_000;
/// Default interruption budget after the drain window (spec B3):
/// logical settlement is forced at drain + interrupt expiry.
pub const DEFAULT_INTERRUPT_BUDGET_MS: u64 = 2_000;

/// Bounded-shutdown timing (spec B3). The drain deadline is fixed
/// when drain begins: quarantine, latch, or a repeated shutdown
/// signal never extends it. At drain expiry the interrupt phase
/// arms; at drain + interrupt expiry every still-unsettled
/// invocation is force-settled logically (`Cancelled`, counted
/// aborted) while its physical unit stays charged until the
/// worker terminal ack — a stuck handler cannot deadlock logical
/// shutdown and its resources are never reclaimed early.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DrainConfig {
    pub drain_window_ms: u64,
    pub interrupt_budget_ms: u64,
}

impl Default for DrainConfig {
    fn default() -> Self {
        DrainConfig {
            drain_window_ms: DEFAULT_DRAIN_WINDOW_MS,
            interrupt_budget_ms: DEFAULT_INTERRUPT_BUDGET_MS,
        }
    }
}

impl DrainConfig {
    pub fn new(drain_window_ms: u64, interrupt_budget_ms: u64) -> Self {
        DrainConfig {
            drain_window_ms,
            interrupt_budget_ms,
        }
    }

    /// Drain + interrupt: the logical-settlement bound.
    pub fn total_ms(self) -> u64 {
        self.drain_window_ms
            .saturating_add(self.interrupt_budget_ms)
    }
}

/// One trusted shutdown timeline (spec B3): a single `Instant`
/// captured once when the shutdown signal fires drives BOTH
/// boundaries — worker interruption is requested at
/// `interrupt_at()` (drain-window expiry, default T+10s) and forced
/// logical settlement plus the host connection abort happen at
/// `force_at()` (default T+12s). No component re-derives its own
/// start time: the coordinator deadlines, the interrupt request, the
/// host abort deadline, and the final drain poll all derive from
/// this one plan, so scheduling skew between watchers can neither
/// delay the interrupt boundary nor let the final poll run before
/// the coordinator deadline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShutdownPlan {
    started_at: std::time::Instant,
    config: DrainConfig,
}

impl ShutdownPlan {
    pub fn new(started_at: std::time::Instant, config: DrainConfig) -> Self {
        ShutdownPlan { started_at, config }
    }

    /// Capture the trusted start time now (signal receipt).
    pub fn start_now(config: DrainConfig) -> Self {
        ShutdownPlan::new(std::time::Instant::now(), config)
    }

    pub fn started_at(self) -> std::time::Instant {
        self.started_at
    }

    pub fn config(self) -> DrainConfig {
        self.config
    }

    /// Drain-window expiry: arm the interrupt phase and request
    /// worker interruption for still-unsettled work.
    pub fn interrupt_at(self) -> std::time::Instant {
        self.started_at + std::time::Duration::from_millis(self.config.drain_window_ms)
    }

    /// Drain + interrupt expiry: force-settle logically and abort
    /// straggler connections at the host layer. Physical units stay
    /// charged until their worker terminal ack.
    pub fn force_at(self) -> std::time::Instant {
        self.started_at + std::time::Duration::from_millis(self.config.total_ms())
    }
}

/// Shutdown phase. `LogicalSettled` proves only logical
/// settlement (`logical_pending == 0`); physical execution may
/// still be detached and charged (spec B3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DrainPhase {
    Serving,
    Draining,
    InterruptArmed,
    LogicalSettled,
}

impl DrainPhase {
    pub fn as_str(self) -> &'static str {
        match self {
            DrainPhase::Serving => "serving",
            DrainPhase::Draining => "draining",
            DrainPhase::InterruptArmed => "interrupt-armed",
            DrainPhase::LogicalSettled => "logical-settled",
        }
    }
}

/// Drain accounting snapshot. Completed = pending at drain begin
/// and caller-settled without forcing; aborted = force-settled
/// at expiry, queued work rejected by the drain/latch, or
/// caller-abandoned. Normally-completed work is never counted
/// aborted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DrainSnapshot {
    pub phase: DrainPhase,
    pub started_at_ms: Option<u64>,
    pub drain_deadline_ms: Option<u64>,
    pub logical_deadline_ms: Option<u64>,
    pub logical_pending: u64,
    pub physical_live: u64,
    pub completed: u64,
    pub aborted: u64,
    /// Distinct generations with started, unacked work once the
    /// interrupt phase has armed (operator signal, spec B3).
    pub stuck_generations: u64,
}

/// Restart budget + replacement policy (spec P1.3/P1.4, P1-B).
/// Defaults: per slot 5 replacements per rolling 10 minutes,
/// fleet cap 20 per rolling 10 minutes, backoff after a failed
/// build/self-check of 1s/2s/4s/8s/16s capped at 30s plus bounded
/// jitter, budget counter reset after a generation stays
/// continuously healthy (`Ready`/`Saturated`) for 10 minutes.
/// Exhaustion latches: rolling-window expiry alone never unlatches
/// a slot; only operator reset does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RestartConfig {
    pub per_slot_budget: u64,
    pub fleet_budget: u64,
    pub window_ms: u64,
    pub backoff_base_ms: u64,
    pub backoff_cap_ms: u64,
    pub stability_reset_ms: u64,
    /// Base physical footprint of one replacement generation
    /// (thread + runtime), charged in slot-equivalent ledger
    /// units in the same aggregate ledger as admission. The
    /// runtime sets this to one worker's slot capacity and sizes
    /// the bound as nominal capacity + one worker's capacity
    /// (the spec detached allowance), so one replacement can
    /// build beside a stuck predecessor but never past the bound.
    pub replacement_footprint_units: u64,
}

impl Default for RestartConfig {
    fn default() -> Self {
        RestartConfig {
            per_slot_budget: 5,
            fleet_budget: 20,
            window_ms: 600_000,
            backoff_base_ms: 1_000,
            backoff_cap_ms: 30_000,
            stability_reset_ms: 600_000,
            replacement_footprint_units: 1,
        }
    }
}

/// Self-check proof for a replacement generation (spec P1.3):
/// load pack, verify artifact identity, run a trivial handler,
/// verify slot/queue accounting at zero. Every leg must hold;
/// an incomplete proof fails the recovery exactly like a build
/// failure (back to `Quarantined` with backoff), never `Ready`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SelfCheckProof {
    pub pack_loaded: bool,
    pub artifact_identity_verified: bool,
    pub trivial_handler_ok: bool,
    pub accounting_zero: bool,
}

impl SelfCheckProof {
    pub fn is_complete(self) -> bool {
        self.pack_loaded
            && self.artifact_identity_verified
            && self.trivial_handler_ok
            && self.accounting_zero
    }
}

/// One in-flight replacement build, fenced by a monotonic
/// replacement id: completion/failure carrying a stale ticket
/// (superseded, abandoned by shutdown, or already resolved) is
/// rejected and mutates nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReplacementTicket {
    pub replacement_id: u64,
    pub worker_index: usize,
    /// The generation being replaced; the new generation is
    /// `predecessor.generation + 1` once recovery completes.
    pub predecessor: WorkerIdentity,
    pub footprint_units: u64,
}

/// Why a replacement attempt did not start. Deferred/backoff/
/// budget outcomes consume no restart budget and build nothing;
/// the slot stays `Quarantined` and healthy peers keep serving
/// (D3 isolation).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplacementRejection {
    /// Slot missing or not `Quarantined` (healthy, recovering,
    /// draining, stopped): nothing to replace.
    NotQuarantined,
    /// Shutdown dominates: recovery is abandoned, never started.
    Draining,
    /// Backoff after a failed build/self-check has not elapsed.
    Backoff { retry_at_ms: u64 },
    /// Per-slot restart budget exhausted and latched; only
    /// operator reset clears it (rolling expiry does not).
    BudgetExhausted,
    /// Fleet restart cap reached for the rolling window; retry
    /// after the window slides (does not latch the slot).
    FleetBudgetExhausted,
    /// The footprint reservation would break
    /// `live + reserved <= bound` — typically a stuck predecessor
    /// still holds detached work. Deferred, budget untouched,
    /// `replacement_deferred_physical_capacity` incremented.
    DeferredPhysicalCapacity,
}

impl ReplacementRejection {
    pub fn as_str(self) -> &'static str {
        match self {
            ReplacementRejection::NotQuarantined => "not-quarantined",
            ReplacementRejection::Draining => "draining",
            ReplacementRejection::Backoff { .. } => "backoff",
            ReplacementRejection::BudgetExhausted => "budget-exhausted",
            ReplacementRejection::FleetBudgetExhausted => "fleet-budget-exhausted",
            ReplacementRejection::DeferredPhysicalCapacity => {
                "replacement-deferred-physical-capacity"
            }
        }
    }
}

impl std::fmt::Display for ReplacementRejection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::error::Error for ReplacementRejection {}

/// Why a replacement resolution (complete/fail) was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplacementResolutionError {
    /// Ticket is not the slot's active build (stale, superseded,
    /// abandoned by shutdown, or already resolved).
    StaleTicket,
    /// Self-check proof incomplete: the slot returned to
    /// `Quarantined` with backoff and the footprint reservation
    /// was released exactly once.
    SelfCheckIncomplete,
    /// Shutdown linearized first: recovery abandoned.
    Draining,
}

impl std::fmt::Display for ReplacementResolutionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            ReplacementResolutionError::StaleTicket => "stale-replacement-ticket",
            ReplacementResolutionError::SelfCheckIncomplete => "self-check-incomplete",
            ReplacementResolutionError::Draining => "draining",
        })
    }
}

impl std::error::Error for ReplacementResolutionError {}

/// Per-slot recovery/restart-budget snapshot (spec metrics:
/// recovery attempts/failures, restart budget remaining,
/// replacement deferred count is fleet-level below).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReplacementSnapshot {
    pub worker_index: usize,
    pub identity: WorkerIdentity,
    pub state: WorkerState,
    /// Attempts inside the current rolling window.
    pub attempts_in_window: u64,
    pub budget_remaining: u64,
    pub consecutive_failures: u64,
    pub exhausted_latched: bool,
    pub next_attempt_at_ms: Option<u64>,
    pub recovering: bool,
}

/// One-lock replacement teardown accounting (Dot P2): active
/// builds, detached (unreaped) builds, and their charged
/// footprint sampled together, so the shutdown exit predicate
/// and the shutdown report can never disagree — a build that
/// detaches between two separate reads previously vanished
/// from the exit predicate (unresolved=0) while its detached
/// units appeared in the JSON.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ReplacementTeardownSnapshot {
    /// Builds with a ticket still active (awaiting
    /// joined/detached resolution).
    pub unresolved_builds: u64,
    /// Builds resolved detached: worker never reaped, no join
    /// proof exists. Shutdown is incomplete while nonzero.
    pub detached_builds: u64,
    /// Footprint units charged live for detached builds.
    pub detached_footprint_units: u64,
}

/// Per-worker row of the Phase 5 same-population metrics
/// snapshot: state, configured slot capacity (0 = unconfigured,
/// saturation not driven for this slot), committed invocation
/// units bound to the CURRENT generation (reserved queued +
/// started unacked), and restart-budget position — all sampled
/// under the one coordinator lock acquisition that produced the
/// enclosing [`FleetMetricsSnapshot`], so numerator and
/// denominator can never describe different populations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkerMetricsSnapshot {
    pub worker_index: usize,
    pub identity: WorkerIdentity,
    pub state: WorkerState,
    /// Configured slot capacity; meaningful only when
    /// `capacity_known` (0 there means a real zero is impossible:
    /// 0 is the unconfigured sentinel, never a configured cap).
    pub slot_capacity: u64,
    /// False = capacity unconfigured/undriven (Dot P2): this
    /// worker still admits on Ready, but its live units must
    /// never be subtracted from another worker's known capacity.
    pub capacity_known: bool,
    /// Reserved (queued, not started) units on this generation.
    pub queue_pending: u64,
    /// Committed units on this generation: queue_pending +
    /// started-but-unacked. This is the `slots_live` population
    /// unit — a reserved unit already occupies admission
    /// capacity, so `capacity_eligible - live_eligible` is the
    /// true admission headroom of the eligible population.
    pub slots_live: u64,
    pub attempts_in_window: u64,
    pub restart_budget_remaining: u64,
    pub consecutive_failures: u64,
    pub exhausted_latched: bool,
}

/// Phase 5 eligible-capacity truth (spec Metrics): ONE
/// consistent snapshot under one coordinator lock acquisition.
/// Worker counts, slot capacities, and live units are all
/// partitioned by the same per-worker states sampled in that
/// acquisition — a quarantined worker's live units land in
/// `slots_live_noneligible`, never in the eligible numerator.
/// Population discipline (Dot P2): `slots_live_total` /
/// `queue_pending_total` count CURRENT generations only, the
/// same population `slots_capacity_total` describes;
/// retired-generation committed units are reported separately
/// (`slots_live_retired` / `queue_pending_retired`) and retired
/// footprint as `retired_footprint_units` — neither ever enters
/// an admission denominator or a current-generation numerator.
/// Unknown capacity (Dot P2): a Ready worker with unconfigured
/// capacity still admits, so its live units are reported in
/// `slots_live_eligible_unknown_capacity`, never subtracted
/// from known capacity. `slots_available_for_admission` is
/// therefore KNOWN-capacity headroom only (eligible known
/// capacity minus eligible known-capacity live, bounded by
/// aggregate physical headroom); when
/// `admission_capacity_unknown` is true the true headroom may
/// exceed that figure by an unknown amount, so a zero there
/// never claims a mixed/all-unknown fleet has no headroom.
/// The flag is false when the hard physical bound (or
/// drain/latch) already caps true headroom at exactly the
/// known figure — unknown capacity cannot create headroom
/// past the bound. Nominal
/// capacity is never presented as admission-available. Zero
/// denominators are plain zeros here; ratio rendering (null,
/// never NaN/inf) is the caller's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FleetMetricsSnapshot {
    pub workers_total: usize,
    pub workers_healthy: usize,
    pub workers_eligible: usize,
    pub workers_saturated: usize,
    pub workers_quarantined: usize,
    pub workers_recovering: usize,
    pub workers_draining: usize,
    pub workers_starting: usize,
    pub workers_stopped: usize,
    pub fleet_ready: bool,
    pub admission_allowed: bool,
    pub draining: bool,
    pub shared_integrity_latched: bool,
    /// Latch episode epoch + injectable-clock timestamp + cause
    /// scopes when latched; `None`/empty when clear.
    pub latch_epoch: Option<u64>,
    pub latch_at_ms: Option<u64>,
    pub latch_causes: Vec<IntegrityCauseScope>,
    pub slots_capacity_total: u64,
    pub slots_capacity_healthy: u64,
    pub slots_capacity_eligible: u64,
    /// Current generations only (= eligible + noneligible).
    pub slots_live_total: u64,
    pub slots_live_eligible: u64,
    /// Current-generation noneligible live (retired excluded).
    pub slots_live_noneligible: u64,
    /// Committed units bound to retired generations.
    pub slots_live_retired: u64,
    /// Eligible live on workers with configured capacity.
    pub slots_live_eligible_known_capacity: u64,
    /// Eligible live on workers whose capacity is unknown.
    pub slots_live_eligible_unknown_capacity: u64,
    pub workers_eligible_unknown_capacity: usize,
    /// True only when an eligible worker's capacity is
    /// unknown AND true headroom may exceed
    /// `slots_available_for_admission` (physical bound not
    /// full, not draining/latched): the known figure is then
    /// a lower bound, not total headroom.
    pub admission_capacity_unknown: bool,
    /// Known-capacity eligible headroom (see struct docs).
    pub slots_available_for_admission: u64,
    /// Current generations only.
    pub queue_pending_total: u64,
    pub queue_pending_retired: u64,
    pub logical_pending: u64,
    pub ledger: LedgerSnapshot,
    /// bound - (live + reserved); the aggregate physical
    /// headroom every admission/replacement competes for.
    pub aggregate_physical_headroom: u64,
    /// Live units whose caller abandoned them, held to ack.
    pub detached_work_live: u64,
    /// Completed-replacement base footprint still charged for
    /// resident predecessor generations (join proof pending).
    pub retired_footprint_units: u64,
    pub generations_retired_live: u64,
    pub replacement_builds_unresolved: u64,
    pub detached_builds: u64,
    pub detached_footprint_units: u64,
    pub replacement_deferred_physical_capacity: u64,
    pub saturation_transitions: u64,
    /// Cumulative transitions into Quarantined (spec Metrics:
    /// quarantine events). Repeat/idempotent quarantine calls
    /// on an already-quarantined slot do not count; severity/
    /// class breakdown remains absent (no severity input on
    /// the quarantine path yet).
    pub quarantine_events: u64,
    pub delivered: u64,
    pub suppressed_untrusted: u64,
    /// Admission rejections by reason, index =
    /// `AdmissionRejection::index` order (shared-integrity,
    /// draining, physical-capacity, saturated,
    /// no-eligible-worker, worker-ineligible).
    pub rejections: [u64; 6],
    pub drain_completed: u64,
    pub drain_aborted: u64,
    pub workers: Vec<WorkerMetricsSnapshot>,
}

/// Shared-integrity cause scope (spec R3/B5). Classification is by
/// integrity scope, never by where first detected; a fault whose
/// scope cannot be proven worker-local is `Unknown` and fails
/// closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IntegrityCauseScope {
    ArtifactIdentity,
    SharedRegistry,
    OwnershipTracking,
    HostBug,
    Unknown,
}

impl IntegrityCauseScope {
    /// Stable index into a latch generation set (`[u64; 5]`).
    pub fn index(self) -> usize {
        match self {
            IntegrityCauseScope::ArtifactIdentity => 0,
            IntegrityCauseScope::SharedRegistry => 1,
            IntegrityCauseScope::OwnershipTracking => 2,
            IntegrityCauseScope::HostBug => 3,
            IntegrityCauseScope::Unknown => 4,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            IntegrityCauseScope::ArtifactIdentity => "artifact-identity",
            IntegrityCauseScope::SharedRegistry => "shared-registry",
            IntegrityCauseScope::OwnershipTracking => "ownership-tracking",
            IntegrityCauseScope::HostBug => "host-bug",
            IntegrityCauseScope::Unknown => "unknown",
        }
    }

    /// Scopes no in-process proof can clear (spec B5 table):
    /// reopening requires process restart on a fixed/patched
    /// build (ownership, host) or proof the scope is worker-local
    /// / the cause eliminated (unknown).
    pub fn requires_restart(self) -> bool {
        matches!(
            self,
            IntegrityCauseScope::OwnershipTracking
                | IntegrityCauseScope::HostBug
                | IntegrityCauseScope::Unknown
        )
    }
}

/// Trusted revalidation proof, matched to one cause scope (spec
/// R3) AND to the currently latched incident of that scope.
/// The proof binds `(latch_epoch, scope, generation_set)`: the epoch
/// identifies the latch episode, and `generation_set` (indexed by
/// [`IntegrityCauseScope::index`], 0 = not latched) must equal the
/// current set in [`IntegrityLatchSnapshot::generation_set`] exactly.
/// Every latch incident — including a later same-scope fault coalesced
/// into an already-latched cause, an added cause, or a partial clear —
/// changes the set, so proof produced against any earlier state is
/// stale and rejected before anything reopens. Artifact/registry verification proves only that
/// scope: an artifact proof can never clear an ownership, host, or
/// unknown latch. The boolean fields are the operator-attested proof
/// components the spec table requires; incomplete proof is rejected
/// with the latch unchanged. This layer cannot verify the underlying
/// artifact/registry itself — producing that evidence (bound to the
/// current latch generation) is the caller's trusted-revalidation
/// path (the authenticated operator surface in q-runtime).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RevalidationProof {
    ArtifactIdentity {
        coordinator_id: u64,
        latch_epoch: u64,
        generation_set: [u64; 5],
        artifact_reverified: bool,
        generations_replaced_self_checked: bool,
    },
    SharedRegistry {
        coordinator_id: u64,
        latch_epoch: u64,
        generation_set: [u64; 5],
        registry_rebuilt_checksum_verified: bool,
        cross_worker_consistency_verified: bool,
        generations_replaced_self_checked: bool,
    },
    OwnershipTracking {
        coordinator_id: u64,
        latch_epoch: u64,
        generation_set: [u64; 5],
        root_cause_fixed: bool,
        ownership_audit_passed: bool,
    },
    HostBug {
        coordinator_id: u64,
        latch_epoch: u64,
        generation_set: [u64; 5],
        patched_build_attested: bool,
        regression_self_check_passed: bool,
    },
    Unknown,
}

impl RevalidationProof {
    pub fn scope(self) -> IntegrityCauseScope {
        match self {
            RevalidationProof::ArtifactIdentity { .. } => IntegrityCauseScope::ArtifactIdentity,
            RevalidationProof::SharedRegistry { .. } => IntegrityCauseScope::SharedRegistry,
            RevalidationProof::OwnershipTracking { .. } => IntegrityCauseScope::OwnershipTracking,
            RevalidationProof::HostBug { .. } => IntegrityCauseScope::HostBug,
            RevalidationProof::Unknown => IntegrityCauseScope::Unknown,
        }
    }

    /// The latch binding this proof was produced against:
    /// `(epoch, generation_set)` where the set is indexed by
    /// [`IntegrityCauseScope::index`] (0 = scope not latched).
    /// `Unknown` carries none: it fails closed first.
    pub fn latch_binding(self) -> Option<(u64, u64, [u64; 5])> {
        match self {
            RevalidationProof::ArtifactIdentity {
                coordinator_id,
                latch_epoch,
                generation_set,
                ..
            }
            | RevalidationProof::SharedRegistry {
                coordinator_id,
                latch_epoch,
                generation_set,
                ..
            }
            | RevalidationProof::OwnershipTracking {
                coordinator_id,
                latch_epoch,
                generation_set,
                ..
            }
            | RevalidationProof::HostBug {
                coordinator_id,
                latch_epoch,
                generation_set,
                ..
            } => Some((coordinator_id, latch_epoch, generation_set)),
            RevalidationProof::Unknown => None,
        }
    }

    fn is_complete(self) -> bool {
        match self {
            // `latch_epoch`/`generation_set` are the incident binding,
            // already checked exactly before completeness is consulted.
            RevalidationProof::ArtifactIdentity {
                coordinator_id: _,
                latch_epoch: _,
                generation_set: _,
                artifact_reverified,
                generations_replaced_self_checked,
            } => artifact_reverified && generations_replaced_self_checked,
            RevalidationProof::SharedRegistry {
                coordinator_id: _,
                latch_epoch: _,
                generation_set: _,
                registry_rebuilt_checksum_verified,
                cross_worker_consistency_verified,
                generations_replaced_self_checked,
            } => {
                registry_rebuilt_checksum_verified
                    && cross_worker_consistency_verified
                    && generations_replaced_self_checked
            }
            // Restart-required scopes are rejected before this is
            // consulted; completeness never opens them in-process.
            RevalidationProof::OwnershipTracking { .. }
            | RevalidationProof::HostBug { .. }
            | RevalidationProof::Unknown => false,
        }
    }
}

/// Why a revalidation attempt was rejected. The latch is
/// unchanged in every case.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RevalidationError {
    NotLatched,
    OperatorAuthorizationRequired,
    ScopeMismatch,
    RequiresRestart,
    /// The proof was produced against an earlier latch incident of
    /// the same scope (a later fault minted a new generation, or the
    /// incident it names already cleared and a new one latched).
    /// Rejected before reopening; re-produce proof against the
    /// current generation.
    StaleProof,
    IncompleteProof,
    /// The runtime still holds current evidence of the fault
    /// (Dot P1): e.g. an artifact-identity revalidation while a
    /// current generation still reports a loaded fingerprint
    /// other than the frozen pack. Operator attestation alone
    /// never overrides live contrary evidence; repair (every
    /// generation replaced + self-checked) must be verified
    /// against current runtime state first.
    RepairNotVerified,
}

impl std::fmt::Display for RevalidationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            RevalidationError::NotLatched => "shared-integrity latch is not set",
            RevalidationError::OperatorAuthorizationRequired => {
                "revalidation requires operator authorization"
            }
            RevalidationError::ScopeMismatch => {
                "revalidation proof scope does not match the latched cause scope"
            }
            RevalidationError::RequiresRestart => {
                "latched cause scope cannot be cleared in-process; restart required"
            }
            RevalidationError::StaleProof => {
                "revalidation proof was produced against an outdated latch generation"
            }
            RevalidationError::IncompleteProof => "revalidation proof is incomplete",
            RevalidationError::RepairNotVerified => {
                "runtime still holds current evidence of the fault; \
                 verified repair required before revalidation"
            }
        })
    }
}

impl std::error::Error for RevalidationError {}

/// Successful scope-matched revalidation. With multiple latched
/// causes, clearing one leaves the fleet latched
/// (`PartiallyCleared`); the latch clears only when the last
/// cause clears, in the same linearization. `Reopened` names the
/// LATCH clearing, not admission: if a drain is separately in
/// progress admission stays closed, reported honestly via
/// `admission_still_draining` instead of implying reopen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RevalidationOutcome {
    Reopened {
        latch_duration_ms: u64,
        admission_still_draining: bool,
    },
    PartiallyCleared {
        remaining: Vec<IntegrityCauseScope>,
    },
}

/// One currently latched cause incident. `generation` is minted
/// fresh for every latch incident of the scope — a later same-scope
/// fault coalesced into the latched cause replaces it — and trusted
/// revalidation proof must name exactly this generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LatchedCauseSnapshot {
    pub scope: IntegrityCauseScope,
    pub generation: u64,
    /// When this incident latched (injectable-clock milliseconds).
    pub latched_at_ms: u64,
}

/// Latched shared-integrity record (spec B5): cause scope(s) +
/// evidence + timestamp, and the affected-invocation accounting
/// for operator reconciliation. Results published before the
/// latch cannot be retracted and are not counted affected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IntegrityLatchSnapshot {
    /// Unique identity of the coordinator instance that minted
    /// this latch, mixed with a per-process incarnation nonce
    /// (Dot P2) so it does not repeat across a service restart.
    /// Epoch/generation counters restart per instance, so proof
    /// must bind this id too — proof produced against another
    /// coordinator or an earlier process incarnation (even with
    /// identical epoch and generation set) is stale here. The
    /// full u64 range is used: JSON surfaces must carry it as a
    /// string, never a number (f64 precision).
    pub coordinator_id: u64,
    /// Latch episode identity: minted when the latch goes from clear
    /// to latched, never reused in-process. Revalidation proof binds
    /// this epoch together with the generation set below.
    pub epoch: u64,
    pub causes: Vec<IntegrityCauseScope>,
    /// Per-cause incident generations, parallel to `causes`.
    pub cause_generations: Vec<LatchedCauseSnapshot>,
    pub evidence: String,
    pub latched_at_ms: u64,
    /// Invocations whose unpublished delivery the latch
    /// suppressed as untrusted.
    pub affected_unpublished: u64,
    /// Queued invocations settled typed `SharedIntegrityFailure`.
    pub queued_settled: u64,
}

impl IntegrityLatchSnapshot {
    /// The generation set revalidation proof must bind exactly:
    /// indexed by [`IntegrityCauseScope::index`], 0 = not latched.
    pub fn generation_set(&self) -> [u64; 5] {
        let mut set = [0u64; 5];
        for cause in &self.cause_generations {
            set[cause.scope.index()] = cause.generation;
        }
        set
    }
}

/// Delivery state, recorded independently of the committed
/// terminal outcome (spec R1). Suppression never rewrites the
/// terminal outcome and a suppressed result is never resurrected
/// by later revalidation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryState {
    Unpublished,
    Delivered,
    SuppressedUntrusted,
    /// Caller gone / typed rejection instead of a result: no
    /// publication will happen.
    Abandoned,
}

impl DeliveryState {
    pub fn as_str(self) -> &'static str {
        match self {
            DeliveryState::Unpublished => "unpublished",
            DeliveryState::Delivered => "delivered",
            DeliveryState::SuppressedUntrusted => "suppressed_untrusted",
            DeliveryState::Abandoned => "abandoned",
        }
    }
}

/// Result-publication linearization outcome (spec R1): whichever
/// of publication / latch linearizes first wins.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PublicationDecision {
    Delivered,
    SuppressedUntrusted,
    /// Force-settled at drain expiry: the result must not be
    /// delivered as a normal completion.
    DrainAborted,
    Abandoned,
    /// No terminal outcome yet: nothing to publish.
    NotSettled,
    /// Record already cleaned up (acked + delivery final) or
    /// never existed. Never a delivery authorization.
    UnknownAdmission,
}

impl PublicationDecision {
    pub fn is_delivered(self) -> bool {
        matches!(self, PublicationDecision::Delivered)
    }
}

/// Typed outcome of the dispatch gate (`Admission::dispatch_if_live`):
/// the caller must label a refusal by its actual reason (Astra P2) —
/// a shared-integrity refusal is `503 shared-integrity`, never
/// misreported as draining.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DispatchOutcome {
    /// The enqueue closure ran exactly once.
    Dispatched,
    /// Refused by the shared-integrity fence (latched, suppressed,
    /// or integrity-tainted record); settled typed
    /// `SharedIntegrityFailure` under the coordinator lock.
    RefusedSharedIntegrity,
    /// Refused because the owning generation is quarantined /
    /// recovering / replaced; settled typed `WorkerUnavailable`
    /// under the coordinator lock. Never misreported as draining.
    RefusedWorkerUnavailable,
    /// Refused because the admission is no longer live dispatchable
    /// work (terminal, drain-forced, acked, never started, or its
    /// delivery already finalized — only `Unpublished` may dispatch).
    RefusedNotLive,
}

impl DispatchOutcome {
    pub fn is_dispatched(self) -> bool {
        matches!(self, DispatchOutcome::Dispatched)
    }
}

/// One invocation's coordinator record snapshot: terminal outcome
/// and delivery are separate facts (spec R1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvocationSnapshot {
    pub admission_id: u64,
    pub owner: InvocationOwner,
    pub terminal: Option<TerminalOutcome>,
    pub delivery: DeliveryState,
    pub started: bool,
    pub physical_acked: bool,
    pub drain_forced: bool,
    /// Still unsettled when the drain window expired: worker
    /// interruption was requested for this invocation, so its
    /// settlement counts aborted, never completed.
    pub interrupt_requested: bool,
}

struct InvocationRecord {
    owner: InvocationOwner,
    terminal: Option<TerminalOutcome>,
    delivery: DeliveryState,
    started: bool,
    physical_acked: bool,
    drain_forced: bool,
    interrupt_requested: bool,
    pending_at_drain: bool,
    /// Stamped by a shared-integrity latch that linearized while
    /// this invocation was unsettled, whatever its delivery
    /// state then was (Astra P2): a record already `Abandoned`
    /// before the latch is not rewritten to
    /// `SuppressedUntrusted`, so the delivery state alone cannot
    /// fence its first dispatch after a valid reopen. This flag
    /// is never cleared.
    integrity_tainted: bool,
}

struct LatchRecord {
    epoch: u64,
    causes: Vec<LatchedCauseSnapshot>,
    evidence: String,
    latched_at_ms: u64,
    affected_unpublished: u64,
    queued_settled: u64,
}

struct DrainRecord {
    // Nanosecond deadlines: the coordinator classification
    // boundary must never precede the plan's precise interrupt /
    // force `Instant` (millisecond flooring of the plan start
    // armed interrupt marking up to <1ms early). Snapshot fields
    // report these floored to ms; classification uses ns.
    started_at_ns: u64,
    drain_deadline_ns: u64,
    logical_deadline_ns: u64,
    phase: DrainPhase,
    interrupt_armed: bool,
    completed: u64,
    aborted: u64,
}

/// How a terminal settlement counts against drain accounting.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SettleKind {
    Completed,
    Aborted,
}

/// One completed replacement's live base-footprint charge,
/// held against its predecessor generation until ack-zero
/// and join proof both hold (Dot P2).
struct LiveFootprint {
    predecessor: WorkerIdentity,
    units: u64,
    predecessor_joined: bool,
}

/// Per-slot Phase 4 recovery state. Attempt timestamps are
/// bounded by the restart budget (an attempt is recorded only
/// when it starts, and starting requires window count below
/// budget), so retention cannot grow without bound.
#[derive(Default)]
struct SlotRecovery {
    attempts: std::collections::VecDeque<u64>,
    consecutive_failures: u64,
    next_attempt_at_ms: Option<u64>,
    exhausted_latched: bool,
    /// When the current generation became healthy; cleared on
    /// quarantine. Drives the stability budget reset.
    healthy_since_ms: Option<u64>,
    /// The one active build for this slot, if `Recovering`.
    /// Physical ownership: the ticket (and its footprint
    /// reservation) stays here until the driver resolves it
    /// joined/detached — drain only revokes publish eligibility
    /// (`drain_abandoned`), never the charge (Dot P2).
    active: Option<ReplacementTicket>,
    /// Drain linearized while `active` was building: install /
    /// `complete_replacement` is refused, but the ticket remains
    /// resolvable via fail / fail-detached so an unreaped build
    /// stays charged and visible in shutdown accounting.
    drain_abandoned: bool,
    /// Footprint units still charged live for completed
    /// replacements whose predecessor generation is still
    /// resident, keyed by predecessor generation (Dot P2): a
    /// second replacement must never overwrite the first
    /// predecessor's charge entry, or that charge could never
    /// be released. An entry releases only when BOTH facts
    /// hold for its own predecessor: started/unacked request
    /// units reached zero (ack release) AND the predecessor
    /// thread/runtime was proven joined (join release) — an
    /// idle predecessor, or one whose last ack lands before
    /// deferred cleanup/TLS teardown hangs, still occupies
    /// its base footprint until join (spec aggregate bound
    /// covers resident retired generations).
    live_footprints: Vec<LiveFootprint>,
    /// Join proofs reported before the corresponding footprint
    /// entry exists (driver reaped the predecessor before
    /// `complete_replacement` linearized). Consumed when the
    /// entry is created; only recorded for the slot's current
    /// identity, so a duplicate report for an already-released
    /// generation cannot accumulate here.
    joined_generations: Vec<WorkerIdentity>,
    /// Footprint units of failed builds whose worker could not
    /// be reaped (bounded load/self-check timeout, detached
    /// teardown): charged live permanently — the physical
    /// worker may still exist, so its footprint is never
    /// reclaimed on hope (Dot P2). Bounded by the restart
    /// budget that authorized each attempt.
    detached_footprints: Vec<(u64, u64)>,
}

/// Committed load of one generation, maintained incrementally
/// (Dot P2): updated at reservation (+queue/+live), start
/// (-queue), and physical ack (-live) — never recomputed by
/// scanning records on the request path. `live - queue` is
/// started-but-unacked. An entry is removed when it reaches
/// zero, so the map is bounded by generations with outstanding
/// committed work (current + retired), never by history.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct GenerationLoad {
    queue_pending: u64,
    slots_live: u64,
}

struct CoordinatorInner {
    coordinator_id: u64,
    slots: Vec<std::sync::Arc<WorkerSlot>>,
    restart_config: RestartConfig,
    recovery: Vec<SlotRecovery>,
    fleet_attempts: std::collections::VecDeque<u64>,
    next_replacement_id: u64,
    replacement_deferred_count: u64,
    cursor: usize,
    /// Per-slot admission slot capacity (Phase 5); 0 =
    /// unconfigured (saturation not driven, capacity unknown).
    slot_capacities: Vec<u64>,
    saturation_transitions: u64,
    quarantine_events: u64,
    drain_config: DrainConfig,
    drain: Option<DrainRecord>,
    /// Caller-sampled drain signal applied via `apply_gates_locked`
    /// before the trusted plan's `begin_drain_plan` linearized.
    /// Admission/readiness refuse from this flag, but it carries
    /// NO deadlines: only `begin_drain_plan` (the one trusted
    /// shutdown instant) may start the drain clock. Letting a
    /// racing admit/start that sampled `draining=true` begin the
    /// drain itself would anchor deadlines at that request's
    /// instant — arbitrarily late under coordinator-lock
    /// contention — instead of the plan's.
    drain_signalled: bool,
    /// Published-plan fence (Dot P2): the signal thread stores
    /// the trusted shutdown plan here BEFORE publishing the host
    /// deadline and before `begin_drain_plan` takes this mutex.
    /// The store is lock-free (`OnceLock`), so publication never
    /// blocks on coordinator contention; every expiry-sensitive
    /// mutation that later acquires this mutex installs the
    /// drain record from the published plan first
    /// (`install_published_plan_locked`), so a latch/settle that
    /// wins the lock after the force deadline — before either
    /// `begin_drain_plan` caller — still linearizes against the
    /// plan's deadlines instead of settling queued work as if
    /// no drain existed.
    plan_fence: std::sync::Arc<std::sync::OnceLock<ShutdownPlan>>,
    integrity_latch: Option<LatchRecord>,
    /// Next latch-incident generation. Minted per incident (never
    /// reused in-process, starts at 1 so 0 is never a valid proof
    /// generation); saturates at `u64::MAX`, at which point proof
    /// binding fails closed rather than wrapping onto an old proof.
    next_latch_generation: u64,
    /// Next latch-episode epoch (clear -> latched), same minting
    /// discipline as generations.
    next_latch_epoch: u64,
    /// Per-admission terminal + delivery records, keyed by the
    /// coordinator-unique admission id. A record is removed once
    /// acked with a terminal outcome and a final delivery state;
    /// retention is therefore bounded by live/reserved ledger
    /// units plus acked invocations whose caller has not yet
    /// published or abandoned delivery.
    records: std::collections::HashMap<u64, InvocationRecord>,
    /// Per-generation committed-load counters (see
    /// `GenerationLoad`): admission/gates/metrics read these in
    /// O(workers + generations-with-outstanding-work), never
    /// O(workers x records) under the admission mutex.
    generation_load: std::collections::HashMap<WorkerIdentity, GenerationLoad>,
    /// Incremental count of records with no terminal outcome.
    /// Maintained at record creation (+1) and at the single
    /// terminal transition in `settle_record_locked` (-1), so
    /// drain settlement checks are O(1) instead of rescanning
    /// every record per settlement — force-settling N stragglers
    /// under this mutex is O(N), not O(N^2).
    logical_pending_count: u64,
    /// How many times the interrupt-marking record scan ran.
    /// Must stay 1 per drain: re-scanning on every settlement
    /// during the interrupt budget is O(N^2) under this mutex.
    interrupt_mark_scans: u64,
    delivered_count: u64,
    suppressed_count: u64,
    /// Monotonic epoch for the no-argument drain/latch entry
    /// points; `*_at` variants take an injectable monotonic
    /// millisecond clock for deterministic temporal tests.
    epoch: std::time::Instant,
    live: u64,
    reserved: u64,
    bound: u64,
    rejections: [u64; 6],
    /// Live units whose caller already abandoned them (outer
    /// timeout / future drop), held until the worker terminal
    /// ack. Keyed by the coordinator-unique admission id, NOT by
    /// owner: two admissions can carry the same InvocationOwner
    /// (caller invocation-id reuse/wrap on the same generation),
    /// and an owner-keyed set would collapse their pending acks
    /// into one entry, leaking the second unit against the bound
    /// forever.
    pending_terminal_acks: std::collections::HashMap<u64, InvocationOwner>,
    /// Next coordinator-unique admission id. Never reused;
    /// `u64::MAX` is the exhausted sentinel and is never issued
    /// (admission then fails closed instead of colliding).
    next_admission_id: u64,
}

impl CoordinatorInner {
    /// Prune attempt timestamps at/before the rolling-window
    /// edge. Pruning never unlatches exhaustion (spec P1-B).
    fn prune_attempts(attempts: &mut std::collections::VecDeque<u64>, now_ms: u64, window_ms: u64) {
        while let Some(&t) = attempts.front() {
            if now_ms.saturating_sub(t) >= window_ms {
                attempts.pop_front();
            } else {
                break;
            }
        }
    }

    /// Live-window attempt count WITHOUT mutating retention
    /// (Dot P3): observations (metrics/replacement snapshots)
    /// must not prune — an injectable clock sampled far in the
    /// future would otherwise destroy history a later decision
    /// at an earlier instant still needs. Pruning stays a
    /// decision-point act (`begin_replacement`). Same window
    /// predicate as `prune_attempts`: age >= window is out.
    fn attempts_in_window(
        attempts: &std::collections::VecDeque<u64>,
        now_ms: u64,
        window_ms: u64,
    ) -> u64 {
        attempts
            .iter()
            .filter(|&&t| now_ms.saturating_sub(t) < window_ms)
            .count() as u64
    }

    /// Stability reset (spec P1-B): a generation continuously
    /// healthy for `stability_reset_ms` clears the slot's
    /// attempt history, failure streak, backoff, and latched
    /// exhaustion. Evaluated at quarantine time, the last
    /// instant the healthy interval is observable.
    fn apply_stability_reset_locked(&mut self, idx: usize, now_ms: u64) {
        let Some(rec) = self.recovery.get_mut(idx) else {
            return;
        };
        if let Some(since) = rec.healthy_since_ms {
            if now_ms.saturating_sub(since) >= self.restart_config.stability_reset_ms {
                rec.attempts.clear();
                rec.consecutive_failures = 0;
                rec.next_attempt_at_ms = None;
                rec.exhausted_latched = false;
            }
        }
    }

    /// Quarantine transition with recovery bookkeeping: the
    /// healthy interval ends here (stability reset evaluated
    /// first). Caller holds the coordinator lock.
    fn quarantine_locked(&mut self, idx: usize, now_ms: u64) {
        let Some(slot) = self.slots.get(idx) else {
            return;
        };
        if matches!(slot.state(), WorkerState::Ready | WorkerState::Saturated) {
            self.apply_stability_reset_locked(idx, now_ms);
            if self.slots[idx].apply(WorkerEvent::QuarantineFault).is_ok() {
                self.quarantine_events = self.quarantine_events.saturating_add(1);
            }
            if let Some(rec) = self.recovery.get_mut(idx) {
                rec.healthy_since_ms = None;
            }
        }
    }

    /// Release a completed replacement's live footprint charge
    /// once its predecessor is provably gone: join proof
    /// reported for that generation AND no started, unacked
    /// records bound to it (Dot P2). Ack-zero alone never
    /// releases — the retired thread/runtime is still resident
    /// until joined. Called from every terminal-ack path, at
    /// completion, and on join-proof report.
    fn release_footprints_locked(&mut self) {
        for idx in 0..self.recovery.len() {
            let mut i = 0;
            while i < self.recovery[idx].live_footprints.len() {
                let entry = &self.recovery[idx].live_footprints[i];
                let predecessor = entry.predecessor;
                // Started-but-unacked on that generation, from
                // the incremental counter (no record scan).
                let predecessor_live = self
                    .generation_load
                    .get(&predecessor)
                    .is_some_and(|load| load.slots_live > load.queue_pending);
                if predecessor_live || !entry.predecessor_joined {
                    i += 1;
                } else {
                    let units = entry.units;
                    self.live = self.live.saturating_sub(units);
                    self.recovery[idx].live_footprints.remove(i);
                }
            }
        }
    }

    /// Committed load of one slot's CURRENT generation:
    /// (queue_pending, slots_live) from the incremental
    /// per-generation counter — O(1), no record scan (Dot P2).
    /// Retired-generation work lives under its own identity
    /// key and never counts toward the successor's saturation
    /// or eligible live.
    fn slot_load_locked(&self, idx: usize) -> (u64, u64) {
        let Some(slot) = self.slots.get(idx) else {
            return (0, 0);
        };
        self.generation_load
            .get(&slot.identity())
            .map(|load| (load.queue_pending, load.slots_live))
            .unwrap_or((0, 0))
    }

    /// Reservation transition for the load counter: one queued
    /// committed unit on `identity`. Called exactly once per
    /// admission record creation.
    fn note_reserved_locked(&mut self, identity: WorkerIdentity) {
        let load = self.generation_load.entry(identity).or_default();
        load.queue_pending = load.queue_pending.saturating_add(1);
        load.slots_live = load.slots_live.saturating_add(1);
    }

    /// Start transition: queued -> started (live unchanged).
    /// Idempotent via the record's `started` flag, the single
    /// linearization of that transition.
    fn mark_started_locked(&mut self, admission_id: u64) {
        let Some(record) = self.records.get_mut(&admission_id) else {
            return;
        };
        if record.started {
            return;
        }
        record.started = true;
        let identity = record.owner.identity;
        if let Some(load) = self.generation_load.get_mut(&identity) {
            load.queue_pending = load.queue_pending.saturating_sub(1);
        }
    }

    /// Physical-ack transition: the committed unit leaves its
    /// generation's counter (and the queue count if it never
    /// started). Idempotent via `physical_acked`; every ack /
    /// unwind / drop path funnels through here so the counter
    /// can never drift from the records. Syncs saturation for
    /// the affected slot only when it still carries that
    /// generation (a retired ack never touches the successor).
    fn mark_physical_acked_locked(&mut self, admission_id: u64) {
        let Some(record) = self.records.get_mut(&admission_id) else {
            return;
        };
        if record.physical_acked {
            return;
        }
        record.physical_acked = true;
        let identity = record.owner.identity;
        let was_queued = !record.started;
        let drained = match self.generation_load.get_mut(&identity) {
            Some(load) => {
                load.slots_live = load.slots_live.saturating_sub(1);
                if was_queued {
                    load.queue_pending = load.queue_pending.saturating_sub(1);
                }
                load.slots_live == 0 && load.queue_pending == 0
            }
            None => false,
        };
        if drained {
            self.generation_load.remove(&identity);
        }
        if self
            .slots
            .get(identity.worker_index)
            .is_some_and(|slot| slot.identity() == identity)
        {
            self.sync_slot_saturation_locked(identity.worker_index);
        }
    }

    /// Drive one slot's Ready<->Saturated hysteresis (spec
    /// P1.5) from its counter load. Unconfigured slots
    /// (capacity 0) are never driven.
    fn sync_slot_saturation_locked(&mut self, idx: usize) {
        let capacity = self.slot_capacities.get(idx).copied().unwrap_or(0);
        if capacity == 0 {
            return;
        }
        let Some(slot) = self.slots.get(idx) else {
            return;
        };
        let state = slot.state();
        if !matches!(state, WorkerState::Ready | WorkerState::Saturated) {
            return;
        }
        let (queue, live) = self.slot_load_locked(idx);
        if let Some(event) = saturation_event(state, live, capacity, queue, capacity) {
            if self.slots[idx].apply(event).is_ok() {
                self.saturation_transitions += 1;
            }
        }
    }

    /// Sync every slot's saturation at a decision point that
    /// observes eligibility (admission, gates, metrics):
    /// O(workers) counter lookups, zero record scans (Dot P2),
    /// so a slot filled/drained since the last decision is
    /// correct in THIS decision's snapshot. Load transitions
    /// also sync their affected slot immediately
    /// (reservation/ack), making this a cheap belt over state
    /// changes applied outside load transitions.
    fn sync_saturation_locked(&mut self) {
        for idx in 0..self.slots.len() {
            self.sync_slot_saturation_locked(idx);
        }
    }

    fn ledger(&self) -> LedgerSnapshot {
        LedgerSnapshot {
            live: self.live,
            reserved: self.reserved,
            awaiting_ack: self.pending_terminal_acks.len() as u64,
            bound: self.bound,
        }
    }

    fn states(&self) -> Vec<WorkerState> {
        self.slots.iter().map(|s| s.state()).collect()
    }

    fn draining(&self) -> bool {
        self.drain.is_some() || self.drain_signalled
    }

    fn latched(&self) -> bool {
        self.integrity_latch.is_some()
    }

    fn now_ms(&self) -> u64 {
        self.ms_at(std::time::Instant::now())
    }

    /// Injectable-clock milliseconds for an explicit instant,
    /// relative to this coordinator's epoch.
    fn ms_at(&self, instant: std::time::Instant) -> u64 {
        u64::try_from(instant.saturating_duration_since(self.epoch).as_millis()).unwrap_or(u64::MAX)
    }

    fn now_ns(&self) -> u64 {
        self.ns_at(std::time::Instant::now())
    }

    /// Nanosecond clock for drain classification: no flooring
    /// below the plan's precise boundary instants.
    fn ns_at(&self, instant: std::time::Instant) -> u64 {
        u64::try_from(instant.saturating_duration_since(self.epoch).as_nanos()).unwrap_or(u64::MAX)
    }

    /// Drain expiry under the coordinator mutex (caller holds it):
    /// interrupt arming + marking at drain expiry, forced logical
    /// settlement at drain + interrupt expiry.
    fn poll_drain_locked(&mut self, now_ns: u64) -> DrainSnapshot {
        self.advance_drain_locked(now_ns);
        self.drain_snapshot()
    }

    /// Deadline preflight for every EXTERNAL terminal-entry
    /// path (Dot P2): install the published plan and advance
    /// expiry to now before the caller writes any terminal
    /// outcome. Without it, a Drop / start refusal / detach /
    /// ack that wins this mutex after the force deadline —
    /// before either `begin_drain_plan` caller installs the
    /// drain — settles directly via `settle_record_locked`
    /// with `pending_at_drain` still false: the record commits
    /// `Cancelled` with no `drain_forced` flag and no aborted
    /// count, and installing the drain afterwards excludes the
    /// already-terminal record, so the shutdown report
    /// undercounts aborted work. The force-settlement loop
    /// inside `advance_drain_locked` and the latch's queued
    /// settlement use the internal `settle_record_locked`
    /// primitive directly (they already advanced), so this
    /// preflight cannot recurse.
    fn deadline_preflight_locked(&mut self) {
        let now_ns = self.now_ns();
        self.advance_drain_locked(now_ns);
    }

    /// Install the drain record from the published shutdown
    /// plan, if one was published and no drain record exists
    /// yet. Anchored at the plan's start instant, never at the
    /// installing call's instant. Idempotent.
    fn install_published_plan_locked(&mut self) {
        if self.drain.is_none() {
            if let Some(plan) = self.plan_fence.get() {
                let started_ns = self.ns_at(plan.started_at());
                self.begin_drain_locked(started_ns);
            }
        }
    }

    /// Advance drain expiry without building a snapshot. Hot
    /// paths (settle/publish) call this: snapshot construction
    /// scans records for stuck generations, and doing that per
    /// settlement during the interrupt budget is O(N^2) under
    /// the coordinator mutex.
    fn advance_drain_locked(&mut self, now_ns: u64) {
        // A published plan is visible here even if neither
        // begin_drain_plan caller has linearized yet (Dot P2):
        // install it so expiry below force-settles at the
        // plan's deadlines.
        self.install_published_plan_locked();
        let (drain_deadline, logical_deadline, settled, armed) = match &self.drain {
            None => return,
            Some(d) => (
                d.drain_deadline_ns,
                d.logical_deadline_ns,
                d.phase == DrainPhase::LogicalSettled,
                d.interrupt_armed,
            ),
        };
        if settled {
            return;
        }
        if now_ns >= drain_deadline && !armed {
            // Interrupt boundary crossed: every still-unsettled
            // invocation gets worker interruption requested by the
            // shutdown driver; mark it here, under the same lock,
            // so a settlement racing the request still counts
            // aborted and never completed.
            self.interrupt_mark_scans = self.interrupt_mark_scans.saturating_add(1);
            for record in self.records.values_mut() {
                if record.terminal.is_none() {
                    record.interrupt_requested = true;
                }
            }
            if let Some(d) = &mut self.drain {
                if d.phase == DrainPhase::Draining {
                    d.phase = DrainPhase::InterruptArmed;
                }
                d.interrupt_armed = true;
            }
        }
        if now_ns >= logical_deadline {
            let stuck: Vec<u64> = self
                .records
                .iter()
                .filter(|(_, r)| r.terminal.is_none())
                .map(|(id, _)| *id)
                .collect();
            for id in stuck {
                if let Some(record) = self.records.get_mut(&id) {
                    record.drain_forced = true;
                }
                let _ =
                    self.settle_record_locked(id, TerminalOutcome::Cancelled, SettleKind::Aborted);
            }
            self.maybe_settle_drain_locked();
        }
    }

    fn logical_pending(&self) -> u64 {
        self.logical_pending_count
    }

    fn drain_snapshot(&self) -> DrainSnapshot {
        let stuck_generations = match &self.drain {
            Some(d) if d.interrupt_armed => {
                // Generations with started-but-unacked work,
                // from the load counters (no record scan).
                self.generation_load
                    .values()
                    .filter(|load| load.slots_live > load.queue_pending)
                    .count() as u64
            }
            _ => 0,
        };
        DrainSnapshot {
            phase: self.drain.as_ref().map_or(DrainPhase::Serving, |d| d.phase),
            started_at_ms: self.drain.as_ref().map(|d| d.started_at_ns / 1_000_000),
            drain_deadline_ms: self.drain.as_ref().map(|d| d.drain_deadline_ns / 1_000_000),
            logical_deadline_ms: self
                .drain
                .as_ref()
                .map(|d| d.logical_deadline_ns / 1_000_000),
            logical_pending: self.logical_pending(),
            physical_live: self.live,
            completed: self.drain.as_ref().map_or(0, |d| d.completed),
            aborted: self.drain.as_ref().map_or(0, |d| d.aborted),
            stuck_generations,
        }
    }

    /// Begin drain exactly once. The deadline is fixed here and
    /// never extended — by quarantine, latch, or a repeated
    /// shutdown signal. Shutdown dominates every non-Stopped
    /// worker (recovery abandoned). With nothing pending, logical
    /// drain is already settled.
    fn begin_drain_locked(&mut self, now_ns: u64) -> DrainSnapshot {
        if self.drain.is_some() {
            return self.drain_snapshot();
        }
        for record in self.records.values_mut() {
            record.pending_at_drain = record.terminal.is_none();
        }
        self.drain = Some(DrainRecord {
            started_at_ns: now_ns,
            drain_deadline_ns: now_ns
                .saturating_add(self.drain_config.drain_window_ms.saturating_mul(1_000_000)),
            logical_deadline_ns: now_ns
                .saturating_add(self.drain_config.total_ms().saturating_mul(1_000_000)),
            phase: DrainPhase::Draining,
            interrupt_armed: false,
            completed: 0,
            aborted: 0,
        });
        // Shutdown abandons recovery publish eligibility (spec
        // precedence, Dot P2): an in-flight build can no longer
        // install/complete, but physical ownership is separate —
        // its ticket and footprint reservation stay charged until
        // the driver proves teardown (fail) or reports it
        // unreaped (fail-detached). Releasing here would make a
        // still-running build uncharged and invisible to final
        // teardown accounting. A completed replacement's live
        // footprint likewise stays charged until its predecessor
        // reaches physical zero.
        for rec in &mut self.recovery {
            if rec.active.is_some() {
                rec.drain_abandoned = true;
            }
        }
        for slot in &self.slots {
            if slot.state() != WorkerState::Stopped {
                let _ = slot.apply(WorkerEvent::ShutdownSignal);
            }
        }
        self.maybe_settle_drain_locked();
        self.drain_snapshot()
    }

    /// Logical drain settled: every invocation terminal. Workers
    /// move Draining -> Stopped even if physical work is still
    /// detached and charged (spec B3: physical termination is
    /// not guaranteed by drain).
    fn maybe_settle_drain_locked(&mut self) {
        let settled = matches!(&self.drain, Some(d) if d.phase != DrainPhase::LogicalSettled)
            && self.logical_pending() == 0;
        if settled {
            if let Some(d) = &mut self.drain {
                d.phase = DrainPhase::LogicalSettled;
            }
            for slot in &self.slots {
                if slot.state() == WorkerState::Draining {
                    let _ = slot.apply(WorkerEvent::DrainSettled);
                }
            }
        }
    }

    /// Settle one record's terminal outcome exactly once; the
    /// linearized outcome is immutable (spec P1.7). Returns
    /// `None` for an unknown/cleaned-up admission.
    fn settle_record_locked(
        &mut self,
        admission_id: u64,
        outcome: TerminalOutcome,
        kind: SettleKind,
    ) -> Option<Result<TerminalOutcome, TerminalOutcome>> {
        let record = self.records.get_mut(&admission_id)?;
        if let Some(existing) = record.terminal {
            return Some(Err(existing));
        }
        record.terminal = Some(outcome);
        self.logical_pending_count = self.logical_pending_count.saturating_sub(1);
        let pending_at_drain = record.pending_at_drain;
        // Work still unsettled at drain-window expiry had worker
        // interruption requested: even if the worker then settles it
        // through the normal outcome path, it did not complete
        // inside the drain window and counts aborted. The same
        // holds for a shared-integrity latch that linearized
        // while the work was unsettled (Astra P2): the latch
        // interrupts/cancels in-flight work and suppresses its
        // result, so a latch-interrupted handler settling through
        // the normal outcome path inside the drain window — before
        // the drain interrupt boundary — is aborted work, never a
        // drain completion. `integrity_tainted` is stamped only
        // on then-unsettled records, so work that settled before
        // the latch keeps its completed count.
        let interrupt_requested = record.interrupt_requested;
        let integrity_tainted = record.integrity_tainted;
        if pending_at_drain {
            if let Some(d) = &mut self.drain {
                match kind {
                    SettleKind::Completed if !interrupt_requested && !integrity_tainted => {
                        d.completed = d.completed.saturating_add(1)
                    }
                    _ => d.aborted = d.aborted.saturating_add(1),
                }
            }
        }
        self.cleanup_record_locked(admission_id);
        self.maybe_settle_drain_locked();
        Some(Ok(outcome))
    }

    fn cleanup_record_locked(&mut self, admission_id: u64) {
        let done = self.records.get(&admission_id).is_some_and(|r| {
            r.physical_acked && r.terminal.is_some() && r.delivery != DeliveryState::Unpublished
        });
        if done {
            self.records.remove(&admission_id);
        }
    }

    /// Transition delivery Unpublished -> Abandoned (caller gone
    /// or typed rejection replaces the result). Delivered and
    /// suppressed states are final and never rewritten.
    fn abandon_delivery_locked(&mut self, admission_id: u64) {
        if let Some(record) = self.records.get_mut(&admission_id) {
            if record.delivery == DeliveryState::Unpublished {
                record.delivery = DeliveryState::Abandoned;
            }
        }
        self.cleanup_record_locked(admission_id);
    }

    /// The one authoritative dispatch-refusal classifier
    /// (Astra P2): both refusal branches — `dispatch_if_live`
    /// observing non-live/tainted state, and
    /// `refuse_dispatch_after_claim` after a prior claimant
    /// consumed the cancel claim — classify through here, so
    /// the same coordinator state can never yield
    /// `RefusedSharedIntegrity` on one branch and
    /// `RefusedNotLive` on the other merely because of who
    /// claimed cancel first. A committed terminal outcome is
    /// mirrored, never relabelled: force-`Cancelled` at the
    /// drain boundary stays a draining/not-live refusal even
    /// when a latch also linearized (before or after the
    /// force), and committed `SharedIntegrityFailure` stays
    /// shared-integrity. Only still-unsettled tainted/latched/
    /// suppressed work settles typed here.
    fn classify_dispatch_refusal_locked(&mut self, admission_id: u64) -> DispatchOutcome {
        let latched = self.latched();
        let Some(record) = self.records.get(&admission_id) else {
            return DispatchOutcome::RefusedNotLive;
        };
        if let Some(terminal) = record.terminal {
            return match terminal {
                TerminalOutcome::SharedIntegrityFailure => DispatchOutcome::RefusedSharedIntegrity,
                TerminalOutcome::WorkerUnavailable => DispatchOutcome::RefusedWorkerUnavailable,
                _ => DispatchOutcome::RefusedNotLive,
            };
        }
        if latched
            || record.integrity_tainted
            || record.delivery == DeliveryState::SuppressedUntrusted
        {
            let _ = self.settle_record_locked(
                admission_id,
                TerminalOutcome::SharedIntegrityFailure,
                SettleKind::Aborted,
            );
            return DispatchOutcome::RefusedSharedIntegrity;
        }
        DispatchOutcome::RefusedNotLive
    }

    fn latch_snapshot(&self) -> Option<IntegrityLatchSnapshot> {
        self.integrity_latch
            .as_ref()
            .map(|l| IntegrityLatchSnapshot {
                coordinator_id: self.coordinator_id,
                epoch: l.epoch,
                causes: l.causes.iter().map(|c| c.scope).collect(),
                cause_generations: l.causes.clone(),
                evidence: l.evidence.clone(),
                latched_at_ms: l.latched_at_ms,
                affected_unpublished: l.affected_unpublished,
                queued_settled: l.queued_settled,
            })
    }
}

/// Atomic admission coordinator (Packet 2 Phase 2, spec B2).
///
/// One mutex linearizes admission against worker state/generation,
/// the drain and shared-integrity gates, round-robin selection over
/// the eligible set only, and the physical-ledger reservation.
/// Worker transitions that affect admission MUST go through this
/// coordinator (`apply_event` / `quarantine` / gate setters);
/// mutating a slot behind its back would break the snapshot
/// guarantee every rejection reason relies on.
pub struct AdmissionCoordinator {
    inner: std::sync::Arc<Mutex<CoordinatorInner>>,
    /// Lock-free published-plan fence, shared with the inner
    /// state and every Admission handle (see CoordinatorInner).
    plan_fence: std::sync::Arc<std::sync::OnceLock<ShutdownPlan>>,
}

/// Process-incarnation nonce (Dot P2): minted once per process
/// from OS entropy where available, so coordinator identities —
/// and the revalidation proof bound to them — cannot repeat
/// across a service restart. A retained approval from before a
/// restart names the old incarnation's id and is stale against
/// the new process's numerically identical first incident.
/// Non-native kernels have no OS entropy (host bridge owns it,
/// ADR-0037) and no operator surface; they fall back to a
/// time/pid/address mix — still never a bare counter that
/// resets to the same first value every incarnation.
fn process_incarnation_nonce() -> u64 {
    use std::sync::OnceLock;
    static NONCE: OnceLock<u64> = OnceLock::new();
    *NONCE.get_or_init(|| {
        let mut bytes = [0u8; 8];
        if crate::crypto::CryptoRandom::get_random_values(&mut bytes).is_ok() {
            return u64::from_le_bytes(bytes);
        }
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        nanos ^ ((std::process::id() as u64) << 32) ^ (&NONCE as *const _ as u64)
    })
}

/// Mint a coordinator identity unique across instances AND
/// process incarnations (Dot P2): the incarnation nonce mixed
/// with a per-process counter through splitmix64. Never 0 and
/// never `u64::MAX` (the saturation sentinel proof binding
/// rejects); counter exhaustion panics fail-closed rather than
/// reissuing an id another instance's proof could bind.
fn mint_coordinator_id() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let counter = NEXT
        .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| {
            if n == u64::MAX {
                None
            } else {
                Some(n + 1)
            }
        })
        .expect("coordinator identity space exhausted");
    let mut z = process_incarnation_nonce() ^ counter.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^= z >> 31;
    // 0 and u64::MAX are never valid bindings; remap the two
    // measure-zero outputs deterministically.
    match z {
        0 => 1,
        u64::MAX => u64::MAX - 1,
        id => id,
    }
}

impl AdmissionCoordinator {
    /// This instance's unique identity, bound into revalidation
    /// proof (see `IntegrityLatchSnapshot::coordinator_id`).
    pub fn coordinator_id(&self) -> u64 {
        self.inner.lock().unwrap().coordinator_id
    }

    /// Fleet of `worker_count` initialized (Ready, generation 0)
    /// workers with aggregate physical bound `bound`. A zero bound
    /// admits nothing (fail-closed, physical-capacity).
    pub fn new(worker_count: usize, bound: u64) -> Self {
        Self::with_configs(
            worker_count,
            bound,
            DrainConfig::default(),
            RestartConfig::default(),
        )
    }

    /// As `new`, with a configurable bounded-shutdown window
    /// (spec B3: drain default 10s, interrupt default 2s).
    pub fn with_drain_config(worker_count: usize, bound: u64, drain_config: DrainConfig) -> Self {
        Self::with_configs(worker_count, bound, drain_config, RestartConfig::default())
    }

    /// As `new`, with explicit drain + restart/replacement
    /// policy (spec B3 + P1.3/P1.4).
    pub fn with_configs(
        worker_count: usize,
        bound: u64,
        drain_config: DrainConfig,
        restart_config: RestartConfig,
    ) -> Self {
        Self::with_capacities(
            worker_count,
            bound,
            drain_config,
            restart_config,
            Vec::new(),
        )
    }

    /// As `with_configs`, with per-slot admission slot
    /// capacities (Phase 5, heterogeneous fleets supported).
    /// A capacity of 0 (or a missing entry) leaves that slot's
    /// saturation undriven and its capacity unreported in
    /// capacity sums — never guessed. Configured capacities
    /// drive Ready<->Saturated hysteresis from committed load
    /// at every admission/gate/metrics decision point.
    pub fn with_capacities(
        worker_count: usize,
        bound: u64,
        drain_config: DrainConfig,
        restart_config: RestartConfig,
        mut slot_capacities: Vec<u64>,
    ) -> Self {
        slot_capacities.resize(worker_count, 0);
        let slots = (0..worker_count)
            .map(|i| {
                let slot = WorkerSlot::new(i);
                let _ = slot.apply(WorkerEvent::InitOk);
                std::sync::Arc::new(slot)
            })
            .collect();
        let plan_fence = std::sync::Arc::new(std::sync::OnceLock::new());
        AdmissionCoordinator {
            plan_fence: std::sync::Arc::clone(&plan_fence),
            inner: std::sync::Arc::new(Mutex::new(CoordinatorInner {
                coordinator_id: mint_coordinator_id(),
                slots,
                restart_config,
                recovery: (0..worker_count)
                    .map(|_| SlotRecovery {
                        // Workers start Ready (generation 0): the
                        // stability interval runs from creation.
                        healthy_since_ms: Some(0),
                        ..SlotRecovery::default()
                    })
                    .collect(),
                fleet_attempts: std::collections::VecDeque::new(),
                next_replacement_id: 1,
                replacement_deferred_count: 0,
                cursor: 0,
                slot_capacities,
                saturation_transitions: 0,
                quarantine_events: 0,
                drain_config,
                drain: None,
                drain_signalled: false,
                plan_fence,
                integrity_latch: None,
                next_latch_generation: 1,
                next_latch_epoch: 1,
                records: std::collections::HashMap::new(),
                generation_load: std::collections::HashMap::new(),
                logical_pending_count: 0,
                interrupt_mark_scans: 0,
                delivered_count: 0,
                suppressed_count: 0,
                epoch: std::time::Instant::now(),
                live: 0,
                reserved: 0,
                bound,
                rejections: [0; 6],
                pending_terminal_acks: std::collections::HashMap::new(),
                next_admission_id: 1,
            })),
        }
    }

    pub fn drain_config(&self) -> DrainConfig {
        self.inner.lock().unwrap().drain_config
    }

    pub fn identity(&self, idx: usize) -> Option<WorkerIdentity> {
        let g = self.inner.lock().unwrap();
        g.slots.get(idx).map(|s| s.identity())
    }

    pub fn worker_state(&self, idx: usize) -> Option<WorkerState> {
        let g = self.inner.lock().unwrap();
        g.slots.get(idx).map(|s| s.state())
    }

    pub fn gates(&self) -> FleetGateSnapshot {
        let mut g = self.inner.lock().unwrap();
        g.sync_saturation_locked();
        // A plan published into the fence is draining from that
        // instant, even before either `begin_drain_plan` caller
        // installs the drain record (Astra P3): readiness must
        // not read green in the published-plan window while
        // admission already refuses.
        let draining = g.draining() || self.plan_fence.get().is_some();
        fleet_gates(g.states(), draining, g.latched())
    }

    pub fn ledger(&self) -> LedgerSnapshot {
        self.inner.lock().unwrap().ledger()
    }

    /// Phase 5 same-population fleet metrics: ONE lock
    /// acquisition (Dot P3 — time is sampled inside the
    /// deciding lock, never in a prior acquisition), saturation
    /// synced first, every count partitioned by the states
    /// sampled in that acquisition. The observation never
    /// prunes restart-attempt retention; it is NOT fully
    /// read-only — saturation hysteresis sync is a decision
    /// point and may apply Ready<->Saturated transitions
    /// (counted in `saturation_transitions`) exactly as
    /// admission/gates do (Dot P3).
    pub fn metrics_snapshot(&self) -> FleetMetricsSnapshot {
        let mut g = self.inner.lock().unwrap();
        let now_ms = g.now_ms();
        self.metrics_snapshot_locked(&mut g, now_ms)
    }

    /// `metrics_snapshot` on an injectable clock (restart
    /// budget windows). Still one lock acquisition; a
    /// far-future `now_ms` counts attempts out of window for
    /// THIS snapshot only and destroys no retention (saturation
    /// hysteresis sync side effect as documented there).
    pub fn metrics_snapshot_at(&self, now_ms: u64) -> FleetMetricsSnapshot {
        let mut g = self.inner.lock().unwrap();
        self.metrics_snapshot_locked(&mut g, now_ms)
    }

    fn metrics_snapshot_locked(
        &self,
        g: &mut CoordinatorInner,
        now_ms: u64,
    ) -> FleetMetricsSnapshot {
        g.sync_saturation_locked();
        let draining = g.draining() || self.plan_fence.get().is_some();
        let latched = g.latched();
        let cfg = g.restart_config;
        let mut snap = FleetMetricsSnapshot {
            workers_total: g.slots.len(),
            workers_healthy: 0,
            workers_eligible: 0,
            workers_saturated: 0,
            workers_quarantined: 0,
            workers_recovering: 0,
            workers_draining: 0,
            workers_starting: 0,
            workers_stopped: 0,
            fleet_ready: false,
            admission_allowed: false,
            draining,
            shared_integrity_latched: latched,
            latch_epoch: g.integrity_latch.as_ref().map(|l| l.epoch),
            latch_at_ms: g.integrity_latch.as_ref().map(|l| l.latched_at_ms),
            latch_causes: g
                .integrity_latch
                .as_ref()
                .map(|l| l.causes.iter().map(|c| c.scope).collect())
                .unwrap_or_default(),
            slots_capacity_total: 0,
            slots_capacity_healthy: 0,
            slots_capacity_eligible: 0,
            slots_live_total: 0,
            slots_live_eligible: 0,
            slots_live_noneligible: 0,
            slots_live_retired: 0,
            slots_live_eligible_known_capacity: 0,
            slots_live_eligible_unknown_capacity: 0,
            workers_eligible_unknown_capacity: 0,
            admission_capacity_unknown: false,
            slots_available_for_admission: 0,
            queue_pending_total: 0,
            queue_pending_retired: 0,
            logical_pending: g.logical_pending_count,
            ledger: g.ledger(),
            aggregate_physical_headroom: 0,
            detached_work_live: g.pending_terminal_acks.len() as u64,
            retired_footprint_units: 0,
            generations_retired_live: 0,
            replacement_builds_unresolved: 0,
            detached_builds: 0,
            detached_footprint_units: 0,
            replacement_deferred_physical_capacity: g.replacement_deferred_count,
            saturation_transitions: g.saturation_transitions,
            quarantine_events: g.quarantine_events,
            delivered: g.delivered_count,
            suppressed_untrusted: g.suppressed_count,
            rejections: g.rejections,
            drain_completed: g.drain.as_ref().map(|d| d.completed).unwrap_or(0),
            drain_aborted: g.drain.as_ref().map(|d| d.aborted).unwrap_or(0),
            workers: Vec::with_capacity(g.slots.len()),
        };
        for idx in 0..g.slots.len() {
            let (identity, state) = g.slots[idx].snapshot();
            let capacity = g.slot_capacities.get(idx).copied().unwrap_or(0);
            let capacity_known = capacity > 0;
            let (queue, live) = g.slot_load_locked(idx);
            match state {
                WorkerState::Starting => snap.workers_starting += 1,
                WorkerState::Ready => snap.workers_eligible += 1,
                WorkerState::Saturated => snap.workers_saturated += 1,
                WorkerState::Quarantined => snap.workers_quarantined += 1,
                WorkerState::Recovering => snap.workers_recovering += 1,
                WorkerState::Draining => snap.workers_draining += 1,
                WorkerState::Stopped => snap.workers_stopped += 1,
            }
            if state.is_healthy() {
                snap.workers_healthy += 1;
                snap.slots_capacity_healthy += capacity;
            }
            // Current-generation population only: capacity and
            // live below describe exactly these workers.
            snap.slots_capacity_total += capacity;
            snap.slots_live_total += live;
            snap.queue_pending_total += queue;
            if state.is_admission_eligible() {
                snap.slots_capacity_eligible += capacity;
                snap.slots_live_eligible += live;
                if capacity_known {
                    snap.slots_live_eligible_known_capacity += live;
                } else {
                    // Unknown-capacity eligible live is never
                    // subtracted from known capacity (Dot P2).
                    snap.slots_live_eligible_unknown_capacity += live;
                    snap.workers_eligible_unknown_capacity += 1;
                }
            } else {
                snap.slots_live_noneligible += live;
            }
            let rec = &g.recovery[idx];
            let attempts =
                CoordinatorInner::attempts_in_window(&rec.attempts, now_ms, cfg.window_ms);
            snap.workers.push(WorkerMetricsSnapshot {
                worker_index: idx,
                identity,
                state,
                slot_capacity: capacity,
                capacity_known,
                queue_pending: queue,
                slots_live: live,
                attempts_in_window: attempts,
                restart_budget_remaining: cfg.per_slot_budget.saturating_sub(attempts),
                consecutive_failures: rec.consecutive_failures,
                exhausted_latched: rec.exhausted_latched,
            });
        }
        // Retired generations: counter entries whose identity is
        // no longer current. Reported separately, never in the
        // current numerator/denominator pair (Dot P2). O(1)
        // current check per counter entry via the identity's
        // own slot index — no identities Vec, no linear scan
        // (Dot P2: scrape stays O(workers + outstanding
        // generations) under the admission lock).
        for (identity, load) in &g.generation_load {
            let is_current = g
                .slots
                .get(identity.worker_index)
                .is_some_and(|slot| slot.identity() == *identity);
            if !is_current {
                snap.slots_live_retired += load.slots_live;
                snap.queue_pending_retired += load.queue_pending;
            }
        }
        for rec in &g.recovery {
            if rec.active.is_some() {
                snap.replacement_builds_unresolved += 1;
            }
            snap.generations_retired_live += rec.live_footprints.len() as u64;
            snap.retired_footprint_units +=
                rec.live_footprints.iter().map(|f| f.units).sum::<u64>();
            snap.detached_builds += rec.detached_footprints.len() as u64;
            snap.detached_footprint_units +=
                rec.detached_footprints.iter().map(|(_, u)| *u).sum::<u64>();
        }
        snap.aggregate_physical_headroom =
            snap.ledger.bound.saturating_sub(snap.ledger.committed());
        // Known-capacity headroom only: unknown-capacity live
        // does not consume it, and unknown headroom is flagged,
        // never silently reported as zero total headroom.
        snap.slots_available_for_admission = snap
            .slots_capacity_eligible
            .saturating_sub(snap.slots_live_eligible_known_capacity)
            .min(snap.aggregate_physical_headroom);
        if draining || latched {
            snap.slots_available_for_admission = 0;
        }
        // The unknown flag means true headroom may EXCEED the
        // known figure (Dot P2): it is set only when an
        // eligible unknown-capacity worker exists AND the hard
        // physical bound leaves room beyond the known figure
        // AND admission is not shut by drain/latch. At a full
        // physical bound (or draining/latched) true available
        // headroom is exactly the known figure — flagging
        // unknown there would overstate it.
        snap.admission_capacity_unknown = snap.workers_eligible_unknown_capacity > 0
            && !draining
            && !latched
            && snap.aggregate_physical_headroom > snap.slots_available_for_admission;
        let gates = fleet_gates(g.states(), draining, latched);
        snap.fleet_ready = gates.fleet_ready;
        snap.admission_allowed = gates.admission_allowed;
        snap
    }

    pub fn rejection_count(&self, reason: AdmissionRejection) -> u64 {
        self.inner.lock().unwrap().rejections[reason.index()]
    }

    /// NOTE: there is deliberately NO owner-only terminal ack.
    /// InvocationOwner is not unique under caller invocation-id
    /// reuse, and even a currently-unique owner match is unsafe:
    /// a delayed ack for an already-released admission could
    /// arrive after a new same-owner admission became the sole
    /// pending unit and release THAT unit while its worker is
    /// still cleaning up. Terminal acks are exact-admission-id
    /// only (`acknowledge_terminal_admission`, or the Admission
    /// handle's own ack, which is keyed by its exact id).
    /// Worker terminal ack for one exact admission id: releases
    /// its held physical unit exactly once. Returns false if
    /// that admission has no pending unit (duplicate/late ack).
    pub fn acknowledge_terminal_admission(&self, admission_id: u64) -> bool {
        let mut g = self.inner.lock().unwrap();
        // Deadline preflight (Dot P2): an ack that wins the
        // mutex after the force deadline must observe the
        // forced settlement (drain_forced + aborted count),
        // not settle abandoned work itself uncounted.
        g.deadline_preflight_locked();
        if g.pending_terminal_acks.remove(&admission_id).is_some() {
            g.live = g.live.saturating_sub(1);
            g.mark_physical_acked_locked(admission_id);
            // Caller already gone (delivery abandoned) and no
            // terminal outcome recorded: the ack completes the
            // logical settlement as Cancelled. An ack alone never
            // invents an outcome for a caller still present.
            let abandoned_unsettled = g
                .records
                .get(&admission_id)
                .is_some_and(|r| r.delivery == DeliveryState::Abandoned && r.terminal.is_none());
            if abandoned_unsettled {
                let _ = g.settle_record_locked(
                    admission_id,
                    TerminalOutcome::Cancelled,
                    SettleKind::Aborted,
                );
            }
            g.cleanup_record_locked(admission_id);
            g.release_footprints_locked();
            g.maybe_settle_drain_locked();
            true
        } else {
            false
        }
    }

    /// Worker transition linearized against admission.
    pub fn apply_event(
        &self,
        idx: usize,
        event: WorkerEvent,
    ) -> Result<(WorkerIdentity, WorkerState), IllegalTransition> {
        let mut g = self.inner.lock().unwrap();
        if g.slots.get(idx).is_none() {
            return Err(IllegalTransition {
                from: WorkerState::Stopped,
                event,
            });
        }
        if event == WorkerEvent::ShutdownSignal {
            // Shutdown is fleet-wide (spec precedence): it begins
            // the bounded drain for every worker, never just one
            // slot, and never extends an existing deadline. A
            // published plan anchors it; only with no plan does
            // this signal's own instant start the clock.
            g.install_published_plan_locked();
            if g.drain.is_none() {
                let now = g.now_ns();
                g.begin_drain_locked(now);
            }
        }
        match g.slots.get(idx) {
            Some(slot) if event == WorkerEvent::ShutdownSignal => Ok(slot.snapshot()),
            Some(slot) => slot.apply(event),
            None => Err(IllegalTransition {
                from: WorkerState::Stopped,
                event,
            }),
        }
    }

    /// Quarantine one worker (isolation, D3): healthy peers stay
    /// eligible. Idempotent for already-quarantined/recovering
    /// workers; returns the resulting state if the slot exists.
    pub fn quarantine(&self, idx: usize) -> Option<WorkerState> {
        let now = self.inner.lock().unwrap().now_ms();
        self.quarantine_at(idx, now)
    }

    /// `quarantine` on an injectable clock (stability-reset
    /// temporal tests).
    pub fn quarantine_at(&self, idx: usize, now_ms: u64) -> Option<WorkerState> {
        let mut g = self.inner.lock().unwrap();
        g.quarantine_locked(idx, now_ms);
        g.slots.get(idx).map(|s| s.state())
    }

    /// Quarantine only if the slot still carries exactly
    /// `generation` (Dot P2): a poison sample taken from a
    /// predecessor must never quarantine its healthy successor
    /// when the sampler resumes after RecoveryOk. The generation
    /// check and the transition are one coordinator-lock step.
    pub fn quarantine_generation(&self, idx: usize, generation: u64) -> Option<WorkerState> {
        let mut g = self.inner.lock().unwrap();
        let now = g.now_ms();
        if g.slots.get(idx).map(|s| s.identity().generation) == Some(generation) {
            g.quarantine_locked(idx, now);
        }
        g.slots.get(idx).map(|s| s.state())
    }

    /// Replacement builds still physically unresolved (ticket
    /// active, footprint charged), including drain-abandoned
    /// builds awaiting joined/detached resolution. Shutdown is
    /// incomplete while this is nonzero (Dot P2).
    pub fn replacement_builds_unresolved(&self) -> u64 {
        self.replacement_teardown_snapshot().unresolved_builds
    }

    /// Footprint units charged live for detached (unreaped)
    /// replacement builds, across all slots.
    pub fn detached_replacement_footprint_units(&self) -> u64 {
        self.replacement_teardown_snapshot()
            .detached_footprint_units
    }

    /// Active + detached replacement teardown facts in ONE
    /// lock acquisition (Dot P2): the final shutdown snapshot
    /// for both the exit predicate and the report.
    pub fn replacement_teardown_snapshot(&self) -> ReplacementTeardownSnapshot {
        let g = self.inner.lock().unwrap();
        ReplacementTeardownSnapshot {
            unresolved_builds: g.recovery.iter().filter(|r| r.active.is_some()).count() as u64,
            detached_builds: g
                .recovery
                .iter()
                .map(|r| r.detached_footprints.len() as u64)
                .sum(),
            detached_footprint_units: g
                .recovery
                .iter()
                .flat_map(|r| r.detached_footprints.iter().map(|(_, units)| *units))
                .sum(),
        }
    }

    /// Join proof for one generation (Dot P2): the driver /
    /// health layer reports that generation's worker thread
    /// was actually joined (OS thread reaped, TLS teardown
    /// done), not merely loop-exited or ack-zero. This is the
    /// second, independent release fact for a completed
    /// replacement's live base-footprint charge: admission
    /// cannot reclaim a retired generation's base capacity
    /// before this report, however idle the predecessor was.
    /// Idempotent; a report for an already-released generation
    /// is ignored, and a report linearized before
    /// `complete_replacement` is held for the entry it creates.
    pub fn report_generation_joined(&self, identity: WorkerIdentity) {
        let mut g = self.inner.lock().unwrap();
        let is_current_identity = g
            .slots
            .get(identity.worker_index)
            .is_some_and(|slot| slot.identity() == identity);
        let Some(rec) = g.recovery.get_mut(identity.worker_index) else {
            return;
        };
        let mut matched = false;
        for entry in rec.live_footprints.iter_mut() {
            if entry.predecessor == identity {
                entry.predecessor_joined = true;
                matched = true;
            }
        }
        if !matched && is_current_identity && !rec.joined_generations.contains(&identity) {
            rec.joined_generations.push(identity);
        }
        g.release_footprints_locked();
    }

    pub fn restart_config(&self) -> RestartConfig {
        self.inner.lock().unwrap().restart_config
    }

    /// Fleet count of replacements deferred by the physical
    /// bound (`replacement_deferred_physical_capacity`, spec
    /// metrics). Deferred attempts consume no restart budget.
    pub fn replacement_deferred_count(&self) -> u64 {
        self.inner.lock().unwrap().replacement_deferred_count
    }

    /// Begin a fresh replacement build for a quarantined slot
    /// (spec P1.3/P1.4): budget + backoff + footprint
    /// reservation + `Quarantined -> Recovering` in ONE
    /// linearization against admission, drain, and the ledger —
    /// admission and replacement racing for the last physical
    /// unit have exactly one winner. The caller builds the new
    /// generation (fresh runtime, empty per-worker state) and
    /// resolves the ticket with `complete_replacement` (after
    /// self-check) or `fail_replacement`. Recovery never blocks
    /// admission to healthy peers, and building during a
    /// shared-integrity latch is allowed (replacement +
    /// self-check is part of scope-matched revalidation proof);
    /// it never clears the latch by itself.
    pub fn begin_replacement(&self, idx: usize) -> Result<ReplacementTicket, ReplacementRejection> {
        let now = self.inner.lock().unwrap().now_ms();
        self.begin_replacement_at(idx, now)
    }

    /// `begin_replacement` on an injectable monotonic clock.
    pub fn begin_replacement_at(
        &self,
        idx: usize,
        now_ms: u64,
    ) -> Result<ReplacementTicket, ReplacementRejection> {
        let mut g = self.inner.lock().unwrap();
        // A published shutdown plan abandons recovery even
        // before begin_drain_plan linearizes.
        g.install_published_plan_locked();
        let Some(slot) = g.slots.get(idx) else {
            return Err(ReplacementRejection::NotQuarantined);
        };
        if slot.state() != WorkerState::Quarantined {
            return Err(ReplacementRejection::NotQuarantined);
        }
        if g.draining() {
            return Err(ReplacementRejection::Draining);
        }
        let cfg = g.restart_config;
        CoordinatorInner::prune_attempts(&mut g.fleet_attempts, now_ms, cfg.window_ms);
        {
            let rec = &mut g.recovery[idx];
            CoordinatorInner::prune_attempts(&mut rec.attempts, now_ms, cfg.window_ms);
            if rec.exhausted_latched {
                return Err(ReplacementRejection::BudgetExhausted);
            }
            if let Some(retry_at) = rec.next_attempt_at_ms {
                if now_ms < retry_at {
                    return Err(ReplacementRejection::Backoff {
                        retry_at_ms: retry_at,
                    });
                }
            }
            if rec.attempts.len() as u64 >= cfg.per_slot_budget {
                // Exhaustion latches (spec P1-B): the slot stays
                // quarantined past window expiry until operator
                // reset; no rebuild loop.
                rec.exhausted_latched = true;
                return Err(ReplacementRejection::BudgetExhausted);
            }
        }
        if g.fleet_attempts.len() as u64 >= cfg.fleet_budget {
            return Err(ReplacementRejection::FleetBudgetExhausted);
        }
        // Footprint reservation in the same ledger/invariant as
        // admission (round-4 R2): deferred, never oversubscribed,
        // and a deferred attempt consumes no budget.
        let footprint = cfg.replacement_footprint_units;
        if g.ledger().committed().saturating_add(footprint) > g.bound
            || g.next_replacement_id == u64::MAX
        {
            g.replacement_deferred_count = g.replacement_deferred_count.saturating_add(1);
            return Err(ReplacementRejection::DeferredPhysicalCapacity);
        }
        let predecessor = g.slots[idx].identity();
        let ticket = ReplacementTicket {
            replacement_id: g.next_replacement_id,
            worker_index: idx,
            predecessor,
            footprint_units: footprint,
        };
        g.next_replacement_id += 1;
        g.reserved += footprint;
        g.fleet_attempts.push_back(now_ms);
        let rec = &mut g.recovery[idx];
        rec.attempts.push_back(now_ms);
        rec.next_attempt_at_ms = None;
        rec.active = Some(ticket);
        // Quarantined -> Recovering; generation still names the
        // predecessor until RecoveryOk, so stale-generation
        // events stay fenced throughout the build.
        let _ = g.slots[idx].apply(WorkerEvent::ReplacementBuildBegins);
        debug_assert!(g.ledger().committed() <= g.bound);
        Ok(ticket)
    }

    /// Resolve a build successfully: self-check proof must be
    /// complete, then `Recovering -> Ready` with the generation
    /// increment in the same step (no observer sees Ready under
    /// the predecessor generation). The footprint reservation
    /// converts to a live charge held against the predecessor
    /// generation until its request units ack to zero AND its
    /// thread/runtime is proven joined
    /// (`report_generation_joined`); only then is the
    /// replacement footprint the slot's nominal footprint
    /// inside the bound (Dot P2).
    pub fn complete_replacement(
        &self,
        ticket: ReplacementTicket,
        proof: SelfCheckProof,
    ) -> Result<WorkerIdentity, ReplacementResolutionError> {
        let now = self.inner.lock().unwrap().now_ms();
        self.complete_replacement_at(ticket, proof, now)
    }

    /// `complete_replacement` on an injectable clock.
    pub fn complete_replacement_at(
        &self,
        ticket: ReplacementTicket,
        proof: SelfCheckProof,
        now_ms: u64,
    ) -> Result<WorkerIdentity, ReplacementResolutionError> {
        let mut g = self.inner.lock().unwrap();
        g.install_published_plan_locked();
        let idx = ticket.worker_index;
        let active = g.recovery.get(idx).and_then(|r| r.active);
        if active != Some(ticket) {
            return Err(ReplacementResolutionError::StaleTicket);
        }
        if g.draining() || g.recovery[idx].drain_abandoned {
            // Publish eligibility revoked by drain; the ticket
            // and its footprint charge REMAIN active until the
            // driver resolves teardown joined/detached (Dot P2).
            return Err(ReplacementResolutionError::Draining);
        }
        if !proof.is_complete() {
            Self::fail_replacement_locked(&mut g, ticket, now_ms, false);
            return Err(ReplacementResolutionError::SelfCheckIncomplete);
        }
        g.recovery[idx].active = None;
        g.reserved = g.reserved.saturating_sub(ticket.footprint_units);
        let (identity, _state) = g.slots[idx]
            .apply(WorkerEvent::RecoveryOk)
            .expect("Recovering -> Ready is legal for the active ticket");
        {
            let rec = &mut g.recovery[idx];
            rec.consecutive_failures = 0;
            rec.next_attempt_at_ms = None;
            rec.healthy_since_ms = Some(now_ms);
            let predecessor_joined = rec
                .joined_generations
                .iter()
                .position(|id| *id == ticket.predecessor)
                .map(|pos| rec.joined_generations.remove(pos))
                .is_some();
            rec.live_footprints.push(LiveFootprint {
                predecessor: ticket.predecessor,
                units: ticket.footprint_units,
                predecessor_joined,
            });
        }
        g.live += ticket.footprint_units;
        g.release_footprints_locked();
        debug_assert!(g.ledger().committed() <= g.bound);
        Ok(identity)
    }

    /// Resolve a build as failed (build or self-check failure):
    /// back to `Quarantined`, footprint reservation released
    /// exactly once, exponential backoff armed.
    pub fn fail_replacement(
        &self,
        ticket: ReplacementTicket,
    ) -> Result<(), ReplacementResolutionError> {
        let now = self.inner.lock().unwrap().now_ms();
        self.fail_replacement_at(ticket, now)
    }

    /// `fail_replacement` on an injectable clock.
    pub fn fail_replacement_at(
        &self,
        ticket: ReplacementTicket,
        now_ms: u64,
    ) -> Result<(), ReplacementResolutionError> {
        let mut g = self.inner.lock().unwrap();
        g.install_published_plan_locked();
        let active = g.recovery.get(ticket.worker_index).and_then(|r| r.active);
        if active != Some(ticket) {
            return Err(ReplacementResolutionError::StaleTicket);
        }
        Self::fail_replacement_locked(&mut g, ticket, now_ms, false);
        Ok(())
    }

    /// Resolve a build as failed AND its worker unreaped
    /// (bounded build/self-check timeout with detached
    /// teardown, Dot P2): back to `Quarantined` with backoff,
    /// but the footprint reservation converts to a permanent
    /// live charge — the detached worker may still exist, so
    /// reclaiming its footprint would oversubscribe the bound.
    pub fn fail_replacement_detached(
        &self,
        ticket: ReplacementTicket,
    ) -> Result<(), ReplacementResolutionError> {
        let now = self.inner.lock().unwrap().now_ms();
        self.fail_replacement_detached_at(ticket, now)
    }

    /// `fail_replacement_detached` on an injectable clock.
    pub fn fail_replacement_detached_at(
        &self,
        ticket: ReplacementTicket,
        now_ms: u64,
    ) -> Result<(), ReplacementResolutionError> {
        let mut g = self.inner.lock().unwrap();
        g.install_published_plan_locked();
        let active = g.recovery.get(ticket.worker_index).and_then(|r| r.active);
        if active != Some(ticket) {
            return Err(ReplacementResolutionError::StaleTicket);
        }
        Self::fail_replacement_locked(&mut g, ticket, now_ms, true);
        Ok(())
    }

    fn fail_replacement_locked(
        g: &mut CoordinatorInner,
        ticket: ReplacementTicket,
        now_ms: u64,
        detached: bool,
    ) {
        let idx = ticket.worker_index;
        let cfg = g.restart_config;
        g.reserved = g.reserved.saturating_sub(ticket.footprint_units);
        if detached {
            g.live += ticket.footprint_units;
            g.recovery[idx]
                .detached_footprints
                .push((ticket.replacement_id, ticket.footprint_units));
        }
        let draining = g.draining();
        let rec = &mut g.recovery[idx];
        rec.active = None;
        rec.drain_abandoned = false;
        if draining {
            // Shutdown resolution, not a build failure: no
            // failure streak / backoff is armed against a slot
            // that is draining/stopped.
            return;
        }
        rec.consecutive_failures = rec.consecutive_failures.saturating_add(1);
        // 1s/2s/4s/8s/16s capped at 30s (defaults), plus bounded
        // deterministic jitter derived from the ticket id so
        // simultaneous slot failures do not retry in lockstep.
        let shift = (rec.consecutive_failures - 1).min(16) as u32;
        let backoff = cfg
            .backoff_base_ms
            .saturating_mul(1u64 << shift)
            .min(cfg.backoff_cap_ms);
        let jitter = ticket.replacement_id.wrapping_mul(2_654_435_761) % 251;
        rec.next_attempt_at_ms = Some(now_ms.saturating_add(backoff).saturating_add(jitter));
        if g.slots[idx].state() == WorkerState::Recovering {
            let _ = g.slots[idx].apply(WorkerEvent::RecoveryFail);
        }
    }

    /// Operator reset of a slot's restart budget (spec P1-B:
    /// the ONLY clear for latched exhaustion besides the
    /// stability reset). Requires explicit operator
    /// authorization; returns false without it or for a
    /// missing slot. Does not itself start a replacement.
    pub fn reset_restart_budget(&self, idx: usize, operator_authorized: bool) -> bool {
        if !operator_authorized {
            return false;
        }
        let mut g = self.inner.lock().unwrap();
        let Some(rec) = g.recovery.get_mut(idx) else {
            return false;
        };
        rec.attempts.clear();
        rec.consecutive_failures = 0;
        rec.next_attempt_at_ms = None;
        rec.exhausted_latched = false;
        true
    }

    /// Per-slot recovery snapshot at the current instant.
    pub fn replacement_snapshot(&self, idx: usize) -> Option<ReplacementSnapshot> {
        let g = self.inner.lock().unwrap();
        let now_ms = g.now_ms();
        self.replacement_snapshot_locked(&g, idx, now_ms)
    }

    /// `replacement_snapshot` on an injectable clock. A
    /// non-mutating observation (Dot P3): counting the live
    /// window never prunes retention.
    pub fn replacement_snapshot_at(&self, idx: usize, now_ms: u64) -> Option<ReplacementSnapshot> {
        let g = self.inner.lock().unwrap();
        self.replacement_snapshot_locked(&g, idx, now_ms)
    }

    fn replacement_snapshot_locked(
        &self,
        g: &CoordinatorInner,
        idx: usize,
        now_ms: u64,
    ) -> Option<ReplacementSnapshot> {
        let cfg = g.restart_config;
        let (identity, state) = g.slots.get(idx)?.snapshot();
        let rec = g.recovery.get(idx)?;
        let attempts = CoordinatorInner::attempts_in_window(&rec.attempts, now_ms, cfg.window_ms);
        Some(ReplacementSnapshot {
            worker_index: idx,
            identity,
            state,
            attempts_in_window: attempts,
            budget_remaining: cfg.per_slot_budget.saturating_sub(attempts),
            consecutive_failures: rec.consecutive_failures,
            exhausted_latched: rec.exhausted_latched,
            next_attempt_at_ms: rec.next_attempt_at_ms,
            recovering: rec.active.is_some(),
        })
    }

    /// Begin bounded shutdown (spec B3). First call fixes the
    /// drain + interrupt deadlines; later calls return the
    /// existing snapshot and never extend them. Drain never
    /// reopens admission. There is deliberately no
    /// `set_draining(false)` / latch-clear setter: reopening
    /// paths are scope-matched revalidation (latch) or process
    /// restart (drain).
    pub fn begin_drain(&self) -> DrainSnapshot {
        self.begin_drain_at_instant(std::time::Instant::now())
    }

    /// Publish the trusted shutdown plan into the lock-free
    /// fence WITHOUT taking the coordinator mutex. The signal
    /// thread calls this before publishing the host deadline:
    /// coordinator contention past the force deadline can then
    /// no longer hide the plan from a latch/settle that wins
    /// the mutex before either `begin_drain_plan` caller —
    /// that mutation installs the drain record from the fence
    /// and force-settles at the plan's deadlines (Dot P2).
    /// First publication wins; returns whether this call won.
    pub fn publish_shutdown_plan(&self, plan: ShutdownPlan) -> bool {
        self.plan_fence.set(plan).is_ok()
    }

    /// Begin drain from the one trusted shutdown plan: the
    /// coordinator deadlines derive from `plan.started_at()`, the
    /// same instant that drives the interrupt request and the host
    /// abort deadline — never from when a watcher happens to run.
    pub fn begin_drain_plan(&self, plan: ShutdownPlan) -> DrainSnapshot {
        debug_assert_eq!(
            self.drain_config(),
            plan.config(),
            "shutdown plan and coordinator must share one drain config"
        );
        // Fence first: while this call waits on the coordinator
        // mutex, expiry-sensitive mutations must already see
        // the plan.
        self.publish_shutdown_plan(plan);
        // Anchor at the fence WINNER, not this call's argument:
        // if another plan was published first, this call lost
        // the fence and must not anchor the drain record at
        // its own (later) start instant.
        let winner = *self.plan_fence.get().unwrap_or(&plan);
        self.begin_drain_at_instant(winner.started_at())
    }

    /// `begin_drain` anchored at an explicit monotonic instant.
    pub fn begin_drain_at_instant(&self, started_at: std::time::Instant) -> DrainSnapshot {
        let mut g = self.inner.lock().unwrap();
        // A published plan outranks the explicit instant: the
        // fence winner's start is the one trusted shutdown
        // instant, whoever installs the drain record.
        g.install_published_plan_locked();
        if g.drain.is_some() {
            return g.drain_snapshot();
        }
        let now_ns = g.ns_at(started_at);
        g.begin_drain_locked(now_ns)
    }

    /// `begin_drain` on an injectable monotonic millisecond
    /// clock (deterministic temporal tests, spec acceptance
    /// matrix).
    pub fn begin_drain_at(&self, now_ms: u64) -> DrainSnapshot {
        let mut g = self.inner.lock().unwrap();
        g.install_published_plan_locked();
        if g.drain.is_some() {
            return g.drain_snapshot();
        }
        g.begin_drain_locked(now_ms.saturating_mul(1_000_000))
    }

    /// Advance the drain state machine to `now_ms`: arm the
    /// interrupt phase at drain expiry (marking every still-
    /// unsettled invocation interrupt-requested, so its later
    /// settlement counts aborted); at drain + interrupt expiry
    /// force-settle every unsettled invocation logically
    /// (`Cancelled`, counted aborted, delivery blocked as
    /// `DrainAborted`). The expiry decision and the forced
    /// settlement happen under the coordinator mutex, linearized
    /// against admission/start/settle. Physical units of stuck
    /// work stay charged until their worker terminal ack.
    pub fn poll_drain_at(&self, now_ms: u64) -> DrainSnapshot {
        let mut g = self.inner.lock().unwrap();
        g.poll_drain_locked(now_ms.saturating_mul(1_000_000))
    }

    pub fn poll_drain_at_instant(&self, now: std::time::Instant) -> DrainSnapshot {
        let mut g = self.inner.lock().unwrap();
        let now_ns = g.ns_at(now);
        g.poll_drain_locked(now_ns)
    }

    pub fn poll_drain(&self) -> DrainSnapshot {
        self.poll_drain_at_instant(std::time::Instant::now())
    }

    pub fn drain_snapshot(&self) -> DrainSnapshot {
        self.inner.lock().unwrap().drain_snapshot()
    }

    /// Latch the fleet for a shared-integrity failure (spec
    /// B5). Admission rejects `shared-integrity` (highest
    /// precedence) from this linearization; queued invocations
    /// settle typed `SharedIntegrityFailure`; every unpublished
    /// delivery is suppressed as untrusted without rewriting
    /// its committed terminal outcome (R1); already-published
    /// results stand. Worker recovery does not clear the latch.
    /// A second latch adds its cause scope: every latched cause
    /// must clear before admission reopens. A later same-scope
    /// fault coalesces into the latched cause but mints a fresh
    /// incident generation, invalidating earlier proof.
    pub fn latch_shared_integrity(
        &self,
        cause: IntegrityCauseScope,
        evidence: impl Into<String>,
    ) -> IntegrityLatchSnapshot {
        // Convert caller evidence BEFORE taking the coordinator
        // mutex (caller code may read this same coordinator), and
        // sample the precise clock only AFTER conversion, under
        // the mutation lock (Dot P2): sampling first — floored to
        // ms, before conversion and lock wait — let a slow
        // conversion or contended lock cross the force deadline
        // while the latch still committed with a pre-expiry
        // timestamp, settling queued work SharedIntegrityFailure
        // instead of forced Cancelled.
        let evidence = Self::convert_latch_evidence(evidence);
        let mut g = self.inner.lock().unwrap();
        let now_ns = g.now_ns();
        Self::latch_locked(&mut g, cause, evidence, now_ns).0
    }

    /// Latch plus the caller's interrupt/cancel sweep, run
    /// under the SAME coordinator lock acquisition as the latch
    /// mutation (Dot/Astra P2). The in-flight set is captured
    /// under that lock, so the sweep is fenced to exactly the
    /// admissions this latch tainted — and because the sweep
    /// (worker interrupt arm + cancel enqueue) completes before
    /// the lock is released, no reopen, admission, start, or
    /// dispatch can linearize in between. Without this, a valid
    /// revalidation + fresh dispatch could clear the worker's
    /// latch interrupt (advancing its cleared-through
    /// watermark, which then refuses the delayed arm) and
    /// enqueue fresh work ahead of the latch cancel, leaving a
    /// tainted async continuation free to enter a synchronous
    /// loop that neither the refused arm nor the queued cancel
    /// can reach. With the sweep inside the lock, the arm and
    /// every cancel are enqueued before any fresh clear/invoke
    /// can be: the cancel precedes the fresh clear in the
    /// worker FIFO, and the armed interrupt deadline is live
    /// until that clear is processed.
    ///
    /// Sweep contract: bounded, non-blocking work only (atomic
    /// arm, ownership claim, unbounded-channel send), and it
    /// must NOT re-enter this coordinator (the lock is held).
    /// Lock order is coordinator -> ownership / worker latch
    /// lock / channel send; no path acquires those first and
    /// then the coordinator while holding them.
    pub fn latch_shared_integrity_with_sweep<F>(
        &self,
        cause: IntegrityCauseScope,
        evidence: impl Into<String>,
        sweep: F,
    ) -> IntegrityLatchSnapshot
    where
        F: FnOnce(&IntegrityLatchSnapshot, &[InvocationOwner]),
    {
        let evidence = Self::convert_latch_evidence(evidence);
        let mut g = self.inner.lock().unwrap();
        let now_ns = g.now_ns();
        let (snapshot, in_flight) = Self::latch_locked(&mut g, cause, evidence, now_ns);
        sweep(&snapshot, &in_flight);
        snapshot
    }

    pub fn latch_shared_integrity_at(
        &self,
        cause: IntegrityCauseScope,
        evidence: impl Into<String>,
        now_ms: u64,
    ) -> IntegrityLatchSnapshot {
        // Explicit-clock test path: conversion still precedes the
        // lock (see above); the injected instant is the commit
        // instant by contract.
        let evidence = Self::convert_latch_evidence(evidence);
        let mut g = self.inner.lock().unwrap();
        Self::latch_locked(&mut g, cause, evidence, now_ms.saturating_mul(1_000_000)).0
    }

    fn convert_latch_evidence(evidence: impl Into<String>) -> String {
        let mut evidence = evidence.into();
        while evidence.len() > 1024 {
            evidence.pop();
        }
        evidence
    }

    fn latch_locked(
        g: &mut CoordinatorInner,
        cause: IntegrityCauseScope,
        evidence: String,
        now_ns: u64,
    ) -> (IntegrityLatchSnapshot, Vec<InvocationOwner>) {
        let now_ms = now_ns / 1_000_000;
        // Drain expiry linearizes before the latch mutation
        // (Astra P2): a latch first observed after the logical
        // deadline, with no intervening poll, must not rewrite
        // already-due force-settlement — queued work settles
        // forced `Cancelled` (drain_forced) at the boundary,
        // not `SharedIntegrityFailure` at latch time, and the
        // drain phase/accounting advance exactly as a poll at
        // this instant would have done.
        g.advance_drain_locked(now_ns);
        // Every incident mints a fresh generation — including a
        // later same-scope fault coalesced into an already-latched
        // cause — so revalidation proof produced against the earlier
        // incident is stale. A clear -> latched transition also
        // mints a fresh epoch.
        let generation = g.next_latch_generation;
        g.next_latch_generation = g.next_latch_generation.saturating_add(1);
        // Monotonic state epoch: EVERY latch mutation (new
        // episode, added/coalesced cause, partial clear below)
        // mints a fresh epoch, so a proof can never match again
        // after the latch state returns to a look-alike shape
        // (ABA). Saturation mints u64::MAX, which revalidation
        // rejects fail-closed instead of wrapping/repeating.
        let epoch = g.next_latch_epoch;
        g.next_latch_epoch = g.next_latch_epoch.saturating_add(1);
        match &mut g.integrity_latch {
            None => {
                g.integrity_latch = Some(LatchRecord {
                    epoch,
                    causes: vec![LatchedCauseSnapshot {
                        scope: cause,
                        generation,
                        latched_at_ms: now_ms,
                    }],
                    evidence,
                    latched_at_ms: now_ms,
                    affected_unpublished: 0,
                    queued_settled: 0,
                });
            }
            Some(latch) => {
                latch.epoch = epoch;
                match latch.causes.iter_mut().find(|c| c.scope == cause) {
                    Some(existing) => {
                        existing.generation = generation;
                        existing.latched_at_ms = now_ms;
                    }
                    None => latch.causes.push(LatchedCauseSnapshot {
                        scope: cause,
                        generation,
                        latched_at_ms: now_ms,
                    }),
                }
                if !evidence.is_empty() && latch.evidence.len() < 1024 {
                    if !latch.evidence.is_empty() {
                        latch.evidence.push_str("; ");
                    }
                    latch.evidence.push_str(&evidence);
                    while latch.evidence.len() > 1024 {
                        latch.evidence.pop();
                    }
                }
            }
        }
        // Queued (admitted, not started) settle typed; started
        // work keeps its eventual terminal outcome but its
        // unpublished delivery is suppressed either way.
        let queued: Vec<u64> = g
            .records
            .iter()
            .filter(|(_, r)| !r.started && r.terminal.is_none())
            .map(|(id, _)| *id)
            .collect();
        let mut queued_settled = 0u64;
        for id in queued {
            if matches!(
                g.settle_record_locked(
                    id,
                    TerminalOutcome::SharedIntegrityFailure,
                    SettleKind::Aborted,
                ),
                Some(Ok(_))
            ) {
                queued_settled = queued_settled.saturating_add(1);
            }
        }
        let mut affected = 0u64;
        for record in g.records.values_mut() {
            // Taint every unsettled record, including one already
            // `Abandoned` (Astra P2): abandonment is not rewritten
            // to suppression, but its first dispatch after a valid
            // reopen must still be fenced — the handler must never
            // run for work bound before the latch.
            if record.terminal.is_none() {
                record.integrity_tainted = true;
            }
            if record.delivery == DeliveryState::Unpublished {
                record.delivery = DeliveryState::SuppressedUntrusted;
                affected = affected.saturating_add(1);
            }
        }
        g.suppressed_count = g.suppressed_count.saturating_add(affected);
        if let Some(latch) = &mut g.integrity_latch {
            latch.queued_settled = latch.queued_settled.saturating_add(queued_settled);
            latch.affected_unpublished = latch.affected_unpublished.saturating_add(affected);
        }
        // In-flight set fenced to this latch linearization
        // (Dot P2): started, unsettled, unacked at the instant
        // the latch tainted them — captured before cleanup and
        // under the same lock, so no reopen/fresh admission can
        // interleave into the caller's sweep.
        let mut in_flight: Vec<InvocationOwner> = g
            .records
            .values()
            .filter(|r| r.started && r.terminal.is_none() && !r.physical_acked)
            .map(|r| r.owner)
            .collect();
        in_flight.sort_unstable_by_key(|o| (o.invocation_id, o.identity.worker_index));
        // Suppression may complete records already acked+settled.
        let ids: Vec<u64> = g.records.keys().copied().collect();
        for id in ids {
            g.cleanup_record_locked(id);
        }
        (g.latch_snapshot().expect("latch just set"), in_flight)
    }

    pub fn integrity_latch(&self) -> Option<IntegrityLatchSnapshot> {
        self.inner.lock().unwrap().latch_snapshot()
    }

    /// Current latch epoch counter (0 = never latched; epochs
    /// mint from 1 and every latch mutation bumps). The host
    /// fences worker latch-interrupt clears to the epoch it
    /// observed when a fresh dispatch linearized.
    pub fn integrity_epoch(&self) -> u64 {
        self.inner
            .lock()
            .unwrap()
            .next_latch_epoch
            .saturating_sub(1)
    }

    pub fn is_shared_integrity_latched(&self) -> bool {
        self.inner.lock().unwrap().latched()
    }

    /// Scope-matched trusted revalidation (spec R3/B5): the
    /// ONLY in-process reopen path. Proof must bind the current
    /// latch epoch + exact generation set; mismatched, stale,
    /// incomplete, or unauthorized proof is rejected with the
    /// latch unchanged;
    /// ownership/host/unknown scopes cannot clear in-process at
    /// all. Clearing the last cause reopens admission in this
    /// same linearization — no admission binds against a
    /// half-cleared latch, and suppressed results stay
    /// suppressed.
    pub fn revalidate_shared_integrity(
        &self,
        proof: RevalidationProof,
        operator_authorized: bool,
    ) -> Result<RevalidationOutcome, RevalidationError> {
        let now = self.inner.lock().unwrap().now_ms();
        self.revalidate_shared_integrity_at(proof, operator_authorized, now)
    }

    pub fn revalidate_shared_integrity_at(
        &self,
        proof: RevalidationProof,
        operator_authorized: bool,
        now_ms: u64,
    ) -> Result<RevalidationOutcome, RevalidationError> {
        let mut g = self.inner.lock().unwrap();
        // A published plan is draining even if neither
        // begin_drain_plan caller linearized yet: reopening
        // must report admission_still_draining truthfully.
        g.install_published_plan_locked();
        let latch = g
            .integrity_latch
            .as_ref()
            .ok_or(RevalidationError::NotLatched)?;
        if !operator_authorized {
            return Err(RevalidationError::OperatorAuthorizationRequired);
        }
        if !latch.causes.iter().any(|c| c.scope == proof.scope()) {
            return Err(RevalidationError::ScopeMismatch);
        }
        if proof.scope().requires_restart() {
            return Err(RevalidationError::RequiresRestart);
        }
        // Bind to the CURRENT incident: epoch + exact generation
        // set. A same-scope re-fault, an added cause, or a partial
        // clear since the proof was produced makes it stale —
        // rejected here, before anything reopens.
        let mut current_set = [0u64; 5];
        for c in &latch.causes {
            current_set[c.scope.index()] = c.generation;
        }
        match proof.latch_binding() {
            // u64::MAX is the saturation sentinel: never a valid
            // binding, so exhausted counters fail closed rather
            // than letting a stale proof match a repeated value.
            Some((coordinator_id, epoch, generation_set))
                if coordinator_id == g.coordinator_id
                    && epoch != u64::MAX
                    && !current_set.contains(&u64::MAX)
                    && epoch == latch.epoch
                    && generation_set == current_set => {}
            _ => return Err(RevalidationError::StaleProof),
        }
        if !proof.is_complete() {
            return Err(RevalidationError::IncompleteProof);
        }
        // Partial clear is a latch-state mutation: bump the
        // monotonic epoch so proof produced before it (even for
        // a remaining cause, even if the cause set later returns
        // to the same shape) is stale.
        let bumped_epoch = g.next_latch_epoch;
        g.next_latch_epoch = g.next_latch_epoch.saturating_add(1);
        let latch = g.integrity_latch.as_mut().expect("checked above");
        latch.causes.retain(|c| c.scope != proof.scope());
        latch.epoch = bumped_epoch;
        if latch.causes.is_empty() {
            let duration = now_ms.saturating_sub(latch.latched_at_ms);
            g.integrity_latch = None;
            Ok(RevalidationOutcome::Reopened {
                latch_duration_ms: duration,
                admission_still_draining: g.draining(),
            })
        } else {
            Ok(RevalidationOutcome::PartiallyCleared {
                remaining: latch.causes.iter().map(|c| c.scope).collect(),
            })
        }
    }

    /// Record the terminal outcome for one admission (spec
    /// P1.7/R1): exactly one linearizes, later attempts observe
    /// it. `None` if the record is already cleaned up.
    pub fn settle_terminal(
        &self,
        admission_id: u64,
        outcome: TerminalOutcome,
    ) -> Option<Result<TerminalOutcome, TerminalOutcome>> {
        let mut g = self.inner.lock().unwrap();
        let now = g.now_ns();
        g.advance_drain_locked(now);
        g.settle_record_locked(admission_id, outcome, SettleKind::Completed)
    }

    /// Caller-abandoned settlement (client disconnect / response
    /// future drop): the outcome linearizes exactly like
    /// `settle_terminal`, but drain accounting counts it aborted,
    /// never completed — the caller left before delivery, even
    /// inside the drain window and before any interrupt request.
    pub fn settle_terminal_aborted(
        &self,
        admission_id: u64,
        outcome: TerminalOutcome,
    ) -> Option<Result<TerminalOutcome, TerminalOutcome>> {
        let mut g = self.inner.lock().unwrap();
        let now = g.now_ns();
        g.advance_drain_locked(now);
        g.settle_record_locked(admission_id, outcome, SettleKind::Aborted)
    }

    /// `settle_terminal` on an injectable clock: drain expiry
    /// at `now_ms` linearizes BEFORE the caller's outcome, so a
    /// settlement racing past the logical deadline observes the
    /// forced `Cancelled` (counted aborted) instead of winning
    /// as a late completion merely because nobody polled.
    pub fn settle_terminal_at(
        &self,
        admission_id: u64,
        outcome: TerminalOutcome,
        now_ms: u64,
    ) -> Option<Result<TerminalOutcome, TerminalOutcome>> {
        let mut g = self.inner.lock().unwrap();
        g.advance_drain_locked(now_ms.saturating_mul(1_000_000));
        g.settle_record_locked(admission_id, outcome, SettleKind::Completed)
    }

    /// Publication linearization point (spec R1): deliver only
    /// if no latch linearized first and the invocation was not
    /// drain-forced. The committed terminal outcome is never
    /// rewritten by suppression.
    pub fn try_publish(&self, admission_id: u64) -> PublicationDecision {
        let mut g = self.inner.lock().unwrap();
        // Expiry linearizes before publication too: a result
        // settled/published after the logical deadline without
        // an intervening poll is drain-aborted, never delivered.
        let now = g.now_ns();
        g.advance_drain_locked(now);
        let latched = g.latched();
        let mut count_delivered = false;
        let mut count_suppressed = false;
        let decision = match g.records.get_mut(&admission_id) {
            None => return PublicationDecision::UnknownAdmission,
            Some(record) => match record.delivery {
                DeliveryState::Delivered => PublicationDecision::Delivered,
                DeliveryState::SuppressedUntrusted => PublicationDecision::SuppressedUntrusted,
                DeliveryState::Abandoned => PublicationDecision::Abandoned,
                DeliveryState::Unpublished => {
                    if record.terminal.is_none() {
                        PublicationDecision::NotSettled
                    } else if record.drain_forced {
                        record.delivery = DeliveryState::Abandoned;
                        PublicationDecision::DrainAborted
                    } else if latched {
                        // Defensive: latch normally suppresses
                        // proactively; a record created before the
                        // latch but somehow still unpublished is
                        // suppressed here, never delivered.
                        record.delivery = DeliveryState::SuppressedUntrusted;
                        count_suppressed = true;
                        PublicationDecision::SuppressedUntrusted
                    } else {
                        record.delivery = DeliveryState::Delivered;
                        count_delivered = true;
                        PublicationDecision::Delivered
                    }
                }
            },
        };
        if count_delivered {
            g.delivered_count = g.delivered_count.saturating_add(1);
        }
        if count_suppressed {
            g.suppressed_count = g.suppressed_count.saturating_add(1);
        }
        g.cleanup_record_locked(admission_id);
        decision
    }

    pub fn invocation_snapshot(&self, admission_id: u64) -> Option<InvocationSnapshot> {
        let g = self.inner.lock().unwrap();
        g.records.get(&admission_id).map(|r| InvocationSnapshot {
            admission_id,
            owner: r.owner,
            terminal: r.terminal,
            delivery: r.delivery,
            started: r.started,
            physical_acked: r.physical_acked,
            drain_forced: r.drain_forced,
            interrupt_requested: r.interrupt_requested,
        })
    }

    /// Delivery accounting (spec metrics): delivered vs
    /// suppressed_untrusted, counted at the transition.
    pub fn delivery_counts(&self) -> (u64, u64) {
        let g = self.inner.lock().unwrap();
        (g.delivered_count, g.suppressed_count)
    }

    /// Apply externally-observed gate signals (engine poison
    /// flags, runtime drain) to coordinator state. Caller must
    /// already hold the coordinator lock: applying the snapshot
    /// and the admission/start decision it feeds are one
    /// linearization point.
    ///
    /// Sampled-flag contract: `quarantined` is a snapshot the
    /// caller sampled BEFORE acquiring the coordinator lock; a
    /// poison flip after sampling is observed by the next
    /// decision. Drain is NOT sampled: callers pass the live
    /// `DrainGate` and it is re-read under this lock (Dot P2),
    /// so a request that sampled `false` before the flip but
    /// acquires the coordinator after it still refuses — the
    /// stale-false interleaving cannot admit/start past the
    /// cutoff while `begin_drain_plan` waits on this mutex. A
    /// flip after the re-read linearizes after this decision:
    /// that work is in-flight work the drain then waits on.
    fn apply_gates_locked(g: &mut CoordinatorInner, draining: bool, quarantined: &[Option<u64>]) {
        // Published plan first: admission/start refuse from the
        // fence even if the gate flip has not been sampled.
        g.install_published_plan_locked();
        let now_ms = g.now_ms();
        for i in 0..g.slots.len() {
            // Generation-fenced poison sample (Dot P2): Some(gen)
            // quarantines only if the slot still carries exactly
            // that generation under this lock; a stale predecessor
            // sample resuming after RecoveryOk is dropped, never
            // applied to the healthy successor.
            if let Some(Some(generation)) = quarantined.get(i) {
                if g.slots[i].identity().generation == *generation {
                    g.quarantine_locked(i, now_ms);
                }
            }
        }
        if draining {
            // Refuse admission/readiness from the sampled signal,
            // but do NOT begin the drain here: deadlines derive
            // only from the trusted plan's `begin_drain_plan`.
            // The signal thread publishes the host force deadline
            // before taking this mutex (so a contended coordinator
            // lock cannot delay the host cutoff), which means a
            // racing admit/start can observe `draining=true`
            // before the plan linearized — it must not anchor
            // the drain clock at its own instant.
            g.drain_signalled = true;
        }
    }

    /// Admit with gate sync linearized into the same lock
    /// acquisition as the admission decision (runtime dispatch
    /// path). Equivalent to syncing quarantine/drain and then
    /// `admit`, minus the interleaving window between them.
    /// The live drain gate is re-read under the coordinator
    /// lock; `quarantined` is caller-sampled (see contract on
    /// `apply_gates_locked`).
    pub fn admit_with_gates(
        &self,
        invocation_id: u64,
        drain_gate: &DrainGate,
        quarantined: &[Option<u64>],
    ) -> Result<Admission, AdmissionRejection> {
        let mut g = self.inner.lock().unwrap();
        Self::apply_gates_locked(&mut g, drain_gate.is_draining(), quarantined);
        self.admit_locked(&mut g, invocation_id)
    }

    /// Admit one invocation: select the next eligible (Ready)
    /// worker round-robin over the eligible set and reserve one
    /// physical-ledger unit in the same atomic step. Rejection
    /// reasons follow spec P1.6 precedence and are counted.
    pub fn admit(&self, invocation_id: u64) -> Result<Admission, AdmissionRejection> {
        let mut g = self.inner.lock().unwrap();
        self.admit_locked(&mut g, invocation_id)
    }

    fn admit_locked(
        &self,
        g: &mut CoordinatorInner,
        invocation_id: u64,
    ) -> Result<Admission, AdmissionRejection> {
        // A published plan closes admission even before the
        // gate flip / begin_drain_plan linearizes; the
        // preflight also force-settles overdue work so this
        // refusal never leaves stale pending accounting.
        g.deadline_preflight_locked();
        g.sync_saturation_locked();
        let states = g.states();
        let healthy = states.iter().filter(|s| s.is_healthy()).count();
        let eligible: Vec<usize> = states
            .iter()
            .enumerate()
            .filter(|(_, s)| s.is_admission_eligible())
            .map(|(i, _)| i)
            .collect();
        let rejection = if g.latched() {
            Some(AdmissionRejection::SharedIntegrity)
        } else if g.draining() {
            Some(AdmissionRejection::Draining)
        } else if eligible.is_empty() {
            // Zero eligible: worker-state reason wins even when the
            // physical bound is also exhausted (P1.6).
            Some(if healthy > 0 {
                AdmissionRejection::Saturated
            } else {
                AdmissionRejection::NoEligibleWorker
            })
        } else if !g.ledger().has_headroom() || g.next_admission_id == u64::MAX {
            // Bound full, or admission-id space exhausted: fail
            // closed rather than ever reissuing an id that could
            // collide in the pending-ack registry.
            Some(AdmissionRejection::PhysicalCapacity)
        } else {
            None
        };
        if let Some(reason) = rejection {
            g.rejections[reason.index()] += 1;
            return Err(reason);
        }
        // Round-robin over the eligible set only: cursor is a
        // worker index; advance to the next eligible at/after it,
        // wrapping once. Quarantined/saturated workers are skipped
        // and never consume a turn.
        let start = if g.slots.is_empty() {
            0
        } else {
            g.cursor % g.slots.len()
        };
        let chosen = eligible
            .iter()
            .copied()
            .find(|&i| i >= start)
            .unwrap_or(eligible[0]);
        g.cursor = chosen + 1;
        g.reserved += 1;
        let admission_id = g.next_admission_id;
        g.next_admission_id += 1;
        debug_assert!(g.ledger().committed() <= g.bound);
        let owner = InvocationOwner {
            identity: g.slots[chosen].identity(),
            invocation_id,
        };
        g.logical_pending_count += 1;
        g.note_reserved_locked(owner.identity);
        g.records.insert(
            admission_id,
            InvocationRecord {
                owner,
                terminal: None,
                delivery: DeliveryState::Unpublished,
                started: false,
                physical_acked: false,
                drain_forced: false,
                interrupt_requested: false,
                pending_at_drain: false,
                integrity_tainted: false,
            },
        );
        // Only the chosen slot's load changed (Dot P2).
        g.sync_slot_saturation_locked(chosen);
        Ok(Admission {
            admission_id,
            owner,
            inner: std::sync::Arc::clone(&self.inner),
            plan_fence: std::sync::Arc::clone(&self.plan_fence),
            phase: Mutex::new(AdmissionPhase::Reserved),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AdmissionPhase {
    Reserved,
    Live,
    /// Caller abandoned (outer timeout / drop) before the worker
    /// terminal ack: the physical unit stays counted in `live`
    /// and registered in `pending_terminal_acks` until acked.
    AwaitingAck,
    Released,
}

/// One admitted invocation's physical-ledger unit. `start`
/// revalidates generation + eligibility and converts
/// reserved -> live atomically (Queued -> Running, total
/// unchanged), or unwinds the reservation and rejects. The live
/// unit is released ONLY by the worker terminal ack
/// (`acknowledge_terminal` / `finish`): caller timeout or drop
/// moves it to the pending-ack registry, still counted against
/// the bound, so delayed worker cleanup can never oversubscribe
/// the physical bound. A never-started reservation is released
/// on drop (it never reached a worker).
pub struct Admission {
    /// Coordinator-unique, never reused in-process. This is the
    /// pending-ack registry key; `owner` alone is not unique
    /// under caller invocation-id reuse.
    admission_id: u64,
    owner: InvocationOwner,
    inner: std::sync::Arc<Mutex<CoordinatorInner>>,
    plan_fence: std::sync::Arc<std::sync::OnceLock<ShutdownPlan>>,
    phase: Mutex<AdmissionPhase>,
}

impl Admission {
    pub fn admission_id(&self) -> u64 {
        self.admission_id
    }

    pub fn owner(&self) -> InvocationOwner {
        self.owner
    }

    pub fn worker_index(&self) -> usize {
        self.owner.identity.worker_index
    }

    /// Queued -> Running linearization with revalidation: the
    /// reserved worker must still carry the exact admitted
    /// generation and still be admission-eligible, and the
    /// drain / shared-integrity gates must still be open. On
    /// any failure the reservation is unwound in the same step
    /// and the typed reason returned; the caller must not
    /// dispatch and may re-admit (a healthy peer can take it).
    pub fn start(&self) -> Result<(), AdmissionRejection> {
        self.start_inner_gate(None, &[])
    }

    /// Start with gate sync linearized into the same lock
    /// acquisition as revalidation (runtime dispatch path).
    /// The live drain gate is re-read under the coordinator
    /// lock (Dot P2 stale-false): a start that sampled
    /// `false` before the flip but acquires the lock after it
    /// refuses typed Draining, reservation unwound, never
    /// dispatched — even while `begin_drain_plan` still waits
    /// on this mutex. A flip after the re-read linearizes
    /// after this start (in-flight work the drain waits on).
    /// `quarantined` remains caller-sampled.
    pub fn start_with_gates(
        &self,
        drain_gate: &DrainGate,
        quarantined: &[Option<u64>],
    ) -> Result<(), AdmissionRejection> {
        // Recheck happens in start_inner under the lock; pass
        // the gate through by sampling inside the lock there.
        self.start_inner_gate(Some(drain_gate), quarantined)
    }

    fn start_inner_gate(
        &self,
        drain_gate: Option<&DrainGate>,
        quarantined: &[Option<u64>],
    ) -> Result<(), AdmissionRejection> {
        let mut phase = self.phase.lock().unwrap();
        if *phase != AdmissionPhase::Reserved {
            return Err(AdmissionRejection::WorkerIneligible);
        }
        let mut g = self.inner.lock().unwrap();
        AdmissionCoordinator::apply_gates_locked(
            &mut g,
            drain_gate.is_some_and(|gate| gate.is_draining()),
            quarantined,
        );
        // Deadline preflight (Dot P2): a start refusal after
        // the force deadline must observe the forced
        // settlement, not settle queued work itself with
        // pending_at_drain still false (uncounted aborted).
        g.deadline_preflight_locked();
        let (identity, state) = g
            .slots
            .get(self.owner.identity.worker_index)
            .map(|slot| slot.snapshot())
            .unwrap_or((self.owner.identity, WorkerState::Stopped));
        // Queued work already settled terminally (by a latch or the
        // drain force) must never dispatch — not even after the
        // latch later clears. Its committed outcome stands.
        let already_terminal = g.records.get(&self.admission_id).and_then(|r| r.terminal);
        let rejection = if already_terminal == Some(TerminalOutcome::SharedIntegrityFailure) {
            Some(AdmissionRejection::SharedIntegrity)
        } else if already_terminal.is_some() {
            Some(AdmissionRejection::Draining)
        } else if g.latched() {
            Some(AdmissionRejection::SharedIntegrity)
        } else if g.draining() {
            Some(AdmissionRejection::Draining)
        } else if identity != self.owner.identity || !state.is_healthy() {
            // Already-admitted queued work starts on a Saturated
            // worker: saturation gates NEW admission, not the
            // start of work that already holds a reservation
            // (Phase 5 load-driven saturation would otherwise
            // reject the very admission that filled the slot).
            // Quarantine/recovering/draining still refuse.
            Some(AdmissionRejection::WorkerIneligible)
        } else {
            None
        };
        if let Some(reason) = rejection {
            g.reserved = g.reserved.saturating_sub(1);
            g.rejections[reason.index()] += 1;
            *phase = AdmissionPhase::Released;
            // Queued work settles typed exactly once and never
            // re-dispatches. A latch may already have settled it
            // SharedIntegrityFailure; that outcome stands.
            let outcome = match reason {
                AdmissionRejection::SharedIntegrity => TerminalOutcome::SharedIntegrityFailure,
                AdmissionRejection::WorkerIneligible => TerminalOutcome::WorkerUnavailable,
                _ => TerminalOutcome::Cancelled,
            };
            g.mark_physical_acked_locked(self.admission_id);
            let _ = g.settle_record_locked(self.admission_id, outcome, SettleKind::Aborted);
            g.abandon_delivery_locked(self.admission_id);
            g.cleanup_record_locked(self.admission_id);
            g.maybe_settle_drain_locked();
            return Err(reason);
        }
        g.reserved = g.reserved.saturating_sub(1);
        g.live += 1;
        g.mark_started_locked(self.admission_id);
        *phase = AdmissionPhase::Live;
        Ok(())
    }

    /// Dispatch linearization vs coordinator terminal state
    /// (Astra P2): run `dispatch` (the engine enqueue) only if
    /// this admission is still logically live, holding the
    /// coordinator mutex across the enqueue so drain
    /// force-settlement cannot interleave between the check and
    /// the enqueue. Either the enqueue completes first (the
    /// invocation is in-flight work the drain then settles), or
    /// force-settlement linearized first — including expiry
    /// observed by this call itself via `advance_drain_locked`,
    /// with no intervening poll — and `dispatch` never runs:
    /// work whose logical outcome already committed `Cancelled`
    /// at the force boundary must not execute afterwards merely
    /// because the shutdown driver could not claim cancel under
    /// a contended engine lock. `dispatch` must be non-blocking
    /// (an unbounded channel send) and must not re-enter the
    /// coordinator; the runtime calls this holding the engine
    /// lock, giving the one lock order engine > ownership >
    /// coordinator.
    ///
    /// The shared-integrity latch is the same linearization
    /// (Astra P2, spec B5): work admitted and started before
    /// the latch but not yet dispatched must not execute after
    /// it — the latch settles queued work and suppresses
    /// unpublished results, but a started-not-dispatched
    /// admission is in neither set, so without this check the
    /// handler would still run on a fleet already declared
    /// untrusted. The fence is the record's durable disposition,
    /// not just the latch's current state (Dot P2): the latch
    /// stamps every then-unpublished record
    /// `SuppressedUntrusted`, a state that is never rewritten,
    /// so a clearable latch validly revalidated before this
    /// admission's first dispatch still cannot let the handler
    /// run — result suppression alone would not prevent its
    /// side effects. Fresh admissions bound after reopen carry
    /// `Unpublished` and dispatch normally. Refusal settles it
    /// typed `SharedIntegrityFailure` (aborted) under the same
    /// lock; the caller's gate-refusal settlement then observes
    /// the committed outcome and only releases the physical
    /// unit. Logical/physical accounting is unchanged.
    ///
    /// Only `DeliveryState::Unpublished` may dispatch (Astra P2):
    /// a record abandoned before the latch keeps `Abandoned`
    /// delivery across it, so a suppressed-only fence let
    /// `start -> abandon_delivery -> latch -> reopen -> dispatch`
    /// execute the handler. The latch therefore also stamps a
    /// durable `integrity_tainted` flag on every unsettled
    /// record; tainted work refuses typed shared-integrity
    /// forever, and any other finalized delivery refuses as
    /// not-live (caller already gone — dispatching would run
    /// side effects nobody awaits).
    pub fn dispatch_if_live<F: FnOnce(u64)>(&self, dispatch: F) -> DispatchOutcome {
        let mut g = self.inner.lock().unwrap();
        let now = g.now_ns();
        g.advance_drain_locked(now);
        let Some(record) = g.records.get(&self.admission_id) else {
            return DispatchOutcome::RefusedNotLive;
        };
        // Every refusal classifies through the one authoritative
        // classifier (Astra P2), shared with the prior-claim
        // branch below: a committed outcome is mirrored (forced
        // `Cancelled` + latch is draining on BOTH branches,
        // committed `SharedIntegrityFailure` is shared-integrity
        // on both), and only unsettled tainted work settles
        // typed here.
        // Generation fence (Phase 4): work bound to a replaced
        // generation must never dispatch onto the replacement
        // engine. It settles typed WorkerUnavailable (queued on
        // a quarantined/replaced generation, spec fate table)
        // unless a committed/tainted disposition already
        // classifies it through the authoritative classifier.
        // Identity alone is not enough during replacement
        // (Dot P2): the slot still carries the predecessor
        // identity throughout Recovering, while the runtime may
        // already have swapped in the fresh engine. Started
        // predecessor work must refuse typed WorkerUnavailable
        // unless the slot is healthy (Ready/Saturated) under
        // exactly this generation — never enqueue onto the
        // replacement engine, and never onto a quarantined one.
        let (identity_current, slot_healthy) = g
            .slots
            .get(self.owner.identity.worker_index)
            .map(|s| {
                let (identity, state) = s.snapshot();
                (identity == self.owner.identity, state.is_healthy())
            })
            .unwrap_or((false, false));
        // Copy the record facts out before any mutation below.
        let (started, physical_acked, terminal, drain_forced, tainted, delivery) = (
            record.started,
            record.physical_acked,
            record.terminal,
            record.drain_forced,
            record.integrity_tainted,
            record.delivery,
        );
        if (!identity_current || !slot_healthy) && terminal.is_none() && !tainted && !g.latched() {
            let _ = g.settle_record_locked(
                self.admission_id,
                TerminalOutcome::WorkerUnavailable,
                SettleKind::Aborted,
            );
            return DispatchOutcome::RefusedWorkerUnavailable;
        }
        if !started
            || physical_acked
            || terminal.is_some()
            || drain_forced
            || g.latched()
            || tainted
            || delivery != DeliveryState::Unpublished
            || !identity_current
            || !slot_healthy
        {
            return g.classify_dispatch_refusal_locked(self.admission_id);
        }
        // The closure receives the latch epoch observed under
        // this same lock (Dot P2): the host fences its worker
        // latch-interrupt clear to exactly this epoch, so a
        // latch episode that begins after this linearization
        // can never be disarmed by this dispatch, and an
        // episode cleared before it cannot kill this fresh work.
        dispatch(g.next_latch_epoch.saturating_sub(1));
        DispatchOutcome::Dispatched
    }

    /// Typed refusal reason when the ownership cancel claim was
    /// already consumed before dispatch (Dot P2): the claim
    /// alone does not say WHY it was claimed. Classification is
    /// the same authoritative classifier `dispatch_if_live`
    /// uses (Astra P2): unsettled integrity-tainted work (the
    /// latch sweep claimed it) refuses shared-integrity and
    /// settles typed `SharedIntegrityFailure` here — never
    /// mislabelled draining/Cancelled by the caller's generic
    /// cleanup — while a committed outcome is mirrored as-is,
    /// so force-`Cancelled` + latch refuses not-live/draining
    /// on this branch exactly as on the dispatch branch, and
    /// the caller's gate-refusal settlement observes the same
    /// committed outcome either way. Otherwise the claim was
    /// drain/drop/timeout and the refusal stays not-live for
    /// the caller to settle.
    pub fn refuse_dispatch_after_claim(&self) -> DispatchOutcome {
        let mut g = self.inner.lock().unwrap();
        let now = g.now_ns();
        g.advance_drain_locked(now);
        g.classify_dispatch_refusal_locked(self.admission_id)
    }

    /// Caller is abandoning before the worker terminal ack
    /// (outer timeout): hold the live unit in the pending-ack
    /// registry instead of releasing it. Idempotent. A
    /// never-started admission just releases its reservation.
    pub fn detach_awaiting_terminal_ack(&self) {
        let mut phase = self.phase.lock().unwrap();
        let mut g = self.inner.lock().unwrap();
        // Deadline preflight (Dot P2): see
        // `deadline_preflight_locked`.
        g.deadline_preflight_locked();
        match *phase {
            AdmissionPhase::Reserved => {
                g.reserved = g.reserved.saturating_sub(1);
                *phase = AdmissionPhase::Released;
                // Never reached a worker: logical settlement is
                // Cancelled, no result will be published.
                g.mark_physical_acked_locked(self.admission_id);
                let _ = g.settle_record_locked(
                    self.admission_id,
                    TerminalOutcome::Cancelled,
                    SettleKind::Aborted,
                );
                g.abandon_delivery_locked(self.admission_id);
                g.cleanup_record_locked(self.admission_id);
                g.maybe_settle_drain_locked();
            }
            AdmissionPhase::Live => {
                g.pending_terminal_acks
                    .insert(self.admission_id, self.owner);
                *phase = AdmissionPhase::AwaitingAck;
            }
            AdmissionPhase::AwaitingAck | AdmissionPhase::Released => {}
        }
    }

    /// Record the terminal outcome (spec P1.7): exactly one
    /// linearizes; a later attempt observes it. Call before
    /// `try_publish`.
    pub fn settle_terminal(
        &self,
        outcome: TerminalOutcome,
    ) -> Option<Result<TerminalOutcome, TerminalOutcome>> {
        AdmissionCoordinator {
            inner: std::sync::Arc::clone(&self.inner),
            plan_fence: std::sync::Arc::clone(&self.plan_fence),
        }
        .settle_terminal(self.admission_id, outcome)
    }

    /// Caller-abandoned settlement: drain accounting counts
    /// aborted, never completed (see coordinator variant).
    pub fn settle_terminal_aborted(
        &self,
        outcome: TerminalOutcome,
    ) -> Option<Result<TerminalOutcome, TerminalOutcome>> {
        AdmissionCoordinator {
            inner: std::sync::Arc::clone(&self.inner),
            plan_fence: std::sync::Arc::clone(&self.plan_fence),
        }
        .settle_terminal_aborted(self.admission_id, outcome)
    }

    /// Injectable-clock `settle_terminal` (drain expiry at
    /// `now_ms` linearizes first; see coordinator variant).
    pub fn settle_terminal_at(
        &self,
        outcome: TerminalOutcome,
        now_ms: u64,
    ) -> Option<Result<TerminalOutcome, TerminalOutcome>> {
        AdmissionCoordinator {
            inner: std::sync::Arc::clone(&self.inner),
            plan_fence: std::sync::Arc::clone(&self.plan_fence),
        }
        .settle_terminal_at(self.admission_id, outcome, now_ms)
    }

    /// Publication linearization point (spec R1): `Delivered`
    /// only if no shared-integrity latch linearized first and
    /// the invocation was not drain-forced. Suppression never
    /// rewrites the committed terminal outcome.
    pub fn try_publish(&self) -> PublicationDecision {
        // Delegate through a coordinator view over the same
        // inner state so admission- and coordinator-level
        // publication share one linearization.
        AdmissionCoordinator {
            inner: std::sync::Arc::clone(&self.inner),
            plan_fence: std::sync::Arc::clone(&self.plan_fence),
        }
        .try_publish(self.admission_id)
    }

    /// No result will be published (caller gone): finalizes
    /// delivery as Abandoned unless already delivered or
    /// suppressed. Does not settle the terminal outcome.
    pub fn abandon_delivery(&self) {
        let mut g = self.inner.lock().unwrap();
        // Deadline preflight (Dot P2): abandoning delivery
        // after the force deadline observes the forced
        // settlement first, so a later ack cannot settle
        // abandoned work uncounted.
        g.deadline_preflight_locked();
        g.abandon_delivery_locked(self.admission_id);
    }

    pub fn snapshot(&self) -> Option<InvocationSnapshot> {
        AdmissionCoordinator {
            inner: std::sync::Arc::clone(&self.inner),
            plan_fence: std::sync::Arc::clone(&self.plan_fence),
        }
        .invocation_snapshot(self.admission_id)
    }

    /// Worker terminal ack: the worker has finished cleanup for
    /// this invocation, so its physical unit is released exactly
    /// once, from whichever phase the ack finds it. Safe to call
    /// repeatedly; a duplicate ack never double-releases.
    pub fn acknowledge_terminal(&self) {
        let mut phase = self.phase.lock().unwrap();
        let mut g = self.inner.lock().unwrap();
        // Deadline preflight (Dot P2): see
        // `deadline_preflight_locked`. Runs even on the
        // Released early-return path, so an ack-before-settle
        // record still force-settles at the boundary.
        g.deadline_preflight_locked();
        let never_started = *phase == AdmissionPhase::Reserved;
        match *phase {
            AdmissionPhase::Reserved => {
                g.reserved = g.reserved.saturating_sub(1);
            }
            AdmissionPhase::Live => {
                g.live = g.live.saturating_sub(1);
            }
            AdmissionPhase::AwaitingAck => {
                if g.pending_terminal_acks.remove(&self.admission_id).is_some() {
                    g.live = g.live.saturating_sub(1);
                }
            }
            AdmissionPhase::Released => return,
        }
        *phase = AdmissionPhase::Released;
        g.mark_physical_acked_locked(self.admission_id);
        if never_started {
            // Acked before dispatch (e.g. ownership tracking
            // failed closed): settle Cancelled, publish nothing.
            let _ = g.settle_record_locked(
                self.admission_id,
                TerminalOutcome::Cancelled,
                SettleKind::Aborted,
            );
            g.abandon_delivery_locked(self.admission_id);
        } else {
            // Caller gone + worker ack: complete the logical
            // settlement. Caller present: ack invents no outcome;
            // settle + publish/abandon remains its contract.
            let abandoned_unsettled = g
                .records
                .get(&self.admission_id)
                .is_some_and(|r| r.delivery == DeliveryState::Abandoned && r.terminal.is_none());
            if abandoned_unsettled {
                let _ = g.settle_record_locked(
                    self.admission_id,
                    TerminalOutcome::Cancelled,
                    SettleKind::Aborted,
                );
            }
        }
        g.cleanup_record_locked(self.admission_id);
        // Phase 4: this ack may zero a replaced predecessor's
        // request units; the footprint charge releases here
        // only if join proof already landed (Dot P2).
        g.release_footprints_locked();
        g.maybe_settle_drain_locked();
    }

    /// Alias kept for call sites that already hold the worker
    /// outcome (that outcome IS the terminal ack).
    pub fn finish(&self) {
        self.acknowledge_terminal();
    }
}

impl Drop for Admission {
    fn drop(&mut self) {
        // Caller gone. Never-started: release the reservation.
        // Live: hold the physical unit in the pending-ack
        // registry until the worker terminal ack, but settle
        // logically now (Cancelled, delivery Abandoned) so a
        // stuck worker cannot block logical drain settlement.
        // A committed terminal outcome / delivered / suppressed
        // delivery is never rewritten.
        let mut phase = self.phase.lock().unwrap();
        let mut g = self.inner.lock().unwrap();
        // Deadline preflight (Dot P2): a drop that wins the
        // mutex after the force deadline — plan fenced, drain
        // record not yet installed — must observe the forced
        // settlement (drain_forced + aborted count), not
        // settle directly uncounted.
        g.deadline_preflight_locked();
        match *phase {
            AdmissionPhase::Reserved => {
                g.reserved = g.reserved.saturating_sub(1);
                *phase = AdmissionPhase::Released;
                g.mark_physical_acked_locked(self.admission_id);
                let _ = g.settle_record_locked(
                    self.admission_id,
                    TerminalOutcome::Cancelled,
                    SettleKind::Aborted,
                );
                g.abandon_delivery_locked(self.admission_id);
            }
            AdmissionPhase::Live | AdmissionPhase::AwaitingAck => {
                if *phase == AdmissionPhase::Live {
                    g.pending_terminal_acks
                        .insert(self.admission_id, self.owner);
                    *phase = AdmissionPhase::AwaitingAck;
                }
                let _ = g.settle_record_locked(
                    self.admission_id,
                    TerminalOutcome::Cancelled,
                    SettleKind::Aborted,
                );
                g.abandon_delivery_locked(self.admission_id);
            }
            AdmissionPhase::Released => {
                // Ack-before-settle: the physical unit is already
                // released but the record may still be unsettled
                // with unpublished delivery. Caller gone now, so
                // complete the logical settlement here — otherwise
                // the record (and logical drain pending) leaks
                // forever, since no ack/settle will ever arrive.
                let unsettled = g
                    .records
                    .get(&self.admission_id)
                    .is_some_and(|r| r.terminal.is_none());
                if unsettled {
                    let _ = g.settle_record_locked(
                        self.admission_id,
                        TerminalOutcome::Cancelled,
                        SettleKind::Aborted,
                    );
                }
                g.abandon_delivery_locked(self.admission_id);
            }
        }
        g.cleanup_record_locked(self.admission_id);
        g.maybe_settle_drain_locked();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn slot_ready() -> WorkerSlot {
        let s = WorkerSlot::new(0);
        s.apply(WorkerEvent::InitOk).unwrap();
        s
    }

    #[test]
    fn healthy_and_eligible_follow_spec_table() {
        use WorkerState as S;
        for (state, healthy, eligible) in [
            (S::Starting, false, false),
            (S::Ready, true, true),
            (S::Saturated, true, false),
            (S::Quarantined, false, false),
            (S::Recovering, false, false),
            (S::Draining, false, false),
            (S::Stopped, false, false),
        ] {
            assert_eq!(state.is_healthy(), healthy, "{state:?} healthy");
            assert_eq!(
                state.is_admission_eligible(),
                eligible,
                "{state:?} eligible"
            );
        }
    }

    #[test]
    fn legal_transition_paths() {
        use WorkerEvent as E;
        use WorkerState as S;
        assert_eq!(transition(S::Starting, E::InitOk), Ok(S::Ready));
        assert_eq!(transition(S::Starting, E::InitFail), Ok(S::Quarantined));
        assert_eq!(
            transition(S::Ready, E::SaturationHighWatermark),
            Ok(S::Saturated)
        );
        assert_eq!(
            transition(S::Saturated, E::SaturationLowWatermark),
            Ok(S::Ready)
        );
        assert_eq!(transition(S::Ready, E::QuarantineFault), Ok(S::Quarantined));
        assert_eq!(
            transition(S::Saturated, E::QuarantineFault),
            Ok(S::Quarantined)
        );
        assert_eq!(
            transition(S::Quarantined, E::ReplacementBuildBegins),
            Ok(S::Recovering)
        );
        assert_eq!(transition(S::Recovering, E::RecoveryOk), Ok(S::Ready));
        assert_eq!(
            transition(S::Recovering, E::RecoveryFail),
            Ok(S::Quarantined)
        );
        assert_eq!(transition(S::Draining, E::DrainSettled), Ok(S::Stopped));
    }

    #[test]
    fn quarantined_to_ready_directly_is_illegal() {
        // Spec P1.3: recovery always passes Recovering + self-check.
        let s = slot_ready();
        s.apply(WorkerEvent::QuarantineFault).unwrap();
        assert!(s.apply(WorkerEvent::InitOk).is_err());
        assert!(s.apply(WorkerEvent::RecoveryOk).is_err());
        assert_eq!(s.state(), WorkerState::Quarantined, "illegal never coerces");
        assert_eq!(s.illegal_transition_count(), 2);
    }

    #[test]
    fn shutdown_dominates_every_non_stopped_state() {
        use WorkerState as S;
        for from in [
            S::Starting,
            S::Ready,
            S::Saturated,
            S::Quarantined,
            S::Recovering,
            S::Draining,
        ] {
            assert_eq!(
                transition(from, WorkerEvent::ShutdownSignal),
                Ok(S::Draining),
                "shutdown from {from:?}"
            );
        }
        assert_eq!(
            transition(S::Stopped, WorkerEvent::ShutdownSignal),
            Ok(S::Stopped),
            "stopped stays stopped"
        );
    }

    #[test]
    fn generation_increments_only_on_recovery_completion() {
        let s = slot_ready();
        let gen0 = s.identity();
        assert_eq!(gen0.generation, 0);
        s.apply(WorkerEvent::QuarantineFault).unwrap();
        s.apply(WorkerEvent::ReplacementBuildBegins).unwrap();
        assert_eq!(s.identity(), gen0, "build still fenced as predecessor");
        let (id, state) = s.apply(WorkerEvent::RecoveryOk).unwrap();
        assert_eq!(state, WorkerState::Ready);
        assert_eq!(id.generation, 1);
        // Stale owner from generation 0 is fenced out.
        let stale = InvocationOwner {
            identity: gen0,
            invocation_id: 7,
        };
        assert!(!s.is_current(stale));
        assert!(s.is_current(InvocationOwner {
            identity: id,
            invocation_id: 8
        }));
    }

    #[test]
    fn saturation_hysteresis_watermarks() {
        use WorkerState as S;
        // Enter at either bound.
        assert_eq!(
            saturation_event(S::Ready, 10, 10, 0, 100),
            Some(WorkerEvent::SaturationHighWatermark)
        );
        assert_eq!(
            saturation_event(S::Ready, 0, 10, 100, 100),
            Some(WorkerEvent::SaturationHighWatermark)
        );
        assert_eq!(saturation_event(S::Ready, 9, 10, 99, 100), None);
        // Leave only at/below 80% on BOTH dimensions.
        assert_eq!(
            saturation_event(S::Saturated, 8, 10, 80, 100),
            Some(WorkerEvent::SaturationLowWatermark)
        );
        assert_eq!(saturation_event(S::Saturated, 9, 10, 0, 100), None);
        assert_eq!(saturation_event(S::Saturated, 0, 10, 81, 100), None);
        // No saturation events outside Ready/Saturated.
        assert_eq!(saturation_event(S::Quarantined, 10, 10, 100, 100), None);
    }

    #[test]
    fn fleet_gates_health_load_separation() {
        use WorkerState as S;
        // All saturated: health-ready, admission closed (spec B1).
        let g = fleet_gates([S::Saturated, S::Saturated], false, false);
        assert!(g.fleet_ready && !g.admission_allowed);
        assert_eq!((g.healthy_workers, g.eligible_workers), (2, 0));
        // One quarantined + one ready: isolation, fleet stays up (D3).
        let g = fleet_gates([S::Quarantined, S::Ready], false, false);
        assert!(g.fleet_ready && g.admission_allowed);
        // Zero healthy: not ready.
        let g = fleet_gates([S::Quarantined, S::Recovering], false, false);
        assert!(!g.fleet_ready && !g.admission_allowed);
        // Drain / latch dominate healthy workers.
        assert!(!fleet_gates([S::Ready], true, false).fleet_ready);
        assert!(!fleet_gates([S::Ready], false, true).admission_allowed);
        // Empty fleet never ready.
        assert!(!fleet_gates([], false, false).fleet_ready);
    }

    #[test]
    fn terminal_cas_settles_exactly_once_and_is_immutable() {
        let cell = TerminalSettlement::new();
        assert_eq!(cell.outcome(), None);
        assert_eq!(
            cell.try_settle(TerminalOutcome::Success),
            Ok(TerminalOutcome::Success)
        );
        // Cancellation cannot overturn a linearized success (P1.7).
        assert_eq!(
            cell.try_settle(TerminalOutcome::Cancelled),
            Err(TerminalOutcome::Success)
        );
        assert_eq!(cell.outcome(), Some(TerminalOutcome::Success));
        assert!(cell.is_settled());
    }

    #[test]
    fn terminal_cas_race_has_exactly_one_winner() {
        // Deterministic outcome assertion under any interleaving:
        // exactly one Ok, all Err observe that same outcome.
        let cell = Arc::new(TerminalSettlement::new());
        let outcomes = [
            TerminalOutcome::Success,
            TerminalOutcome::Cancelled,
            TerminalOutcome::Failure,
            TerminalOutcome::WorkerUnavailable,
        ];
        let handles: Vec<_> = outcomes
            .into_iter()
            .map(|o| {
                let c = cell.clone();
                std::thread::spawn(move || c.try_settle(o))
            })
            .collect();
        let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        let winners: Vec<_> = results.iter().filter(|r| r.is_ok()).collect();
        assert_eq!(winners.len(), 1, "exactly one winner: {results:?}");
        let linearized = winners[0].unwrap();
        for r in &results {
            match r {
                Ok(o) => assert_eq!(*o, linearized),
                Err(o) => assert_eq!(*o, linearized, "losers observe the linearized outcome"),
            }
        }
        assert_eq!(cell.outcome(), Some(linearized));
    }

    #[test]
    fn saturation_low_watermark_is_overflow_safe() {
        use WorkerState as S;
        // u64::MAX * 4 / 5 would overflow; floor(0.8 * MAX) must not.
        let bound = u64::MAX;
        assert_eq!(
            saturation_event(S::Saturated, low_watermark(bound), bound, 0, 0),
            Some(WorkerEvent::SaturationLowWatermark)
        );
        assert_eq!(
            saturation_event(S::Saturated, low_watermark(bound) + 1, bound, 0, 0),
            None
        );
    }

    #[test]
    fn stale_generation_transition_is_rejected() {
        let s = slot_ready();
        let gen0 = s.identity();
        s.apply(WorkerEvent::QuarantineFault).unwrap();
        s.apply(WorkerEvent::ReplacementBuildBegins).unwrap();
        s.apply(WorkerEvent::RecoveryOk).unwrap();
        // Event bound to generation 0 cannot quarantine generation 1.
        assert!(s.apply_as(gen0, WorkerEvent::QuarantineFault).is_err());
        assert_eq!(s.state(), WorkerState::Ready);
        // Current generation can.
        let gen1 = s.identity();
        assert!(s.apply_as(gen1, WorkerEvent::QuarantineFault).is_ok());
        assert_eq!(s.state(), WorkerState::Quarantined);
    }
    #[test]
    fn admission_round_robins_over_eligible_only() {
        let c = AdmissionCoordinator::new(3, 100);
        c.quarantine(1);
        let owners: Vec<usize> = (0..4).map(|i| c.admit(i).unwrap().worker_index()).collect();
        assert_eq!(owners, vec![0, 2, 0, 2], "quarantined worker skipped");
        // Isolation: fleet ready + admission allowed with 1 quarantined.
        let g = c.gates();
        assert!(g.fleet_ready && g.admission_allowed);
        assert_eq!((g.healthy_workers, g.eligible_workers), (2, 2));
    }

    #[test]
    fn rejection_precedence_is_deterministic() {
        use AdmissionRejection as R;
        // Zero healthy -> no-eligible, even with bound exhausted.
        let c = AdmissionCoordinator::new(1, 0);
        c.quarantine(0);
        assert_eq!(c.admit(1).err(), Some(R::NoEligibleWorker));
        // Healthy saturated -> saturated (not physical-capacity).
        let c = AdmissionCoordinator::new(1, 0);
        c.apply_event(0, WorkerEvent::SaturationHighWatermark)
            .unwrap();
        assert_eq!(c.admit(1).err(), Some(R::Saturated));
        // Eligible but bound full -> physical-capacity.
        let c = AdmissionCoordinator::new(1, 0);
        assert_eq!(c.admit(1).err(), Some(R::PhysicalCapacity));
        // Draining beats physical-capacity; latch beats draining.
        c.begin_drain();
        assert_eq!(c.admit(2).err(), Some(R::Draining));
        c.latch_shared_integrity(IntegrityCauseScope::Unknown, "test latch");
        assert_eq!(c.admit(3).err(), Some(R::SharedIntegrity));
        assert_eq!(c.rejection_count(R::PhysicalCapacity), 1);
        assert_eq!(c.rejection_count(R::SharedIntegrity), 1);
        // Mixed quarantine + saturation reports saturated (P1.6).
        let c = AdmissionCoordinator::new(2, 100);
        c.quarantine(0);
        c.apply_event(1, WorkerEvent::SaturationHighWatermark)
            .unwrap();
        assert_eq!(c.admit(1).err(), Some(R::Saturated));
    }

    #[test]
    fn ledger_reserve_convert_release_exactly_once() {
        let c = AdmissionCoordinator::new(2, 2);
        let a = c.admit(1).unwrap();
        let b = c.admit(2).unwrap();
        assert_eq!(
            c.ledger(),
            LedgerSnapshot {
                live: 0,
                reserved: 2,
                awaiting_ack: 0,
                bound: 2
            }
        );
        assert_eq!(c.admit(3).err(), Some(AdmissionRejection::PhysicalCapacity));
        // Start converts, total unchanged, no double charge.
        assert_eq!(a.start(), Ok(()));
        assert_eq!(a.start(), Err(AdmissionRejection::WorkerIneligible));
        assert_eq!(
            c.ledger(),
            LedgerSnapshot {
                live: 1,
                reserved: 1,
                awaiting_ack: 0,
                bound: 2
            }
        );
        // Finish live releases live only; repeat is a no-op.
        a.finish();
        a.finish();
        assert_eq!(
            c.ledger(),
            LedgerSnapshot {
                live: 0,
                reserved: 1,
                awaiting_ack: 0,
                bound: 2
            }
        );
        // Drop of a never-started admission releases its reservation.
        drop(b);
        assert_eq!(
            c.ledger(),
            LedgerSnapshot {
                live: 0,
                reserved: 0,
                awaiting_ack: 0,
                bound: 2
            }
        );
    }

    #[test]
    fn last_ledger_unit_race_has_exactly_one_winner() {
        let c = Arc::new(AdmissionCoordinator::new(4, 1));
        let handles: Vec<_> = (0..8)
            .map(|i| {
                let c = c.clone();
                // Keep the Admission alive in the result: mapping to
                // worker_index would drop it, releasing the reservation
                // so the next thread could also win the last unit.
                std::thread::spawn(move || c.admit(i))
            })
            .collect();
        let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
        assert_eq!(
            results
                .iter()
                .filter(|r| matches!(r, Err(AdmissionRejection::PhysicalCapacity)))
                .count(),
            7
        );
        let snap = c.ledger();
        assert!(snap.committed() <= snap.bound, "no overshoot: {snap:?}");
        assert_eq!(snap.reserved, 1, "no leaked reservation");
    }

    #[test]
    fn quarantine_after_admission_does_not_move_owner() {
        let c = AdmissionCoordinator::new(2, 10);
        let a = c.admit(1).unwrap();
        assert_eq!(a.worker_index(), 0);
        c.quarantine(0);
        // Owned job keeps its generation; new admissions go to peer.
        assert_eq!(a.owner().identity.worker_index, 0);
        assert_eq!(c.admit(2).unwrap().worker_index(), 1);
        assert!(c.gates().fleet_ready, "one quarantined, fleet stays up");
    }

    #[test]
    fn start_revalidates_quarantine_unwinds_and_peer_takes_over() {
        // Bound 1: if the rejected reservation were not unwound,
        // the healthy peer could not be admitted at all.
        let c = AdmissionCoordinator::new(2, 1);
        let a = c.admit(1).unwrap();
        assert_eq!(a.worker_index(), 0);
        c.quarantine(0);
        assert_eq!(a.start(), Err(AdmissionRejection::WorkerIneligible));
        assert_eq!(
            c.ledger(),
            LedgerSnapshot {
                live: 0,
                reserved: 0,
                awaiting_ack: 0,
                bound: 1
            },
            "rejected start unwinds the reservation"
        );
        assert_eq!(c.rejection_count(AdmissionRejection::WorkerIneligible), 1);
        // Healthy peer takes the invocation.
        let b = c.admit(2).unwrap();
        assert_eq!(b.worker_index(), 1);
        assert_eq!(b.start(), Ok(()));
        b.acknowledge_terminal();
    }

    #[test]
    fn start_revalidates_generation_after_recovery() {
        let c = AdmissionCoordinator::new(1, 1);
        let a = c.admit(1).unwrap();
        // Worker quarantined and recovered under generation 1
        // while the reservation sat queued: Ready again, but not
        // the admitted generation.
        c.quarantine(0);
        c.apply_event(0, WorkerEvent::ReplacementBuildBegins)
            .unwrap();
        c.apply_event(0, WorkerEvent::RecoveryOk).unwrap();
        assert_eq!(c.worker_state(0), Some(WorkerState::Ready));
        assert_eq!(a.start(), Err(AdmissionRejection::WorkerIneligible));
        assert_eq!(c.ledger().committed(), 0, "stale reservation unwound");
        let b = c.admit(2).unwrap();
        assert_eq!(b.owner().identity.generation, 1);
        assert_eq!(b.start(), Ok(()));
        b.acknowledge_terminal();
    }

    #[test]
    fn live_unit_held_until_terminal_ack_across_drop_and_timeout() {
        // Drop path: caller future dropped while worker cleanup
        // is delayed; the unit must stay counted.
        let c = AdmissionCoordinator::new(2, 1);
        let a = c.admit(1).unwrap();
        let id_a = a.admission_id();
        assert_eq!(a.start(), Ok(()));
        drop(a);
        assert_eq!(
            c.ledger(),
            LedgerSnapshot {
                live: 1,
                reserved: 0,
                awaiting_ack: 1,
                bound: 1
            },
            "dropped live admission still holds its physical unit"
        );
        assert_eq!(
            c.admit(2).err(),
            Some(AdmissionRejection::PhysicalCapacity),
            "delayed cleanup cannot oversubscribe the bound"
        );
        // Worker terminal ack releases exactly once.
        assert!(c.acknowledge_terminal_admission(id_a));
        assert!(
            !c.acknowledge_terminal_admission(id_a),
            "duplicate ack no-op"
        );
        assert_eq!(c.ledger().committed(), 0);

        // Timeout path: explicit detach, then drop, then late ack.
        let b = c.admit(3).unwrap();
        let id_b = b.admission_id();
        assert_eq!(b.start(), Ok(()));
        b.detach_awaiting_terminal_ack();
        b.detach_awaiting_terminal_ack();
        assert_eq!(c.ledger().awaiting_ack, 1);
        drop(b);
        assert_eq!(c.ledger().live, 1, "still held after detach + drop");
        assert!(c.acknowledge_terminal_admission(id_b));
        assert_eq!(c.ledger().committed(), 0);
    }

    #[test]
    fn duplicate_owner_delayed_ack_exact_id_only() {
        // Caller invocation-id reuse on the same worker/generation
        // yields two admissions with the SAME InvocationOwner.
        // Their pending terminal acks must not collapse into one
        // registry entry: each held unit releases exactly once,
        // none leaks against the bound.
        let c = AdmissionCoordinator::new(1, 2);
        let a = c.admit(7).unwrap();
        let b = c.admit(7).unwrap();
        assert_eq!(a.owner(), b.owner(), "duplicate owner precondition");
        assert_ne!(a.admission_id(), b.admission_id(), "ids stay unique");
        let (id_a, id_b) = (a.admission_id(), b.admission_id());
        assert_eq!(a.start(), Ok(()));
        assert_eq!(b.start(), Ok(()));
        drop(a);
        drop(b);
        assert_eq!(
            c.ledger(),
            LedgerSnapshot {
                live: 2,
                reserved: 0,
                awaiting_ack: 2,
                bound: 2
            },
            "both duplicate-owner units held pending ack"
        );
        assert_eq!(c.admit(8).err(), Some(AdmissionRejection::PhysicalCapacity));
        // No owner-only ack exists (removed): exact admission
        // identity is the only ack path, so an ack can never
        // release an arbitrary same-owner unit.
        assert!(c.acknowledge_terminal_admission(id_a));
        assert_eq!(c.ledger().live, 1);
        assert_eq!(c.ledger().awaiting_ack, 1);
        // Delayed duplicate ack for the already-released id_a
        // arrives while id_b (same owner) is the sole pending
        // unit: non-mutating, id_b stays charged. (An owner-only
        // ack would have wrongly released id_b here.)
        assert!(
            !c.acknowledge_terminal_admission(id_a),
            "delayed ack for released admission is a no-op"
        );
        assert_eq!(
            c.ledger(),
            LedgerSnapshot {
                live: 1,
                reserved: 0,
                awaiting_ack: 1,
                bound: 2
            },
            "other same-owner admission stays charged"
        );
        assert!(c.acknowledge_terminal_admission(id_b));
        assert_eq!(c.ledger().committed(), 0);
        assert!(!c.acknowledge_terminal_admission(id_b), "exact ack once");
    }

    #[test]
    fn pending_ack_by_admission_id_names_exact_unit() {
        let c = AdmissionCoordinator::new(1, 2);
        let a = c.admit(7).unwrap();
        let b = c.admit(7).unwrap();
        let (id_a, id_b) = (a.admission_id(), b.admission_id());
        assert_eq!(a.start(), Ok(()));
        assert_eq!(b.start(), Ok(()));
        a.detach_awaiting_terminal_ack();
        b.detach_awaiting_terminal_ack();
        drop(a);
        drop(b);
        assert_eq!(c.ledger().awaiting_ack, 2);
        assert!(c.acknowledge_terminal_admission(id_a));
        assert!(!c.acknowledge_terminal_admission(id_a), "exact ack once");
        assert_eq!(c.ledger().live, 1, "the other unit still held");
        assert!(c.acknowledge_terminal_admission(id_b));
        assert_eq!(c.ledger().committed(), 0);
    }

    #[test]
    fn start_revalidates_draining_unwinds_reservation() {
        // Drain begins after admission, before dispatch: start
        // must reject typed Draining and unwind, never dispatch
        // new work into a draining fleet.
        let c = AdmissionCoordinator::new(2, 1);
        let a = c.admit(1).unwrap();
        c.begin_drain();
        assert_eq!(a.start(), Err(AdmissionRejection::Draining));
        assert_eq!(c.ledger().committed(), 0, "reservation unwound");
        assert_eq!(c.rejection_count(AdmissionRejection::Draining), 1);
        assert_eq!(c.admit(2).err(), Some(AdmissionRejection::Draining));
        assert!(!c.gates().fleet_ready, "draining fleet not ready");
    }

    #[test]
    fn start_with_gates_applies_quarantine_and_drain_atomically() {
        // Quarantine observed in the dispatch snapshot rejects
        // start in the same linearization step (no sync/start
        // window), reservation unwound, peer unaffected.
        let c = AdmissionCoordinator::new(2, 2);
        let gate = DrainGate::new();
        let a = c.admit(1).unwrap();
        assert_eq!(
            a.start_with_gates(&gate, &[Some(0), None]),
            Err(AdmissionRejection::WorkerIneligible)
        );
        assert_eq!(c.ledger().committed(), 0, "reservation unwound");
        assert_eq!(c.worker_state(0), Some(WorkerState::Quarantined));
        let b = c.admit(2).unwrap();
        assert_eq!(b.worker_index(), 1);
        assert_eq!(b.start_with_gates(&gate, &[Some(0), None]), Ok(()));
        b.acknowledge_terminal();
        // Drain in the snapshot latches and rejects typed.
        let d = c.admit(3).unwrap();
        gate.begin();
        assert_eq!(
            d.start_with_gates(&gate, &[None, None]),
            Err(AdmissionRejection::Draining)
        );
        assert_eq!(c.ledger().committed(), 0);
        assert_eq!(c.admit(4).err(), Some(AdmissionRejection::Draining));
    }

    #[test]
    fn start_vs_shutdown_drain_race_linearizes() {
        // Runtime interleaving: dispatch start races the
        // shutdown drain flip. Exactly two outcomes are legal:
        // start linearized first (Ok, unit live, drain waits on
        // in-flight work) or drain first (typed Draining,
        // reservation unwound, never dispatched). Never a
        // partial state: no live unit after a Draining reject,
        // no unwound reservation after an Ok.
        for _ in 0..64 {
            let c = Arc::new(AdmissionCoordinator::new(1, 1));
            let a = c.admit(1).unwrap();
            let barrier = Arc::new(std::sync::Barrier::new(2));
            let (c2, b2) = (c.clone(), barrier.clone());
            let drain = std::thread::spawn(move || {
                b2.wait();
                c2.begin_drain();
            });
            barrier.wait();
            let outcome = a.start();
            drain.join().unwrap();
            match outcome {
                Ok(()) => {
                    assert_eq!(c.ledger().live, 1, "in-flight unit held");
                    assert_eq!(c.ledger().reserved, 0);
                    a.acknowledge_terminal();
                    assert_eq!(c.ledger().committed(), 0);
                }
                Err(AdmissionRejection::Draining) => {
                    assert_eq!(c.ledger().committed(), 0, "never dispatched");
                    assert_eq!(c.rejection_count(AdmissionRejection::Draining), 1);
                }
                other => panic!("illegal race outcome: {other:?}"),
            }
            assert!(!c.gates().fleet_ready, "drain latched either way");
        }
    }
    #[test]
    fn stuck_handler_bounded_drain() {
        // Spec B3: drain 10s (default) -> interrupt 2s -> forced
        // logical settlement. Physical unit stays charged until
        // the worker ack; resources are never reclaimed early.
        assert_eq!(DrainConfig::default().drain_window_ms, 10_000);
        assert_eq!(DrainConfig::default().interrupt_budget_ms, 2_000);
        let c = AdmissionCoordinator::new(2, 10);
        let a = c.admit(1).unwrap();
        assert_eq!(a.start(), Ok(()));
        let snap = c.begin_drain_at(1_000);
        assert_eq!(snap.phase, DrainPhase::Draining);
        assert_eq!(snap.drain_deadline_ms, Some(11_000));
        assert_eq!(snap.logical_deadline_ms, Some(13_000));
        assert_eq!(snap.logical_pending, 1);
        assert_eq!(c.admit(2).err(), Some(AdmissionRejection::Draining));
        // Inside the window and inside the interrupt budget the
        // stuck handler is still logically pending.
        assert_eq!(c.poll_drain_at(10_999).phase, DrainPhase::Draining);
        let snap = c.poll_drain_at(11_000);
        assert_eq!(snap.phase, DrainPhase::InterruptArmed);
        assert_eq!(snap.stuck_generations, 1);
        assert_eq!(snap.logical_pending, 1);
        assert_eq!(c.poll_drain_at(12_999).logical_pending, 1);
        // Expiry forces exactly one logical terminal outcome.
        let snap = c.poll_drain_at(13_000);
        assert_eq!(snap.phase, DrainPhase::LogicalSettled);
        assert_eq!(snap.logical_pending, 0);
        assert_eq!((snap.completed, snap.aborted), (0, 1));
        assert_eq!(snap.physical_live, 1, "detached work still charged");
        assert_eq!(c.ledger().live, 1);
        let record = a.snapshot().unwrap();
        assert_eq!(record.terminal, Some(TerminalOutcome::Cancelled));
        assert!(record.drain_forced);
        // Late handler completion cannot overturn the forced
        // outcome, and its result is not delivered.
        assert_eq!(
            a.settle_terminal(TerminalOutcome::Success),
            Some(Err(TerminalOutcome::Cancelled))
        );
        assert_eq!(a.try_publish(), PublicationDecision::DrainAborted);
        assert_eq!(c.worker_state(0), Some(WorkerState::Stopped));
        // Only the worker terminal ack releases the physical unit.
        a.acknowledge_terminal();
        assert_eq!(c.ledger().live, 0);
        assert_eq!(a.snapshot(), None, "acked + final delivery cleans up");
    }

    #[test]
    fn dispatch_after_force_settlement_never_enqueues() {
        // Astra P2: admission started, then the pipeline waits on
        // a contended engine lock past the force boundary; the
        // driver cannot claim cancel under that lock, and logical
        // force-settlement commits Cancelled. When the lock frees,
        // dispatch must still refuse — terminal work never
        // executes after the force boundary.
        let c = AdmissionCoordinator::with_drain_config(1, 10, DrainConfig::new(1, 1));
        let a = c.admit(1).unwrap();
        assert_eq!(a.start(), Ok(()));
        // Drain began 10ms ago with a 2ms total budget; nobody
        // polls, so expiry is first observed by dispatch itself.
        // (Sleep first so the plan instant is after the
        // coordinator epoch, as in production.)
        std::thread::sleep(std::time::Duration::from_millis(50));
        c.begin_drain_at_instant(std::time::Instant::now() - std::time::Duration::from_millis(10));
        let mut enqueued = false;
        assert_eq!(
            a.dispatch_if_live(|_| enqueued = true),
            DispatchOutcome::RefusedNotLive,
            "force-settled admission must not dispatch"
        );
        assert!(!enqueued, "enqueue closure must not run");
        let record = a.snapshot().unwrap();
        assert_eq!(record.terminal, Some(TerminalOutcome::Cancelled));
        assert!(record.drain_forced);
        assert_eq!(c.drain_snapshot().logical_pending, 0);

        // Live admission dispatches exactly through the closure.
        let c2 = AdmissionCoordinator::new(1, 10);
        let a2 = c2.admit(2).unwrap();
        assert_eq!(a2.start(), Ok(()));
        let mut enqueued2 = false;
        assert_eq!(
            a2.dispatch_if_live(|_| enqueued2 = true),
            DispatchOutcome::Dispatched
        );
        assert!(enqueued2);
    }

    #[test]
    fn reopen_cannot_linearize_before_latch_sweep_completes() {
        // Astra P2: latch mutation -> sweep (interrupt arm +
        // cancel enqueue) deferred past lock release raced a
        // valid reopen + fresh dispatch: the fresh clear
        // advanced the worker watermark (refusing the delayed
        // arm) and fresh work enqueued ahead of the latch
        // cancel, leaving a tainted async continuation free to
        // enter a synchronous loop nothing could reach. The
        // sweep now runs under the coordinator lock, so reopen
        // cannot linearize until arm + cancel enqueue complete.
        // Deterministic interleaving: hold the sweep open on a
        // barrier after the latch mutation, attempt revalidation
        // with valid proof, and prove it cannot complete (and
        // fresh work cannot bind) until the sweep is released.
        let c = Arc::new(AdmissionCoordinator::new(1, 10));
        let old = c.admit(1).unwrap();
        assert_eq!(old.start(), Ok(()));
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let latch_thread = {
            let c = Arc::clone(&c);
            std::thread::spawn(move || {
                c.latch_shared_integrity_with_sweep(
                    IntegrityCauseScope::SharedRegistry,
                    "registry",
                    |snapshot, in_flight| {
                        entered_tx
                            .send((snapshot.clone(), in_flight.to_vec()))
                            .expect("report sweep entry");
                        release_rx.recv().expect("sweep released");
                    },
                )
            })
        };
        let (snapshot, in_flight) = entered_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("sweep entered");
        assert_eq!(
            in_flight,
            vec![InvocationOwner {
                identity: WorkerIdentity {
                    worker_index: 0,
                    generation: 0,
                },
                invocation_id: 1,
            }],
            "sweep fenced to tainted work, generation-keyed"
        );
        let (reopen_tx, reopen_rx) = std::sync::mpsc::channel();
        let reopen_thread = {
            let c = Arc::clone(&c);
            let proof = RevalidationProof::SharedRegistry {
                latch_epoch: snapshot.epoch,
                coordinator_id: snapshot.coordinator_id,
                generation_set: snapshot.generation_set(),
                registry_rebuilt_checksum_verified: true,
                cross_worker_consistency_verified: true,
                generations_replaced_self_checked: true,
            };
            std::thread::spawn(move || {
                let _ = reopen_tx.send(c.revalidate_shared_integrity(proof, true));
            })
        };
        assert_eq!(
            reopen_rx.recv_timeout(std::time::Duration::from_millis(500)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout),
            "valid reopen must not linearize before the sweep completes"
        );
        release_tx.send(()).expect("release sweep");
        let latch = latch_thread.join().expect("latch thread");
        assert_eq!(latch.epoch, snapshot.epoch);
        let outcome = reopen_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("reopen completes after sweep")
            .expect("valid proof reopens");
        reopen_thread.join().expect("reopen thread");
        assert!(matches!(outcome, RevalidationOutcome::Reopened { .. }));
        // After the serialized sweep + reopen, the tainted
        // admission still never dispatches and fresh work does.
        let mut enqueued_old = false;
        assert_eq!(
            old.dispatch_if_live(|_| enqueued_old = true),
            DispatchOutcome::RefusedSharedIntegrity
        );
        assert!(!enqueued_old);
        old.abandon_delivery();
        old.acknowledge_terminal();
        let fresh = c.admit(2).unwrap();
        assert_eq!(fresh.start(), Ok(()));
        let mut enqueued_fresh = false;
        assert_eq!(
            fresh.dispatch_if_live(|_| enqueued_fresh = true),
            DispatchOutcome::Dispatched
        );
        assert!(enqueued_fresh);
        fresh.settle_terminal(TerminalOutcome::Success);
        assert_eq!(fresh.try_publish(), PublicationDecision::Delivered);
        fresh.acknowledge_terminal();
        assert_eq!(c.ledger().live, 0);
    }

    #[test]
    fn dispatch_after_integrity_latch_never_enqueues() {
        // Astra P2 (spec B5): start -> latch -> dispatch. The
        // latch settles queued work and suppresses unpublished
        // results, but a started-not-dispatched admission is in
        // neither set; dispatch must refuse and settle it typed
        // SharedIntegrityFailure instead of executing the
        // handler on an untrusted fleet.
        let c = AdmissionCoordinator::new(1, 10);
        let a = c.admit(1).unwrap();
        assert_eq!(a.start(), Ok(()));
        c.latch_shared_integrity(IntegrityCauseScope::Unknown, "test latch");
        let mut enqueued = false;
        assert_eq!(
            a.dispatch_if_live(|_| enqueued = true),
            DispatchOutcome::RefusedSharedIntegrity,
            "latched fleet must not dispatch started work"
        );
        assert!(!enqueued, "enqueue closure must not run");
        let record = a.snapshot().unwrap();
        assert_eq!(
            record.terminal,
            Some(TerminalOutcome::SharedIntegrityFailure)
        );
        assert_eq!(record.delivery, DeliveryState::SuppressedUntrusted);
        // Gate-refusal settlement observes the committed
        // outcome; the physical unit releases exactly once.
        assert_eq!(
            a.settle_terminal_aborted(TerminalOutcome::Cancelled),
            Some(Err(TerminalOutcome::SharedIntegrityFailure))
        );
        a.abandon_delivery();
        a.acknowledge_terminal();
        assert_eq!(c.ledger().live, 0);
        assert_eq!(a.snapshot(), None, "acked + final delivery cleans up");
    }

    #[test]
    fn dispatch_after_latch_reopen_still_refuses_original_admission() {
        // Dot P2: start -> clearable latch -> valid reopen ->
        // first dispatch of the ORIGINAL admission. The latch
        // is no longer set, so a fence on current latch state
        // alone would run the handler; only result suppression
        // would remain, which does not prevent side effects.
        // The durable SuppressedUntrusted disposition stamped
        // at latch time must refuse dispatch forever, while a
        // fresh admission bound after reopen dispatches.
        let c = AdmissionCoordinator::new(1, 10);
        let a = c.admit(1).unwrap();
        assert_eq!(a.start(), Ok(()));
        let latch =
            c.latch_shared_integrity_at(IntegrityCauseScope::SharedRegistry, "registry", 10);
        let record = a.snapshot().unwrap();
        assert_eq!(record.terminal, None, "started work not settled by latch");
        assert_eq!(record.delivery, DeliveryState::SuppressedUntrusted);
        let outcome = c
            .revalidate_shared_integrity_at(
                RevalidationProof::SharedRegistry {
                    latch_epoch: latch.epoch,
                    coordinator_id: latch.coordinator_id,
                    generation_set: latch.generation_set(),
                    registry_rebuilt_checksum_verified: true,
                    cross_worker_consistency_verified: true,
                    generations_replaced_self_checked: true,
                },
                true,
                60,
            )
            .unwrap();
        assert_eq!(
            outcome,
            RevalidationOutcome::Reopened {
                latch_duration_ms: 50,
                admission_still_draining: false
            }
        );
        assert!(!c.is_shared_integrity_latched(), "reopen is real");
        let mut enqueued = false;
        assert_eq!(
            a.dispatch_if_live(|_| enqueued = true),
            DispatchOutcome::RefusedSharedIntegrity,
            "pre-latch admission must not dispatch after reopen"
        );
        assert!(!enqueued, "enqueue closure must not run");
        let record = a.snapshot().unwrap();
        assert_eq!(
            record.terminal,
            Some(TerminalOutcome::SharedIntegrityFailure)
        );
        assert_eq!(record.delivery, DeliveryState::SuppressedUntrusted);
        assert_eq!(
            a.settle_terminal_aborted(TerminalOutcome::Cancelled),
            Some(Err(TerminalOutcome::SharedIntegrityFailure))
        );
        a.abandon_delivery();
        a.acknowledge_terminal();
        assert_eq!(c.ledger().live, 0, "capacity recovered exactly once");
        assert_eq!(a.snapshot(), None, "acked + final delivery cleans up");

        // Fresh admission after reopen is unaffected.
        let b = c.admit(2).unwrap();
        assert_eq!(b.start(), Ok(()));
        let mut enqueued_b = false;
        assert_eq!(
            b.dispatch_if_live(|_| enqueued_b = true),
            DispatchOutcome::Dispatched,
            "fresh post-reopen admission dispatches"
        );
        assert!(enqueued_b);
        assert_eq!(
            b.settle_terminal(TerminalOutcome::Success),
            Some(Ok(TerminalOutcome::Success))
        );
        assert_eq!(b.try_publish(), PublicationDecision::Delivered);
        b.acknowledge_terminal();
        assert_eq!(c.ledger().live, 0);
    }

    #[test]
    fn dispatch_after_abandon_latch_reopen_still_refuses() {
        // Astra P2: start -> abandon_delivery -> latch -> reopen
        // -> first dispatch. Abandonment finalizes delivery as
        // `Abandoned` BEFORE the latch, so the latch never stamps
        // `SuppressedUntrusted` on this record; a fence on that
        // state alone (plus the now-cleared latch) let the
        // handler execute after reopen. Only `Unpublished` may
        // dispatch, and the latch's durable taint makes the
        // refusal typed shared-integrity.
        let c = AdmissionCoordinator::new(1, 10);
        let a = c.admit(1).unwrap();
        assert_eq!(a.start(), Ok(()));
        a.abandon_delivery();
        assert_eq!(a.snapshot().unwrap().delivery, DeliveryState::Abandoned);
        let latch =
            c.latch_shared_integrity_at(IntegrityCauseScope::SharedRegistry, "registry", 10);
        assert_eq!(
            a.snapshot().unwrap().delivery,
            DeliveryState::Abandoned,
            "latch does not rewrite abandonment"
        );
        let outcome = c
            .revalidate_shared_integrity_at(
                RevalidationProof::SharedRegistry {
                    latch_epoch: latch.epoch,
                    coordinator_id: latch.coordinator_id,
                    generation_set: latch.generation_set(),
                    registry_rebuilt_checksum_verified: true,
                    cross_worker_consistency_verified: true,
                    generations_replaced_self_checked: true,
                },
                true,
                60,
            )
            .unwrap();
        assert!(matches!(outcome, RevalidationOutcome::Reopened { .. }));
        assert!(!c.is_shared_integrity_latched(), "reopen is real");
        let mut enqueued = false;
        assert_eq!(
            a.dispatch_if_live(|_| enqueued = true),
            DispatchOutcome::RefusedSharedIntegrity,
            "abandoned pre-latch admission must not dispatch after reopen"
        );
        assert!(!enqueued, "enqueue closure must not run");
        let record = a.snapshot().unwrap();
        assert_eq!(
            record.terminal,
            Some(TerminalOutcome::SharedIntegrityFailure)
        );
        a.acknowledge_terminal();
        assert_eq!(c.ledger().live, 0, "capacity recovered exactly once");
        assert_eq!(a.snapshot(), None, "acked + final delivery cleans up");

        // Abandoned without any latch also never dispatches
        // (caller gone), refused as not-live.
        let b = c.admit(2).unwrap();
        assert_eq!(b.start(), Ok(()));
        b.abandon_delivery();
        let mut enqueued_b = false;
        assert_eq!(
            b.dispatch_if_live(|_| enqueued_b = true),
            DispatchOutcome::RefusedNotLive
        );
        assert!(!enqueued_b);
    }

    #[test]
    fn latch_interrupted_during_drain_counts_aborted_not_completed() {
        // Astra P2: drain begins, then a shared-integrity latch
        // interrupts/cancels the in-flight handler INSIDE the
        // drain window, before the drain interrupt boundary.
        // Its settlement through the normal outcome path is
        // suppressed work, not a drain completion: completed=0,
        // aborted=1. Work that settled BEFORE the latch keeps
        // its completed count (taint stamps only unsettled).
        let c = AdmissionCoordinator::new(1, 10);
        let a = c.admit(1).unwrap();
        assert_eq!(a.start(), Ok(()));
        c.begin_drain_at(0);
        c.latch_shared_integrity_at(IntegrityCauseScope::SharedRegistry, "registry", 10);
        assert_eq!(
            a.settle_terminal(TerminalOutcome::Success),
            Some(Ok(TerminalOutcome::Success)),
            "committed outcome unchanged by suppression"
        );
        assert_eq!(a.try_publish(), PublicationDecision::SuppressedUntrusted);
        a.acknowledge_terminal();
        let snap = c.poll_drain_at(10_000);
        assert_eq!(
            (snap.completed, snap.aborted),
            (0, 1),
            "latch-interrupted work is aborted, never completed"
        );

        let c = AdmissionCoordinator::new(1, 10);
        let a = c.admit(1).unwrap();
        assert_eq!(a.start(), Ok(()));
        c.begin_drain_at(0);
        assert_eq!(
            a.settle_terminal(TerminalOutcome::Success),
            Some(Ok(TerminalOutcome::Success))
        );
        c.latch_shared_integrity_at(IntegrityCauseScope::SharedRegistry, "registry", 10);
        assert_eq!(a.try_publish(), PublicationDecision::SuppressedUntrusted);
        a.acknowledge_terminal();
        let snap = c.poll_drain_at(10_000);
        assert_eq!(
            (snap.completed, snap.aborted),
            (1, 0),
            "settled before the latch stays completed"
        );
    }

    #[test]
    fn refusal_classifier_mirrors_committed_outcome_both_branches() {
        // Astra P2: force-`Cancelled` + latch is the same state
        // on both refusal branches, in either linearization
        // order — classification must not depend on who claimed
        // cancel first. Committed outcome is mirrored:
        // `Cancelled` refuses not-live/draining on both
        // branches; committed `SharedIntegrityFailure` refuses
        // shared-integrity on both.
        // Latch first, then drain force-settlement.
        let c = AdmissionCoordinator::new(1, 10);
        let a = c.admit(1).unwrap();
        assert_eq!(a.start(), Ok(()));
        c.latch_shared_integrity_at(IntegrityCauseScope::SharedRegistry, "registry", 10);
        c.begin_drain_at(0);
        let snap = c.poll_drain_at(12_000);
        assert_eq!((snap.completed, snap.aborted), (0, 1));
        assert_eq!(
            a.snapshot().unwrap().terminal,
            Some(TerminalOutcome::Cancelled)
        );
        let mut enqueued = false;
        assert_eq!(
            a.dispatch_if_live(|_| enqueued = true),
            DispatchOutcome::RefusedNotLive,
            "force-Cancelled mirrors draining on the dispatch branch"
        );
        assert!(!enqueued);
        assert_eq!(
            a.refuse_dispatch_after_claim(),
            DispatchOutcome::RefusedNotLive,
            "force-Cancelled mirrors draining on the prior-claim branch"
        );
        a.acknowledge_terminal();

        // Drain force-settlement first, then latch.
        let c = AdmissionCoordinator::new(1, 10);
        let a = c.admit(1).unwrap();
        assert_eq!(a.start(), Ok(()));
        c.begin_drain_at(0);
        let snap = c.poll_drain_at(12_000);
        assert_eq!((snap.completed, snap.aborted), (0, 1));
        c.latch_shared_integrity_at(IntegrityCauseScope::SharedRegistry, "registry", 12_001);
        assert_eq!(
            a.snapshot().unwrap().terminal,
            Some(TerminalOutcome::Cancelled),
            "latch does not rewrite the committed outcome"
        );
        let mut enqueued = false;
        assert_eq!(
            a.dispatch_if_live(|_| enqueued = true),
            DispatchOutcome::RefusedNotLive
        );
        assert!(!enqueued);
        assert_eq!(
            a.refuse_dispatch_after_claim(),
            DispatchOutcome::RefusedNotLive,
            "same state, same classification, either order"
        );
        a.acknowledge_terminal();

        // Committed SharedIntegrityFailure mirrors on both
        // branches, whichever branch settles it first.
        let c = AdmissionCoordinator::new(1, 10);
        let a = c.admit(1).unwrap();
        assert_eq!(a.start(), Ok(()));
        c.latch_shared_integrity(IntegrityCauseScope::Unknown, "test latch");
        assert_eq!(
            a.dispatch_if_live(|_| {}),
            DispatchOutcome::RefusedSharedIntegrity
        );
        assert_eq!(
            a.refuse_dispatch_after_claim(),
            DispatchOutcome::RefusedSharedIntegrity,
            "committed SharedIntegrityFailure mirrors on prior-claim branch"
        );
        a.acknowledge_terminal();

        let c = AdmissionCoordinator::new(1, 10);
        let a = c.admit(1).unwrap();
        assert_eq!(a.start(), Ok(()));
        c.latch_shared_integrity(IntegrityCauseScope::Unknown, "test latch");
        assert_eq!(
            a.refuse_dispatch_after_claim(),
            DispatchOutcome::RefusedSharedIntegrity
        );
        assert_eq!(
            a.dispatch_if_live(|_| {}),
            DispatchOutcome::RefusedSharedIntegrity,
            "committed SharedIntegrityFailure mirrors on dispatch branch"
        );
        a.acknowledge_terminal();
    }

    #[test]
    fn latch_after_logical_deadline_does_not_rewrite_force_settlement() {
        // Astra P2: admit -> begin_drain_at(0) -> latch at
        // 12_001 with NO intervening poll. The logical deadline
        // (12_000) already fell due, so queued work must settle
        // forced `Cancelled` with drain_forced set — the latch
        // must not claim it as `SharedIntegrityFailure` and
        // leave drain_forced=false for a later poll to never fix.
        let c = AdmissionCoordinator::new(1, 10);
        let a = c.admit(1).unwrap();
        let snap = c.begin_drain_at(0);
        assert_eq!(snap.logical_deadline_ms, Some(12_000));
        let latch = c.latch_shared_integrity_at(IntegrityCauseScope::Unknown, "late latch", 12_001);
        let record = a.snapshot().unwrap();
        assert_eq!(record.terminal, Some(TerminalOutcome::Cancelled));
        assert!(record.drain_forced, "force-settled at the boundary");
        assert_eq!(latch.queued_settled, 0, "latch settled nothing itself");
        let snap = c.drain_snapshot();
        assert_eq!(snap.phase, DrainPhase::LogicalSettled);
        assert_eq!(snap.logical_pending, 0);
        assert_eq!((snap.completed, snap.aborted), (0, 1));
        // A later poll cannot rewrite the committed outcome.
        assert_eq!(c.poll_drain_at(20_000).aborted, 1);
        assert_eq!(
            a.snapshot().unwrap().terminal,
            Some(TerminalOutcome::Cancelled)
        );
    }

    #[test]
    fn sampled_draining_signal_refuses_without_starting_drain_clock() {
        // The signal thread publishes the host force deadline
        // before taking the coordinator mutex; a racing
        // admit/start sampling `draining=true` in that window
        // must refuse WITHOUT anchoring drain deadlines at its
        // own instant. Only begin_drain_plan starts the clock.
        let c = AdmissionCoordinator::new(1, 10);
        let gate = DrainGate::new();
        gate.begin();
        let a = c.admit(1).unwrap();
        let _b = c.admit(2).unwrap();
        assert_eq!(
            a.start_with_gates(&gate, &[None]),
            Err(AdmissionRejection::Draining)
        );
        assert_eq!(c.admit(3).err(), Some(AdmissionRejection::Draining));
        assert!(!c.gates().fleet_ready);
        let snap = c.drain_snapshot();
        assert_eq!(snap.phase, DrainPhase::Serving, "no drain clock yet");
        assert_eq!(snap.drain_deadline_ms, None);
        assert_eq!(snap.logical_deadline_ms, None);
        // The trusted plan then anchors deadlines at ITS start.
        let snap = c.begin_drain_at(5_000);
        assert_eq!(snap.phase, DrainPhase::Draining);
        assert_eq!(snap.drain_deadline_ms, Some(15_000));
        assert_eq!(snap.logical_deadline_ms, Some(17_000));
    }

    #[test]
    fn stale_false_sample_rechecks_live_gate_under_lock() {
        // Dot P2 interleaving: request samples gate=false, the
        // signal thread flips the gate (begin_drain_plan still
        // waiting on the coordinator mutex — not yet applied),
        // then admit/start acquire the lock. The live re-read
        // under the lock must refuse both; the stale sampled
        // false must not admit/start past the cutoff.
        let c = AdmissionCoordinator::new(1, 10);
        let gate = DrainGate::new();
        let a = c.admit(1).unwrap();
        let sampled = gate.is_draining();
        assert!(!sampled, "stale false sampled before flip");
        gate.begin();
        // begin_drain_plan deliberately NOT called: coordinator
        // has no drain record and nobody applied drain_signalled.
        assert_eq!(c.drain_snapshot().phase, DrainPhase::Serving);
        assert_eq!(
            a.start_with_gates(&gate, &[None]),
            Err(AdmissionRejection::Draining)
        );
        assert_eq!(
            c.admit_with_gates(2, &gate, &[None]).err(),
            Some(AdmissionRejection::Draining)
        );
        assert_eq!(c.ledger().committed(), 0, "reservation unwound");
        // Still no drain clock anchored by the refusals.
        assert_eq!(c.drain_snapshot().logical_deadline_ms, None);
    }

    #[test]
    fn latch_delayed_evidence_conversion_samples_after_deadline() {
        // Dot P2 production path: evidence conversion crosses
        // the force deadline. The clock must be sampled after
        // conversion under the lock, so queued work settles
        // forced Cancelled, not SharedIntegrityFailure under a
        // pre-conversion timestamp.
        struct SlowEvidence;
        impl From<SlowEvidence> for String {
            fn from(_: SlowEvidence) -> String {
                std::thread::sleep(std::time::Duration::from_millis(90));
                "slow evidence".to_string()
            }
        }
        let c = AdmissionCoordinator::with_drain_config(1, 10, DrainConfig::new(30, 20));
        let a = c.admit(1).unwrap();
        c.begin_drain();
        let latch = c.latch_shared_integrity(IntegrityCauseScope::Unknown, SlowEvidence);
        let record = a.snapshot().unwrap();
        assert_eq!(record.terminal, Some(TerminalOutcome::Cancelled));
        assert!(record.drain_forced);
        assert_eq!(latch.queued_settled, 0);
    }

    #[test]
    fn late_latch_before_begin_drain_sees_published_plan() {
        // Dot P2 ordering: plan published to the fence, then
        // coordinator contention carries past the force
        // deadline and the LATCH wins the mutex before either
        // begin_drain_plan caller. The latch must install the
        // drain from the published plan and force-settle queued
        // work Cancelled — not settle it
        // SharedIntegrityFailure as if no drain existed, which
        // a later begin_drain_plan could never rewrite.
        let config = DrainConfig::new(30, 20);
        let c = AdmissionCoordinator::with_drain_config(1, 10, config);
        let a = c.admit(1).unwrap();
        let plan = ShutdownPlan::start_now(config);
        assert!(c.publish_shutdown_plan(plan));
        assert!(!c.publish_shutdown_plan(plan), "first publication wins");
        // Contention window: nobody calls begin_drain_plan and
        // nobody polls while the force deadline passes.
        std::thread::sleep(std::time::Duration::from_millis(90));
        let latch = c.latch_shared_integrity(IntegrityCauseScope::Unknown, "late latch");
        let record = a.snapshot().unwrap();
        assert_eq!(record.terminal, Some(TerminalOutcome::Cancelled));
        assert!(record.drain_forced, "force-settled at plan deadline");
        assert_eq!(latch.queued_settled, 0, "latch settled nothing itself");
        let snap = c.drain_snapshot();
        assert_eq!(snap.phase, DrainPhase::LogicalSettled);
        assert_eq!((snap.completed, snap.aborted), (0, 1));
        // The begin_drain_plan caller arriving afterwards is
        // idempotent and cannot rewrite the outcome.
        let snap = c.begin_drain_plan(plan);
        assert_eq!(snap.phase, DrainPhase::LogicalSettled);
        assert_eq!(
            a.snapshot().unwrap().terminal,
            Some(TerminalOutcome::Cancelled)
        );
        // Admission refuses from the installed drain.
        assert_eq!(c.admit(2).err(), Some(AdmissionRejection::SharedIntegrity));
    }

    #[test]
    fn late_terminal_writers_observe_forced_settlement() {
        // Dot P2 ordering, every external terminal-entry path:
        // plan fenced, force deadline passes with NO drain
        // record installed and no poll, then Drop / start
        // refusal / detach / ack wins the mutex. Each must
        // observe the forced settlement (drain_forced, aborted
        // counted exactly once, logical_pending decremented
        // exactly once) — never settle directly with
        // pending_at_drain still false and undercount aborted.
        fn fenced_past_force() -> (AdmissionCoordinator, DrainConfig) {
            let config = DrainConfig::new(30, 20);
            let c = AdmissionCoordinator::with_drain_config(1, 10, config);
            (c, config)
        }
        fn publish_and_expire(c: &AdmissionCoordinator, config: DrainConfig) {
            assert!(c.publish_shutdown_plan(ShutdownPlan::start_now(config)));
            std::thread::sleep(std::time::Duration::from_millis(90));
        }
        fn assert_forced_counts(c: &AdmissionCoordinator) {
            let snap = c.drain_snapshot();
            assert_eq!(snap.phase, DrainPhase::LogicalSettled);
            // aborted=1 is only counted for work pending at
            // drain install, so it proves the preflight
            // force-settled this record at the deadline
            // rather than the late writer settling it
            // uncounted.
            assert_eq!((snap.completed, snap.aborted), (0, 1));
            assert_eq!(snap.logical_pending, 0);
            // A later poll/ack cannot double-count or
            // double-decrement.
            let snap = c.poll_drain();
            assert_eq!((snap.completed, snap.aborted), (0, 1));
            assert_eq!(snap.logical_pending, 0);
        }
        // Record legitimately retained (physical ack or
        // delivery still outstanding): the internal force
        // flag is directly observable.
        fn assert_forced(c: &AdmissionCoordinator, admission_id: u64) {
            let record = c.invocation_snapshot(admission_id).unwrap();
            assert_eq!(record.terminal, Some(TerminalOutcome::Cancelled));
            assert!(record.drain_forced, "force-settled at plan deadline");
            assert_forced_counts(c);
        }
        // Retired record: the late writer physically acked,
        // committed the terminal outcome, and abandoned
        // delivery, so cleanup removes the record. Absence
        // plus the forced counts and restored capacity is
        // the proof; unwrapping would panic on correct
        // behavior.
        fn assert_forced_retired(c: &AdmissionCoordinator, admission_id: u64) {
            assert!(
                c.invocation_snapshot(admission_id).is_none(),
                "retired record must be cleaned up"
            );
            assert_forced_counts(c);
            let ledger = c.ledger();
            assert_eq!((ledger.live, ledger.reserved), (0, 0));
        }

        // Late Drop (live work).
        {
            let (c, config) = fenced_past_force();
            let a = c.admit(1).unwrap();
            assert_eq!(a.start(), Ok(()));
            let id = a.admission_id();
            publish_and_expire(&c, config);
            drop(a);
            assert_forced(&c, id);
            // Physical unit still charged until worker ack;
            // the ack releases it exactly once.
            assert_eq!(c.ledger().live, 1);
            assert!(c.acknowledge_terminal_admission(id));
            assert_eq!(c.ledger().live, 0);
            assert!(!c.acknowledge_terminal_admission(id));
            assert_eq!(c.drain_snapshot().aborted, 1);
        }
        // Late start refusal (queued work).
        {
            let (c, config) = fenced_past_force();
            let a = c.admit(1).unwrap();
            let id = a.admission_id();
            publish_and_expire(&c, config);
            assert_eq!(a.start(), Err(AdmissionRejection::Draining));
            assert_forced_retired(&c, id);
            assert_eq!(c.ledger().reserved, 0);
        }
        // Late detach (never-started reservation).
        {
            let (c, config) = fenced_past_force();
            let a = c.admit(1).unwrap();
            let id = a.admission_id();
            publish_and_expire(&c, config);
            a.detach_awaiting_terminal_ack();
            assert_forced_retired(&c, id);
            assert_eq!(c.ledger().reserved, 0);
        }
        // Late Admission ack (never started).
        {
            let (c, config) = fenced_past_force();
            let a = c.admit(1).unwrap();
            let id = a.admission_id();
            publish_and_expire(&c, config);
            a.acknowledge_terminal();
            assert_forced_retired(&c, id);
            assert_eq!(c.ledger().reserved, 0);
        }
        // Late coordinator ack (caller abandoned, awaiting ack).
        {
            let (c, config) = fenced_past_force();
            let a = c.admit(1).unwrap();
            assert_eq!(a.start(), Ok(()));
            let id = a.admission_id();
            a.detach_awaiting_terminal_ack();
            publish_and_expire(&c, config);
            assert!(c.acknowledge_terminal_admission(id));
            assert_forced(&c, id);
            assert_eq!(c.ledger().live, 0);
        }
        // Late Admission ack (live, caller present).
        {
            let (c, config) = fenced_past_force();
            let a = c.admit(1).unwrap();
            assert_eq!(a.start(), Ok(()));
            let id = a.admission_id();
            publish_and_expire(&c, config);
            a.acknowledge_terminal();
            assert_forced(&c, id);
            assert_eq!(c.ledger().live, 0);
        }
    }

    #[test]
    fn begin_drain_plan_anchors_at_fence_winner_not_loser() {
        // Dot P3: first publication wins; a second
        // begin_drain_plan with a later plan must anchor the
        // drain record at the winner's start, not its own.
        let config = DrainConfig::new(30, 20);
        let c = AdmissionCoordinator::with_drain_config(1, 10, config);
        let a = c.admit(1).unwrap();
        assert_eq!(a.start(), Ok(()));
        let winner = ShutdownPlan::start_now(config);
        assert!(c.publish_shutdown_plan(winner));
        std::thread::sleep(std::time::Duration::from_millis(90));
        // Loser plan starts now; anchoring at it would leave
        // the work pending for another full drain window.
        let loser = ShutdownPlan::start_now(config);
        c.begin_drain_plan(loser);
        let snap = c.poll_drain();
        assert_eq!(snap.phase, DrainPhase::LogicalSettled);
        assert_eq!((snap.completed, snap.aborted), (0, 1));
        assert!(a.snapshot().unwrap().drain_forced);
    }

    #[test]
    fn drain_completed_work_not_counted_aborted() {
        // Configurable window; work completing inside it is
        // completed, never aborted, even when polled late.
        let c = AdmissionCoordinator::with_drain_config(1, 10, DrainConfig::new(100, 50));
        let a = c.admit(1).unwrap();
        assert_eq!(a.start(), Ok(()));
        let snap = c.begin_drain_at(0);
        assert_eq!(snap.drain_deadline_ms, Some(100));
        assert_eq!(snap.logical_deadline_ms, Some(150));
        assert_eq!(
            a.settle_terminal(TerminalOutcome::Success),
            Some(Ok(TerminalOutcome::Success))
        );
        assert_eq!(a.try_publish(), PublicationDecision::Delivered);
        a.acknowledge_terminal();
        let snap = c.poll_drain_at(10_000);
        assert_eq!(snap.phase, DrainPhase::LogicalSettled);
        assert_eq!((snap.completed, snap.aborted), (1, 0));
        assert_eq!(snap.logical_pending, 0);
    }

    #[test]
    fn drain_quarantine_precedence() {
        // Shutdown > quarantine: quarantine during drain neither
        // extends the deadline nor reopens admission; recovery
        // during drain is abandoned.
        let c = AdmissionCoordinator::new(2, 10);
        let a = c.admit(1).unwrap();
        assert_eq!(a.start(), Ok(()));
        let snap = c.begin_drain_at(0);
        assert_eq!(snap.drain_deadline_ms, Some(10_000));
        assert_eq!(c.quarantine(0), Some(WorkerState::Draining));
        assert_eq!(c.quarantine(1), Some(WorkerState::Draining));
        assert!(c.apply_event(1, WorkerEvent::RecoveryOk).is_err());
        // Repeated shutdown signal does not extend the deadline.
        let snap = c.begin_drain_at(5_000);
        assert_eq!(snap.drain_deadline_ms, Some(10_000));
        assert_eq!(snap.logical_deadline_ms, Some(12_000));
        assert_eq!(c.admit(2).err(), Some(AdmissionRejection::Draining));
        // Latch during drain: admission reason follows P1.6
        // (shared-integrity > draining), deadline still fixed.
        c.latch_shared_integrity_at(IntegrityCauseScope::Unknown, "test", 6_000);
        assert_eq!(c.admit(3).err(), Some(AdmissionRejection::SharedIntegrity));
        assert_eq!(c.drain_snapshot().logical_deadline_ms, Some(12_000));
        let snap = c.poll_drain_at(12_000);
        assert_eq!(snap.phase, DrainPhase::LogicalSettled);
        assert_eq!(snap.aborted, 1);
        a.acknowledge_terminal();
    }

    #[test]
    fn shared_integrity_result_suppression() {
        // Spec B5: queued settles typed, in-flight unpublished
        // result suppressed, latch holds through worker recovery.
        let c = AdmissionCoordinator::new(2, 10);
        let queued = c.admit(1).unwrap();
        let inflight = c.admit(2).unwrap();
        assert_eq!(inflight.worker_index(), 1);
        assert_eq!(inflight.start(), Ok(()));
        let latch = c.latch_shared_integrity_at(
            IntegrityCauseScope::ArtifactIdentity,
            "pack identity mismatch",
            100,
        );
        assert_eq!(latch.causes, vec![IntegrityCauseScope::ArtifactIdentity]);
        assert_eq!(latch.latched_at_ms, 100);
        assert_eq!(latch.queued_settled, 1);
        assert_eq!(latch.affected_unpublished, 2);
        let record = queued.snapshot().unwrap();
        assert_eq!(
            record.terminal,
            Some(TerminalOutcome::SharedIntegrityFailure)
        );
        assert_eq!(record.delivery, DeliveryState::SuppressedUntrusted);
        // Queued job must not start after the latch; reservation
        // unwinds exactly once.
        assert_eq!(queued.start(), Err(AdmissionRejection::SharedIntegrity));
        assert_eq!(c.ledger().reserved, 0);
        assert_eq!(c.admit(3).err(), Some(AdmissionRejection::SharedIntegrity));
        assert!(!c.gates().fleet_ready);
        // Worker recovery does not clear the latch or reopen.
        c.quarantine(0);
        c.apply_event(0, WorkerEvent::ReplacementBuildBegins)
            .unwrap();
        c.apply_event(0, WorkerEvent::RecoveryOk).unwrap();
        assert_eq!(c.worker_state(0), Some(WorkerState::Ready));
        assert!(c.is_shared_integrity_latched());
        assert_eq!(c.admit(4).err(), Some(AdmissionRejection::SharedIntegrity));
        // In-flight completes: terminal stands, delivery suppressed.
        assert_eq!(
            inflight.settle_terminal(TerminalOutcome::Success),
            Some(Ok(TerminalOutcome::Success))
        );
        assert_eq!(
            inflight.try_publish(),
            PublicationDecision::SuppressedUntrusted
        );
        assert_eq!(c.delivery_counts(), (0, 2));
        inflight.acknowledge_terminal();
    }

    #[test]
    fn latch_evidence_conversion_reading_coordinator_does_not_deadlock() {
        // Evidence `Into<String>` is caller code: a conversion
        // that reads this same coordinator (ledger) must run
        // BEFORE the coordinator mutex is taken, or latching
        // self-deadlocks and shutdown can never take the lock.
        struct LedgerEvidence(Arc<AdmissionCoordinator>);
        impl From<LedgerEvidence> for String {
            fn from(e: LedgerEvidence) -> String {
                format!("live={}", e.0.ledger().live)
            }
        }
        let c = Arc::new(AdmissionCoordinator::new(1, 10));
        let latch = c.latch_shared_integrity_at(
            IntegrityCauseScope::Unknown,
            LedgerEvidence(Arc::clone(&c)),
            50,
        );
        assert_eq!(latch.evidence, "live=0");
        assert!(c.is_shared_integrity_latched());
    }

    #[test]
    fn terminal_success_before_integrity_latch() {
        // Spec R1: terminal settlement linearized before the
        // latch stays committed; only delivery is suppressed.
        // A result published before the latch stands delivered.
        let c = AdmissionCoordinator::new(1, 10);
        let a = c.admit(1).unwrap();
        assert_eq!(a.start(), Ok(()));
        assert_eq!(
            a.settle_terminal(TerminalOutcome::Success),
            Some(Ok(TerminalOutcome::Success))
        );
        let latch = c.latch_shared_integrity_at(IntegrityCauseScope::Unknown, "test", 50);
        assert_eq!(latch.affected_unpublished, 1);
        let record = a.snapshot().unwrap();
        assert_eq!(record.terminal, Some(TerminalOutcome::Success));
        assert_eq!(record.delivery, DeliveryState::SuppressedUntrusted);
        assert_eq!(a.try_publish(), PublicationDecision::SuppressedUntrusted);
        a.acknowledge_terminal();

        let c = AdmissionCoordinator::new(1, 10);
        let a = c.admit(1).unwrap();
        assert_eq!(a.start(), Ok(()));
        a.settle_terminal(TerminalOutcome::Success);
        assert_eq!(a.try_publish(), PublicationDecision::Delivered);
        let latch = c.latch_shared_integrity_at(IntegrityCauseScope::Unknown, "test", 50);
        assert_eq!(
            latch.affected_unpublished, 0,
            "published cannot be retracted"
        );
        assert_eq!(a.try_publish(), PublicationDecision::Delivered);
        assert_eq!(c.delivery_counts(), (1, 0));
        a.acknowledge_terminal();
    }

    #[test]
    fn integrity_latch_before_result_publication() {
        // Latch linearizes before publication: execution may
        // still complete and settle Success, delivery is
        // suppressed, and revalidation never resurrects it.
        let c = AdmissionCoordinator::new(1, 10);
        let a = c.admit(1).unwrap();
        assert_eq!(a.start(), Ok(()));
        let latch =
            c.latch_shared_integrity_at(IntegrityCauseScope::SharedRegistry, "registry", 10);
        assert_eq!(
            a.settle_terminal(TerminalOutcome::Success),
            Some(Ok(TerminalOutcome::Success))
        );
        assert_eq!(a.try_publish(), PublicationDecision::SuppressedUntrusted);
        let outcome = c
            .revalidate_shared_integrity_at(
                RevalidationProof::SharedRegistry {
                    latch_epoch: latch.epoch,

                    coordinator_id: latch.coordinator_id,
                    generation_set: latch.generation_set(),
                    registry_rebuilt_checksum_verified: true,
                    cross_worker_consistency_verified: true,
                    generations_replaced_self_checked: true,
                },
                true,
                60,
            )
            .unwrap();
        assert_eq!(
            outcome,
            RevalidationOutcome::Reopened {
                latch_duration_ms: 50,
                admission_still_draining: false
            }
        );
        assert_eq!(
            a.try_publish(),
            PublicationDecision::SuppressedUntrusted,
            "suppressed result is never resurrected"
        );
        assert_eq!(
            a.snapshot().unwrap().terminal,
            Some(TerminalOutcome::Success)
        );
        a.acknowledge_terminal();
        // Reopen is real: new admission binds after revalidation.
        let b = c.admit(2).unwrap();
        assert_eq!(b.start(), Ok(()));
        b.settle_terminal(TerminalOutcome::Success);
        assert_eq!(b.try_publish(), PublicationDecision::Delivered);
        b.acknowledge_terminal();
    }

    #[test]
    fn suppressed_result_after_revalidation() {
        let c = AdmissionCoordinator::new(1, 10);
        let a = c.admit(1).unwrap();
        assert_eq!(a.start(), Ok(()));
        let latch = c.latch_shared_integrity_at(IntegrityCauseScope::ArtifactIdentity, "pack", 0);
        a.settle_terminal(TerminalOutcome::Success);
        assert_eq!(a.try_publish(), PublicationDecision::SuppressedUntrusted);
        c.revalidate_shared_integrity_at(
            RevalidationProof::ArtifactIdentity {
                latch_epoch: latch.epoch,

                coordinator_id: latch.coordinator_id,
                generation_set: latch.generation_set(),
                artifact_reverified: true,
                generations_replaced_self_checked: true,
            },
            true,
            10,
        )
        .unwrap();
        assert!(!c.is_shared_integrity_latched());
        assert_eq!(a.try_publish(), PublicationDecision::SuppressedUntrusted);
        a.acknowledge_terminal();
    }

    #[test]
    fn ownership_latch_not_cleared_by_artifact_check() {
        // Spec R3: artifact proof proves only artifact scope.
        let c = AdmissionCoordinator::new(1, 10);
        let latch = c.latch_shared_integrity_at(
            IntegrityCauseScope::OwnershipTracking,
            "ownership contract violation",
            0,
        );
        let artifact_proof = RevalidationProof::ArtifactIdentity {
            latch_epoch: latch.epoch,

            coordinator_id: latch.coordinator_id,
            generation_set: latch.generation_set(),
            artifact_reverified: true,
            generations_replaced_self_checked: true,
        };
        assert_eq!(
            c.revalidate_shared_integrity_at(artifact_proof, true, 10),
            Err(RevalidationError::ScopeMismatch)
        );
        // Even a complete ownership proof cannot clear in-process.
        assert_eq!(
            c.revalidate_shared_integrity_at(
                RevalidationProof::OwnershipTracking {
                    latch_epoch: latch.epoch,

                    coordinator_id: latch.coordinator_id,
                    generation_set: latch.generation_set(),
                    root_cause_fixed: true,
                    ownership_audit_passed: true,
                },
                true,
                10,
            ),
            Err(RevalidationError::RequiresRestart)
        );
        assert_eq!(
            c.revalidate_shared_integrity_at(artifact_proof, false, 10),
            Err(RevalidationError::OperatorAuthorizationRequired)
        );
        let latch = c.integrity_latch().unwrap();
        assert_eq!(latch.causes, vec![IntegrityCauseScope::OwnershipTracking]);
        assert_eq!(c.admit(1).err(), Some(AdmissionRejection::SharedIntegrity));
    }

    #[test]
    fn revalidation_scope_mismatch_rejected() {
        // Mismatched / incomplete / unauthorized proof: latch
        // unchanged, no automatic reopen. Scope-matched complete
        // proof reopens atomically.
        let c = AdmissionCoordinator::new(1, 10);
        let latch = c.latch_shared_integrity_at(IntegrityCauseScope::ArtifactIdentity, "pack", 100);
        assert_eq!(
            c.revalidate_shared_integrity_at(
                RevalidationProof::SharedRegistry {
                    latch_epoch: latch.epoch,

                    coordinator_id: latch.coordinator_id,
                    generation_set: latch.generation_set(),
                    registry_rebuilt_checksum_verified: true,
                    cross_worker_consistency_verified: true,
                    generations_replaced_self_checked: true,
                },
                true,
                110,
            ),
            Err(RevalidationError::ScopeMismatch)
        );
        assert_eq!(
            c.revalidate_shared_integrity_at(
                RevalidationProof::ArtifactIdentity {
                    latch_epoch: latch.epoch,

                    coordinator_id: latch.coordinator_id,
                    generation_set: latch.generation_set(),
                    artifact_reverified: true,
                    generations_replaced_self_checked: false,
                },
                true,
                110,
            ),
            Err(RevalidationError::IncompleteProof)
        );
        assert_eq!(
            c.revalidate_shared_integrity_at(
                RevalidationProof::ArtifactIdentity {
                    latch_epoch: latch.epoch,

                    coordinator_id: latch.coordinator_id,
                    generation_set: latch.generation_set(),
                    artifact_reverified: true,
                    generations_replaced_self_checked: true,
                },
                false,
                110,
            ),
            Err(RevalidationError::OperatorAuthorizationRequired)
        );
        assert!(c.is_shared_integrity_latched());
        assert_eq!(c.admit(1).err(), Some(AdmissionRejection::SharedIntegrity));
        assert_eq!(
            c.revalidate_shared_integrity_at(
                RevalidationProof::ArtifactIdentity {
                    latch_epoch: latch.epoch,

                    coordinator_id: latch.coordinator_id,
                    generation_set: latch.generation_set(),
                    artifact_reverified: true,
                    generations_replaced_self_checked: true,
                },
                true,
                250,
            ),
            Ok(RevalidationOutcome::Reopened {
                latch_duration_ms: 150,
                admission_still_draining: false
            })
        );
        assert!(c.admit(2).is_ok());
        // Revalidating an unlatched fleet is a typed error.
        assert_eq!(
            c.revalidate_shared_integrity_at(
                RevalidationProof::ArtifactIdentity {
                    latch_epoch: latch.epoch,

                    coordinator_id: latch.coordinator_id,
                    generation_set: latch.generation_set(),
                    artifact_reverified: true,
                    generations_replaced_self_checked: true,
                },
                true,
                260,
            ),
            Err(RevalidationError::NotLatched)
        );
    }

    #[test]
    fn unknown_and_host_bug_latches_fail_closed() {
        for cause in [IntegrityCauseScope::Unknown, IntegrityCauseScope::HostBug] {
            let c = AdmissionCoordinator::new(1, 10);
            let latch = c.latch_shared_integrity_at(cause, "test", 0);
            let proof = match cause {
                IntegrityCauseScope::Unknown => RevalidationProof::Unknown,
                _ => RevalidationProof::HostBug {
                    latch_epoch: latch.epoch,
                    coordinator_id: latch.coordinator_id,
                    generation_set: latch.generation_set(),
                    patched_build_attested: true,
                    regression_self_check_passed: true,
                },
            };
            assert_eq!(
                c.revalidate_shared_integrity_at(proof, true, 10),
                Err(RevalidationError::RequiresRestart),
                "{cause:?} cannot clear in-process"
            );
            assert!(c.is_shared_integrity_latched());
            assert_eq!(c.admit(1).err(), Some(AdmissionRejection::SharedIntegrity));
        }
    }

    #[test]
    fn multiple_latched_causes_each_must_clear() {
        let c = AdmissionCoordinator::new(1, 10);
        c.latch_shared_integrity_at(IntegrityCauseScope::ArtifactIdentity, "pack", 0);
        let latch = c.latch_shared_integrity_at(IntegrityCauseScope::SharedRegistry, "registry", 5);
        assert_eq!(
            latch.causes,
            vec![
                IntegrityCauseScope::ArtifactIdentity,
                IntegrityCauseScope::SharedRegistry
            ]
        );
        assert_eq!(latch.latched_at_ms, 0, "first latch time stands");
        assert_eq!(
            c.revalidate_shared_integrity_at(
                RevalidationProof::ArtifactIdentity {
                    latch_epoch: latch.epoch,

                    coordinator_id: latch.coordinator_id,
                    generation_set: latch.generation_set(),
                    artifact_reverified: true,
                    generations_replaced_self_checked: true,
                },
                true,
                10,
            ),
            Ok(RevalidationOutcome::PartiallyCleared {
                remaining: vec![IntegrityCauseScope::SharedRegistry]
            })
        );
        assert_eq!(
            c.admit(1).err(),
            Some(AdmissionRejection::SharedIntegrity),
            "half-cleared latch still rejects"
        );
        assert!(matches!(
            c.revalidate_shared_integrity_at(
                RevalidationProof::SharedRegistry {
                    // Partial clear changed the set AND bumped the
                    // monotonic epoch: proof must bind the CURRENT
                    // epoch + set, not the pre-clear ones.
                    latch_epoch: c.integrity_latch().unwrap().epoch,
                    coordinator_id: c.coordinator_id(),
                    generation_set: c.integrity_latch().unwrap().generation_set(),
                    registry_rebuilt_checksum_verified: true,
                    cross_worker_consistency_verified: true,
                    generations_replaced_self_checked: true,
                },
                true,
                20,
            ),
            Ok(RevalidationOutcome::Reopened { .. })
        ));
        assert!(c.admit(2).is_ok());
    }

    #[test]
    fn revalidate_during_drain_reports_admission_still_draining() {
        // Clearing the last integrity cause during a drain clears
        // the latch, but admission stays closed by the drain: the
        // outcome must say so, not imply admission reopened.
        let c = AdmissionCoordinator::new(1, 10);
        let latch = c.latch_shared_integrity_at(IntegrityCauseScope::ArtifactIdentity, "pack", 0);
        c.begin_drain();
        assert_eq!(
            c.revalidate_shared_integrity_at(
                RevalidationProof::ArtifactIdentity {
                    latch_epoch: latch.epoch,
                    coordinator_id: latch.coordinator_id,
                    generation_set: latch.generation_set(),
                    artifact_reverified: true,
                    generations_replaced_self_checked: true,
                },
                true,
                10,
            ),
            Ok(RevalidationOutcome::Reopened {
                latch_duration_ms: 10,
                admission_still_draining: true
            })
        );
        assert!(!c.is_shared_integrity_latched(), "latch cleared");
        assert_eq!(
            c.admit(1).err(),
            Some(AdmissionRejection::Draining),
            "drain still rejects admission after latch clears"
        );
    }

    #[test]
    fn stale_proof_after_same_scope_refault_rejected() {
        // A later same-scope fault coalesces into the latched cause
        // but mints a fresh generation: proof produced against the
        // earlier incident must not reopen admission.
        let c = AdmissionCoordinator::new(1, 10);
        let first =
            c.latch_shared_integrity_at(IntegrityCauseScope::ArtifactIdentity, "pack v1", 0);
        let stale_proof = RevalidationProof::ArtifactIdentity {
            latch_epoch: first.epoch,

            coordinator_id: first.coordinator_id,
            generation_set: first.generation_set(),
            artifact_reverified: true,
            generations_replaced_self_checked: true,
        };
        let second =
            c.latch_shared_integrity_at(IntegrityCauseScope::ArtifactIdentity, "pack v2", 10);
        assert!(
            second.epoch > first.epoch,
            "monotonic epoch bumps on re-fault"
        );
        assert_eq!(second.causes, vec![IntegrityCauseScope::ArtifactIdentity]);
        assert_ne!(
            second.generation_set(),
            first.generation_set(),
            "re-fault mints a fresh generation"
        );
        assert_eq!(
            c.revalidate_shared_integrity_at(stale_proof, true, 20),
            Err(RevalidationError::StaleProof)
        );
        assert!(c.is_shared_integrity_latched(), "latch unchanged");
        assert_eq!(c.admit(1).err(), Some(AdmissionRejection::SharedIntegrity));
        // Proof bound to the CURRENT incident reopens.
        assert!(matches!(
            c.revalidate_shared_integrity_at(
                RevalidationProof::ArtifactIdentity {
                    latch_epoch: second.epoch,

                    coordinator_id: second.coordinator_id,
                    generation_set: second.generation_set(),
                    artifact_reverified: true,
                    generations_replaced_self_checked: true,
                },
                true,
                30,
            ),
            Ok(RevalidationOutcome::Reopened { .. })
        ));
        assert!(c.admit(2).is_ok());
    }

    #[test]
    fn proof_from_cleared_episode_cannot_clear_new_episode() {
        // Epoch binding: after a full clear, a new latch of the same
        // scope is a new episode; the old proof is stale even though
        // the scope matches.
        let c = AdmissionCoordinator::new(1, 10);
        let first = c.latch_shared_integrity_at(IntegrityCauseScope::SharedRegistry, "registry", 0);
        let old_proof = RevalidationProof::SharedRegistry {
            latch_epoch: first.epoch,

            coordinator_id: first.coordinator_id,
            generation_set: first.generation_set(),
            registry_rebuilt_checksum_verified: true,
            cross_worker_consistency_verified: true,
            generations_replaced_self_checked: true,
        };
        c.revalidate_shared_integrity_at(old_proof, true, 10)
            .unwrap();
        assert!(!c.is_shared_integrity_latched());
        let second =
            c.latch_shared_integrity_at(IntegrityCauseScope::SharedRegistry, "registry again", 20);
        assert_ne!(second.epoch, first.epoch, "new latch episode");
        assert_eq!(
            c.revalidate_shared_integrity_at(old_proof, true, 30),
            Err(RevalidationError::StaleProof)
        );
        assert!(c.is_shared_integrity_latched());
        assert_eq!(c.admit(1).err(), Some(AdmissionRejection::SharedIntegrity));
    }

    #[test]
    fn queued_settled_by_latch_never_dispatches_after_reopen() {
        // Queued work settled typed by the latch must not dispatch
        // even after revalidation reopens admission.
        let c = AdmissionCoordinator::new(1, 10);
        let queued = c.admit(1).unwrap();
        // Second queued admission: deliberately NOT started until
        // after revalidation reopens admission. Its first-ever
        // start must still fail — the latch-settled outcome, not
        // an earlier start rejection unwinding the reservation,
        // is what fences it.
        let queued_untouched = c.admit(2).unwrap();
        let latch = c.latch_shared_integrity_at(IntegrityCauseScope::ArtifactIdentity, "pack", 0);
        assert_eq!(
            queued.snapshot().unwrap().terminal,
            Some(TerminalOutcome::SharedIntegrityFailure)
        );
        assert_eq!(
            queued.start(),
            Err(AdmissionRejection::SharedIntegrity),
            "start rejects while latched"
        );
        c.revalidate_shared_integrity_at(
            RevalidationProof::ArtifactIdentity {
                latch_epoch: latch.epoch,

                coordinator_id: latch.coordinator_id,
                generation_set: latch.generation_set(),
                artifact_reverified: true,
                generations_replaced_self_checked: true,
            },
            true,
            10,
        )
        .unwrap();
        assert!(!c.is_shared_integrity_latched());
        // The reservation was unwound by the first start rejection;
        // a second start attempt still cannot dispatch it.
        assert!(queued.start().is_err());
        // First-ever start AFTER reopen: still fenced by the
        // latch-committed terminal outcome.
        assert_eq!(
            queued_untouched.start(),
            Err(AdmissionRejection::SharedIntegrity),
            "first start after reopen must not dispatch latch-settled work"
        );
        assert_eq!(c.ledger().live, 0, "never dispatched");
        assert_eq!(c.ledger().committed(), 0);
    }

    #[test]
    fn shutdown_plan_single_instant_drives_both_boundaries() {
        // One trusted start instant: coordinator deadlines, the
        // interrupt boundary, and the force boundary all derive
        // from it; interrupt-marked settlement counts aborted and
        // the physical unit stays charged until the worker ack.
        let c = AdmissionCoordinator::with_drain_config(1, 10, DrainConfig::new(10_000, 2_000));
        let a = c.admit(1).unwrap();
        assert_eq!(a.start(), Ok(()));
        let t0 = std::time::Instant::now();
        let plan = ShutdownPlan::new(t0, DrainConfig::new(10_000, 2_000));
        assert_eq!(
            plan.interrupt_at() - plan.started_at(),
            std::time::Duration::from_millis(10_000)
        );
        assert_eq!(
            plan.force_at() - plan.started_at(),
            std::time::Duration::from_millis(12_000)
        );
        let snap = c.begin_drain_plan(plan);
        assert_eq!(
            snap.drain_deadline_ms.unwrap() - snap.started_at_ms.unwrap(),
            10_000
        );
        assert_eq!(
            snap.logical_deadline_ms.unwrap() - snap.started_at_ms.unwrap(),
            12_000
        );
        // One microsecond before the precise interrupt boundary:
        // still draining, not interrupt-marked. Coordinator
        // classification is nanosecond-based, so flooring the
        // plan start to whole milliseconds cannot arm it early.
        let snap =
            c.poll_drain_at_instant(plan.interrupt_at() - std::time::Duration::from_micros(1));
        assert_eq!(snap.phase, DrainPhase::Draining);
        assert!(!a.snapshot().unwrap().interrupt_requested);
        // At the boundary the phase arms and the stuck invocation
        // is marked under the coordinator mutex.
        let snap = c.poll_drain_at_instant(plan.interrupt_at());
        assert_eq!(snap.phase, DrainPhase::InterruptArmed);
        assert_eq!(snap.stuck_generations, 1);
        assert!(a.snapshot().unwrap().interrupt_requested);
        // Worker settles after the interrupt request: counted
        // aborted, never completed; physical unit held until ack.
        assert_eq!(
            a.settle_terminal(TerminalOutcome::Cancelled),
            Some(Ok(TerminalOutcome::Cancelled))
        );
        let snap = c.drain_snapshot();
        assert_eq!((snap.completed, snap.aborted), (0, 1));
        assert_eq!(snap.physical_live, 1, "charged until worker ack");
        a.acknowledge_terminal();
        assert_eq!(c.ledger().live, 0);
    }

    #[test]
    fn stale_proof_aba_epoch_never_matches_again() {
        // ABA: artifact-only latch, then registry added and
        // partially cleared back to artifact-only. The cause set
        // returns to a look-alike shape, but the monotonic epoch
        // moved on every mutation, so the original proof is stale.
        let c = AdmissionCoordinator::new(1, 10);
        let first = c.latch_shared_integrity_at(IntegrityCauseScope::ArtifactIdentity, "pack", 0);
        let stale_proof = RevalidationProof::ArtifactIdentity {
            latch_epoch: first.epoch,

            coordinator_id: first.coordinator_id,
            generation_set: first.generation_set(),
            artifact_reverified: true,
            generations_replaced_self_checked: true,
        };
        let both = c.latch_shared_integrity_at(IntegrityCauseScope::SharedRegistry, "reg", 10);
        assert!(both.epoch > first.epoch, "added cause bumps epoch");
        let outcome = c
            .revalidate_shared_integrity_at(
                RevalidationProof::SharedRegistry {
                    latch_epoch: both.epoch,

                    coordinator_id: both.coordinator_id,
                    generation_set: both.generation_set(),
                    registry_rebuilt_checksum_verified: true,
                    cross_worker_consistency_verified: true,
                    generations_replaced_self_checked: true,
                },
                true,
                20,
            )
            .unwrap();
        assert_eq!(
            outcome,
            RevalidationOutcome::PartiallyCleared {
                remaining: vec![IntegrityCauseScope::ArtifactIdentity]
            }
        );
        let now = c.integrity_latch().unwrap();
        assert_eq!(now.causes, vec![IntegrityCauseScope::ArtifactIdentity]);
        assert!(now.epoch > both.epoch, "partial clear bumps epoch");
        assert_eq!(
            c.revalidate_shared_integrity_at(stale_proof, true, 30),
            Err(RevalidationError::StaleProof),
            "ABA: original proof must not match the look-alike state"
        );
        assert!(c.is_shared_integrity_latched());
        // Fresh proof against the current epoch/set still clears.
        c.revalidate_shared_integrity_at(
            RevalidationProof::ArtifactIdentity {
                latch_epoch: now.epoch,

                coordinator_id: now.coordinator_id,
                generation_set: now.generation_set(),
                artifact_reverified: true,
                generations_replaced_self_checked: true,
            },
            true,
            40,
        )
        .unwrap();
        assert!(!c.is_shared_integrity_latched());
    }

    #[test]
    fn proof_from_other_coordinator_instance_rejected() {
        // Epoch/generation counters restart per instance: two
        // coordinators latched identically produce identical
        // epoch + generation set. Only the unique coordinator
        // identity distinguishes them — proof minted against one
        // must not clear the other's latch.
        let a = AdmissionCoordinator::new(1, 10);
        let b = AdmissionCoordinator::new(1, 10);
        assert_ne!(a.coordinator_id(), b.coordinator_id());
        let latch_a = a.latch_shared_integrity_at(IntegrityCauseScope::ArtifactIdentity, "pack", 0);
        let latch_b = b.latch_shared_integrity_at(IntegrityCauseScope::ArtifactIdentity, "pack", 0);
        assert_eq!(latch_a.epoch, latch_b.epoch);
        assert_eq!(latch_a.generation_set(), latch_b.generation_set());
        assert_ne!(latch_a.coordinator_id, latch_b.coordinator_id);
        let proof_a = RevalidationProof::ArtifactIdentity {
            coordinator_id: latch_a.coordinator_id,
            latch_epoch: latch_a.epoch,
            generation_set: latch_a.generation_set(),
            artifact_reverified: true,
            generations_replaced_self_checked: true,
        };
        assert_eq!(
            b.revalidate_shared_integrity_at(proof_a, true, 10),
            Err(RevalidationError::StaleProof),
            "cross-instance proof must not clear this latch"
        );
        assert!(b.is_shared_integrity_latched());
        // The same proof still clears its own coordinator.
        a.revalidate_shared_integrity_at(proof_a, true, 10).unwrap();
        assert!(!a.is_shared_integrity_latched());
    }

    #[test]
    fn settle_after_logical_deadline_without_poll_is_forced() {
        // Settle-expiry race: no poll_drain call; the settlement
        // itself must linearize expiry first past the deadline.
        let c = AdmissionCoordinator::new(1, 10);
        let a = c.admit(1).unwrap();
        assert_eq!(a.start(), Ok(()));
        c.begin_drain_at(0);
        assert_eq!(
            a.settle_terminal_at(TerminalOutcome::Success, 12_000),
            Some(Err(TerminalOutcome::Cancelled)),
            "forced outcome wins at the logical deadline"
        );
        let snap = c.drain_snapshot();
        assert_eq!((snap.completed, snap.aborted), (0, 1));
        assert_eq!(snap.logical_pending, 0);
        assert_eq!(a.try_publish(), PublicationDecision::DrainAborted);
        a.acknowledge_terminal();
        assert_eq!(a.snapshot(), None);
    }

    #[test]
    fn caller_abandoned_settlement_counts_aborted_not_completed() {
        // Client disconnect during drain, before the interrupt
        // boundary: CancelOnDrop settles Cancelled through the
        // aborted path, so drain accounting is aborted=1,
        // completed=0 — never a phantom completion.
        let c = AdmissionCoordinator::new(1, 10);
        let a = c.admit(1).unwrap();
        assert_eq!(a.start(), Ok(()));
        c.begin_drain_at(0);
        assert_eq!(
            a.settle_terminal_aborted(TerminalOutcome::Cancelled),
            Some(Ok(TerminalOutcome::Cancelled))
        );
        a.abandon_delivery();
        let snap = c.drain_snapshot();
        assert_eq!((snap.completed, snap.aborted), (0, 1));
        assert_eq!(snap.logical_pending, 0);
        assert_eq!(snap.phase, DrainPhase::LogicalSettled);
        // Physical unit still held until the worker ack.
        assert_eq!(snap.physical_live, 1);
        a.acknowledge_terminal();
        assert_eq!(c.ledger().live, 0);
    }

    #[test]
    fn force_settlement_many_stragglers_pending_counter_consistent() {
        // Force-settling N stragglers under the coordinator mutex
        // must stay O(N): the pending count is incremental, so
        // each settlement's drain check is O(1), not a rescan.
        const N: u64 = 2_000;
        let c = AdmissionCoordinator::new(1, N);
        let mut admissions = Vec::new();
        for i in 0..N {
            let a = c.admit(i + 1).unwrap();
            assert_eq!(a.start(), Ok(()));
            admissions.push(a);
        }
        let snap = c.begin_drain_at(0);
        assert_eq!(snap.logical_pending, N);
        // Half complete inside the window.
        for a in admissions.iter().take((N / 2) as usize) {
            assert_eq!(
                a.settle_terminal(TerminalOutcome::Success),
                Some(Ok(TerminalOutcome::Success))
            );
        }
        assert_eq!(c.drain_snapshot().logical_pending, N / 2);
        // The rest are force-settled at the logical deadline.
        let snap = c.poll_drain_at(12_000);
        assert_eq!(snap.logical_pending, 0);
        assert_eq!((snap.completed, snap.aborted), (N / 2, N / 2));
        assert_eq!(snap.phase, DrainPhase::LogicalSettled);
        assert_eq!(snap.physical_live, N, "all units charged until ack");
        for a in &admissions {
            a.acknowledge_terminal();
        }
        assert_eq!(c.ledger().live, 0);
    }

    #[test]
    fn interrupt_burst_settlement_marks_records_once() {
        // Burst settlement during the interrupt budget: the
        // interrupt-marking scan runs once at arming, not per
        // settlement (O(N) total under the mutex, not O(N^2)),
        // and every late settlement still counts aborted.
        const N: u64 = 2_000;
        let c = AdmissionCoordinator::new(1, N);
        let mut admissions = Vec::new();
        for i in 0..N {
            let a = c.admit(i + 1).unwrap();
            assert_eq!(a.start(), Ok(()));
            admissions.push(a);
        }
        c.begin_drain_at(0);
        let armed = c.poll_drain_at(10_000);
        assert_eq!(armed.logical_pending, N);
        for a in &admissions {
            assert_eq!(
                a.settle_terminal_at(TerminalOutcome::Success, 10_500),
                Some(Ok(TerminalOutcome::Success))
            );
        }
        assert_eq!(c.inner.lock().unwrap().interrupt_mark_scans, 1);
        let snap = c.drain_snapshot();
        assert_eq!(snap.logical_pending, 0);
        assert_eq!((snap.completed, snap.aborted), (0, N));
    }

    #[test]
    fn ack_before_settle_then_drop_cleans_record() {
        // Record leak: ack releases the unit before any settle;
        // dropping the handle must complete logical settlement
        // and clean the record instead of leaking it forever.
        let c = AdmissionCoordinator::new(1, 10);
        let a = c.admit(1).unwrap();
        let id = a.admission_id();
        assert_eq!(a.start(), Ok(()));
        a.acknowledge_terminal();
        assert_eq!(c.ledger().committed(), 0);
        assert!(a.snapshot().unwrap().terminal.is_none());
        drop(a);
        assert_eq!(c.invocation_snapshot(id), None, "record cleaned on drop");
        // Drain settles immediately: no leaked logical pending.
        let snap = c.begin_drain_at(0);
        assert_eq!(snap.logical_pending, 0);
        assert_eq!(snap.phase, DrainPhase::LogicalSettled);
    }

    // ---- Phase 4: replacement / self-check / backoff / budget ----

    fn full_proof() -> SelfCheckProof {
        SelfCheckProof {
            pack_loaded: true,
            artifact_identity_verified: true,
            trivial_handler_ok: true,
            accounting_zero: true,
        }
    }

    fn restart_cfg(footprint: u64) -> RestartConfig {
        RestartConfig {
            replacement_footprint_units: footprint,
            ..RestartConfig::default()
        }
    }

    #[test]
    fn replacement_recovers_new_generation_and_admits() {
        let c = AdmissionCoordinator::with_configs(2, 10, DrainConfig::default(), restart_cfg(2));
        c.quarantine_at(0, 0);
        assert_eq!(c.worker_state(0), Some(WorkerState::Quarantined));
        let ticket = c.begin_replacement_at(0, 0).unwrap();
        assert_eq!(ticket.predecessor.generation, 0);
        assert_eq!(c.worker_state(0), Some(WorkerState::Recovering));
        assert_eq!(c.ledger().reserved, 2, "footprint reserved during build");
        // Healthy peer keeps serving during recovery (D3).
        let a = c.admit(1).unwrap();
        assert_eq!(a.worker_index(), 1);
        drop(a);
        let identity = c.complete_replacement_at(ticket, full_proof(), 10).unwrap();
        assert_eq!(identity.generation, 1, "generation increments at Ready");
        assert_eq!(c.worker_state(0), Some(WorkerState::Ready));
        assert_eq!(
            c.ledger().committed(),
            2,
            "predecessor ack-zero but unjoined: base footprint still charged"
        );
        c.report_generation_joined(ticket.predecessor);
        assert_eq!(
            c.ledger().committed(),
            0,
            "join proof releases the footprint"
        );
        // Duplicate join report is a no-op, never a credit.
        c.report_generation_joined(ticket.predecessor);
        assert_eq!(c.ledger().committed(), 0);
        // Stale ticket cannot resolve again.
        assert_eq!(
            c.complete_replacement_at(ticket, full_proof(), 11),
            Err(ReplacementResolutionError::StaleTicket)
        );
    }

    #[test]
    fn replacement_self_check_incomplete_fails_with_backoff() {
        let c = AdmissionCoordinator::with_configs(1, 10, DrainConfig::default(), restart_cfg(1));
        c.quarantine_at(0, 0);
        let ticket = c.begin_replacement_at(0, 0).unwrap();
        let mut proof = full_proof();
        proof.trivial_handler_ok = false;
        assert_eq!(
            c.complete_replacement_at(ticket, proof, 0),
            Err(ReplacementResolutionError::SelfCheckIncomplete)
        );
        assert_eq!(c.worker_state(0), Some(WorkerState::Quarantined));
        assert_eq!(
            c.ledger().committed(),
            0,
            "reservation released exactly once"
        );
        // Backoff: immediate retry refused, retry after ~1s+jitter.
        assert!(matches!(
            c.begin_replacement_at(0, 500),
            Err(ReplacementRejection::Backoff { .. })
        ));
        let t2 = c.begin_replacement_at(0, 1_251).unwrap();
        assert_eq!(c.fail_replacement_at(t2, 1_251), Ok(()));
        // Second failure backs off ~2s.
        assert!(matches!(
            c.begin_replacement_at(0, 1_251 + 1_500),
            Err(ReplacementRejection::Backoff { .. })
        ));
        assert!(c.begin_replacement_at(0, 1_251 + 2_251).is_ok());
        let snap = c.replacement_snapshot_at(0, 4_000).unwrap();
        assert_eq!(snap.consecutive_failures, 2);
        assert_eq!(snap.attempts_in_window, 3);
    }

    #[test]
    fn restart_budget_exhaustion_latches_until_operator_reset() {
        let cfg = RestartConfig {
            per_slot_budget: 2,
            backoff_base_ms: 0,
            ..restart_cfg(1)
        };
        let c = AdmissionCoordinator::with_configs(1, 10, DrainConfig::default(), cfg);
        for t in [0u64, 10] {
            c.quarantine_at(0, t);
            let ticket = c.begin_replacement_at(0, t).unwrap();
            c.complete_replacement_at(ticket, full_proof(), t).unwrap();
        }
        c.quarantine_at(0, 20);
        assert_eq!(
            c.begin_replacement_at(0, 20),
            Err(ReplacementRejection::BudgetExhausted)
        );
        // Rolling window expiry alone never unlatches.
        assert_eq!(
            c.begin_replacement_at(0, 20 + 600_001),
            Err(ReplacementRejection::BudgetExhausted)
        );
        // Unauthorized reset does nothing; operator reset clears.
        assert!(!c.reset_restart_budget(0, false));
        assert!(c.reset_restart_budget(0, true));
        assert!(c.begin_replacement_at(0, 700_000).is_ok());
    }

    #[test]
    fn restart_budget_stability_reset_after_healthy_interval() {
        let cfg = RestartConfig {
            per_slot_budget: 1,
            stability_reset_ms: 600_000,
            ..restart_cfg(1)
        };
        let c = AdmissionCoordinator::with_configs(1, 10, DrainConfig::default(), cfg);
        c.quarantine_at(0, 0);
        let ticket = c.begin_replacement_at(0, 0).unwrap();
        c.complete_replacement_at(ticket, full_proof(), 0).unwrap();
        // Quarantine after 10min continuously healthy: counter resets.
        c.quarantine_at(0, 600_000);
        assert!(
            c.begin_replacement_at(0, 600_000).is_ok(),
            "stability reset clears the budget counter"
        );
    }

    #[test]
    fn fleet_restart_cap_rejects_without_latching_slot() {
        let cfg = RestartConfig {
            per_slot_budget: 5,
            fleet_budget: 1,
            ..restart_cfg(1)
        };
        let c = AdmissionCoordinator::with_configs(2, 10, DrainConfig::default(), cfg);
        c.quarantine_at(0, 0);
        c.quarantine_at(1, 0);
        let t = c.begin_replacement_at(0, 0).unwrap();
        c.complete_replacement_at(t, full_proof(), 0).unwrap();
        assert_eq!(
            c.begin_replacement_at(1, 0),
            Err(ReplacementRejection::FleetBudgetExhausted)
        );
        // After the window slides the slot may build (not latched).
        assert!(c.begin_replacement_at(1, 600_001).is_ok());
    }

    #[test]
    fn replacement_rejected_at_physical_bound_and_deferred_budget_untouched() {
        // Bound 2, footprint 2: one live unit leaves no room.
        let c = AdmissionCoordinator::with_configs(2, 2, DrainConfig::default(), restart_cfg(2));
        let a = c.admit(1).unwrap();
        assert_eq!(a.worker_index(), 0);
        a.start().unwrap();
        c.quarantine_at(1, 0);
        assert_eq!(
            c.begin_replacement_at(1, 0),
            Err(ReplacementRejection::DeferredPhysicalCapacity)
        );
        assert_eq!(c.replacement_deferred_count(), 1);
        let snap = c.replacement_snapshot_at(1, 0).unwrap();
        assert_eq!(snap.attempts_in_window, 0, "deferred consumes no budget");
        assert_eq!(snap.budget_remaining, 5);
        // Predecessor/peer physical release lets it proceed.
        a.acknowledge_terminal();
        drop(a);
        assert!(c.begin_replacement_at(1, 0).is_ok());
    }

    #[test]
    fn replacement_with_stuck_predecessor_footprint_held_until_ack_and_join() {
        // Worker 0 has stuck started work; replacement builds
        // beside it within the bound, footprint stays charged
        // live until the predecessor ack zeroes it.
        let c = AdmissionCoordinator::with_configs(1, 4, DrainConfig::default(), restart_cfg(2));
        let stuck = c.admit(1).unwrap();
        stuck.start().unwrap();
        c.quarantine_at(0, 0);
        let ticket = c.begin_replacement_at(0, 0).unwrap();
        assert_eq!(c.ledger().committed(), 3, "1 live + 2 footprint reserved");
        let identity = c.complete_replacement_at(ticket, full_proof(), 0).unwrap();
        assert_eq!(identity.generation, 1);
        assert_eq!(c.ledger().live, 3, "footprint live while predecessor stuck");
        assert_eq!(c.ledger().reserved, 0);
        // Stale-generation work never dispatches onto replacement.
        let dispatched = std::cell::Cell::new(false);
        assert_eq!(
            stuck.dispatch_if_live(|_| dispatched.set(true)),
            DispatchOutcome::RefusedWorkerUnavailable
        );
        assert!(!dispatched.get());
        assert_eq!(
            stuck.snapshot().unwrap().terminal,
            Some(TerminalOutcome::WorkerUnavailable)
        );
        // Predecessor ack releases its request unit only; the
        // base footprint stays charged until join proof (the
        // retired thread/runtime is still resident).
        stuck.acknowledge_terminal();
        assert_eq!(c.ledger().live, 2, "footprint held: ack-zero, join held");
        c.report_generation_joined(ticket.predecessor);
        assert_eq!(c.ledger().committed(), 0, "join releases footprint");
        drop(stuck);
    }

    #[test]
    fn idle_predecessor_footprint_blocks_capacity_until_join() {
        // Dot P2 regression: predecessor has ZERO request units
        // (idle) but its thread/runtime is not yet joined. The
        // base footprint must keep occupying the aggregate
        // bound — admission sees no extra capacity — until join
        // proof lands. Bound 2 = nominal 1 + allowance 1,
        // footprint 1.
        let c = AdmissionCoordinator::with_configs(1, 2, DrainConfig::default(), restart_cfg(1));
        c.quarantine_at(0, 0);
        let ticket = c.begin_replacement_at(0, 0).unwrap();
        c.complete_replacement_at(ticket, full_proof(), 0).unwrap();
        assert_eq!(
            c.ledger().live,
            1,
            "idle predecessor footprint charged while join held"
        );
        let a = c.admit(1).unwrap();
        assert_eq!(
            c.admit(2).err(),
            Some(AdmissionRejection::PhysicalCapacity),
            "no extra capacity reclaimed before join"
        );
        drop(a);
        // Join proof is the release: full nominal+allowance
        // capacity is available again.
        c.report_generation_joined(ticket.predecessor);
        assert_eq!(c.ledger().committed(), 0);
        let a = c.admit(3).unwrap();
        let b = c.admit(4).unwrap();
        assert_eq!(c.ledger().committed(), 2);
        drop(a);
        drop(b);
        // Join reported before completion linearizes is held
        // for the entry completion creates (no leaked charge).
        let c2 = AdmissionCoordinator::with_configs(1, 2, DrainConfig::default(), restart_cfg(1));
        c2.quarantine_at(0, 0);
        let t2 = c2.begin_replacement_at(0, 0).unwrap();
        c2.report_generation_joined(t2.predecessor);
        c2.complete_replacement_at(t2, full_proof(), 0).unwrap();
        assert_eq!(c2.ledger().committed(), 0, "early join proof consumed");
    }

    #[test]
    fn admission_replacement_last_unit_race_one_winner() {
        // Bound 2, footprint 2, one unit already reserved by a
        // queued admission on the healthy peer: replacement
        // defers. Reverse order: replacement reserves first and
        // admission then rejects physical-capacity. Either way
        // committed never exceeds the bound.
        let c = AdmissionCoordinator::with_configs(2, 2, DrainConfig::default(), restart_cfg(2));
        c.quarantine_at(1, 0);
        let a = c.admit(1).unwrap(); // reserves 1 of 2
        assert_eq!(
            c.begin_replacement_at(1, 0),
            Err(ReplacementRejection::DeferredPhysicalCapacity)
        );
        assert!(c.ledger().committed() <= 2);
        drop(a);
        let _ticket = c.begin_replacement_at(1, 0).unwrap(); // reserves 2 of 2
        assert_eq!(c.admit(2).err(), Some(AdmissionRejection::PhysicalCapacity));
        assert!(c.ledger().committed() <= 2);
    }

    #[test]
    fn recovery_shutdown_dominance_abandons_build() {
        // Dot P2: drain revokes publish eligibility only. The
        // build ticket + footprint stay charged until the driver
        // resolves teardown joined/detached; an unreaped build
        // converts to a detached live charge, never uncharged.
        let c = AdmissionCoordinator::with_configs(1, 10, DrainConfig::default(), restart_cfg(2));
        c.quarantine_at(0, 0);
        let ticket = c.begin_replacement_at(0, 0).unwrap();
        assert_eq!(c.ledger().reserved, 2);
        c.begin_drain_at(0);
        assert_eq!(
            c.ledger().reserved,
            2,
            "build footprint stays charged at drain until teardown proven"
        );
        assert_eq!(c.replacement_builds_unresolved(), 1);
        assert_eq!(
            c.complete_replacement_at(ticket, full_proof(), 0),
            Err(ReplacementResolutionError::Draining),
            "late completion cannot resurrect a draining slot"
        );
        assert_eq!(
            c.ledger().reserved,
            2,
            "refused completion keeps physical ownership charged"
        );
        assert_eq!(
            c.begin_replacement_at(0, 0),
            Err(ReplacementRejection::NotQuarantined)
        );
        // Driver teardown timeout: detached resolution accepted
        // after drain, footprint converts reserved -> live.
        c.fail_replacement_detached_at(ticket, 0).unwrap();
        assert_eq!(c.ledger().reserved, 0);
        assert_eq!(c.ledger().live, 2, "unreaped build stays charged live");
        assert_eq!(c.detached_replacement_footprint_units(), 2);
        assert_eq!(c.replacement_builds_unresolved(), 0);
        // Joined resolution after drain releases exactly once.
        let c2 = AdmissionCoordinator::with_configs(1, 10, DrainConfig::default(), restart_cfg(2));
        c2.quarantine_at(0, 0);
        let t2 = c2.begin_replacement_at(0, 0).unwrap();
        c2.begin_drain_at(0);
        c2.fail_replacement_at(t2, 0).unwrap();
        assert_eq!(c2.ledger().committed(), 0);
        assert_eq!(c2.replacement_builds_unresolved(), 0);
    }

    #[test]
    fn stale_poison_sample_cannot_quarantine_successor() {
        // Dot P2 pause-at-snapshot / resume-after-publish: a
        // poison sample carrying generation 0, applied after
        // RecoveryOk published generation 1, must be dropped —
        // the healthy successor stays Ready and no restart
        // attempt is consumed. A current-generation sample
        // still quarantines.
        let c = AdmissionCoordinator::with_configs(1, 10, DrainConfig::default(), restart_cfg(1));
        c.quarantine_at(0, 0);
        let ticket = c.begin_replacement_at(0, 0).unwrap();
        c.complete_replacement_at(ticket, full_proof(), 0).unwrap();
        assert_eq!(c.worker_state(0), Some(WorkerState::Ready));
        // Stale sample resumes now (admit + direct sync paths).
        let gate = DrainGate::new();
        let a = c.admit_with_gates(1, &gate, &[Some(0)]).unwrap();
        assert_eq!(a.owner().identity.generation, 1);
        assert_eq!(
            c.worker_state(0),
            Some(WorkerState::Ready),
            "stale predecessor poison must not quarantine successor"
        );
        assert_eq!(c.quarantine_generation(0, 0), Some(WorkerState::Ready));
        a.start_with_gates(&gate, &[Some(0)]).unwrap();
        assert_eq!(c.worker_state(0), Some(WorkerState::Ready));
        a.acknowledge_terminal();
        drop(a);
        // Current-generation poison still quarantines.
        assert_eq!(
            c.quarantine_generation(0, 1),
            Some(WorkerState::Quarantined)
        );
    }

    #[test]
    fn spawn_failure_resolution_frees_next_slot() {
        // Dot P2 driver sequence: worker-thread spawn fails for
        // slot 0's ticket; resolving it as failed (backoff, not
        // Recovering forever) lets the driver process slot 1.
        let c = AdmissionCoordinator::with_configs(2, 10, DrainConfig::default(), restart_cfg(1));
        c.quarantine_at(0, 0);
        c.quarantine_at(1, 0);
        let t0 = c.begin_replacement_at(0, 0).unwrap();
        // Simulated fallible-spawn error resolution.
        c.fail_replacement_at(t0, 0).unwrap();
        assert_eq!(c.worker_state(0), Some(WorkerState::Quarantined));
        assert_eq!(c.replacement_builds_unresolved(), 0);
        let t1 = c.begin_replacement_at(1, 0).unwrap();
        c.complete_replacement_at(t1, full_proof(), 0).unwrap();
        assert_eq!(c.worker_state(1), Some(WorkerState::Ready));
    }

    #[test]
    fn dispatch_during_recovering_never_enqueues_on_fresh_engine() {
        // Dot P2 non-atomic install: started predecessor work
        // reaching the dispatch gate while the slot is
        // Recovering (identity still predecessor, fresh engine
        // possibly already swapped in) must refuse typed
        // WorkerUnavailable, never enqueue.
        let c = AdmissionCoordinator::with_configs(1, 10, DrainConfig::default(), restart_cfg(1));
        let old = c.admit(1).unwrap();
        old.start().unwrap();
        c.quarantine_at(0, 0);
        let ticket = c.begin_replacement_at(0, 0).unwrap();
        assert_eq!(c.worker_state(0), Some(WorkerState::Recovering));
        let dispatched = std::cell::Cell::new(false);
        assert_eq!(
            old.dispatch_if_live(|_| dispatched.set(true)),
            DispatchOutcome::RefusedWorkerUnavailable
        );
        assert!(!dispatched.get(), "enqueue closure must not run");
        assert_eq!(
            old.snapshot().unwrap().terminal,
            Some(TerminalOutcome::WorkerUnavailable)
        );
        c.complete_replacement_at(ticket, full_proof(), 0).unwrap();
        old.acknowledge_terminal();
        assert_eq!(c.ledger().committed(), 1, "footprint held until join");
        c.report_generation_joined(ticket.predecessor);
        assert_eq!(c.ledger().committed(), 0);
    }

    #[test]
    fn second_replacement_charge_not_orphaned_by_first_predecessor() {
        // Dot P2: two completed replacements with both
        // predecessors stuck — each footprint charge releases
        // only on its own predecessor's ack, none is orphaned
        // by overwriting a single entry.
        let cfg = RestartConfig {
            backoff_base_ms: 0,
            ..restart_cfg(1)
        };
        let c = AdmissionCoordinator::with_configs(1, 10, DrainConfig::default(), cfg);
        let stuck0 = c.admit(1).unwrap();
        stuck0.start().unwrap();
        c.quarantine_at(0, 0);
        let t1 = c.begin_replacement_at(0, 0).unwrap();
        c.complete_replacement_at(t1, full_proof(), 0).unwrap();
        // Generation 1 takes work, gets stuck, quarantined.
        let stuck1 = c.admit(2).unwrap();
        assert_eq!(stuck1.owner().identity.generation, 1);
        stuck1.start().unwrap();
        c.quarantine_at(0, 10);
        let t2 = c.begin_replacement_at(0, 10).unwrap();
        c.complete_replacement_at(t2, full_proof(), 10).unwrap();
        assert_eq!(
            c.ledger().live,
            4,
            "2 stuck units + 2 predecessor footprint charges"
        );
        stuck0.acknowledge_terminal();
        assert_eq!(
            c.ledger().live,
            3,
            "first unit released; both footprint charges held unjoined"
        );
        c.report_generation_joined(t1.predecessor);
        assert_eq!(c.ledger().live, 2, "first charge released on its join");
        stuck1.acknowledge_terminal();
        assert_eq!(c.ledger().live, 1, "second charge held until its join");
        c.report_generation_joined(t2.predecessor);
        assert_eq!(c.ledger().committed(), 0, "second charge released too");
    }

    #[test]
    fn detached_failed_build_footprint_stays_charged() {
        // Dot P2: bounded build timeout with unreaped worker —
        // footprint converts to a permanent live charge, slot
        // back to Quarantined with backoff.
        let c = AdmissionCoordinator::with_configs(1, 10, DrainConfig::default(), restart_cfg(2));
        c.quarantine_at(0, 0);
        let ticket = c.begin_replacement_at(0, 0).unwrap();
        assert_eq!(c.ledger().reserved, 2);
        assert_eq!(c.fail_replacement_detached_at(ticket, 0), Ok(()));
        assert_eq!(c.worker_state(0), Some(WorkerState::Quarantined));
        assert_eq!(c.ledger().reserved, 0);
        assert_eq!(c.ledger().live, 2, "detached footprint charged live");
        assert_eq!(
            c.fail_replacement_detached_at(ticket, 0),
            Err(ReplacementResolutionError::StaleTicket),
            "exactly once"
        );
        assert_eq!(c.ledger().live, 2, "no double charge");
        // Dot P2: one-lock teardown snapshot — detached build
        // is visible as unreaped, not vanished with active=0.
        let snap = c.replacement_teardown_snapshot();
        assert_eq!(snap.unresolved_builds, 0);
        assert_eq!(snap.detached_builds, 1);
        assert_eq!(snap.detached_footprint_units, 2);
    }
    #[test]
    fn eligible_capacity_metrics_heterogeneous() {
        // Phase 5 acceptance: heterogeneous capacities partition
        // by the same sampled states; nominal != available.
        let c = AdmissionCoordinator::with_capacities(
            3,
            100,
            DrainConfig::default(),
            RestartConfig::default(),
            vec![2, 5, 10],
        );
        let a = c.admit(1).unwrap(); // worker 0 (cap 2)
        let b = c.admit(2).unwrap(); // worker 1 (cap 5)
        c.quarantine(2);
        let m = c.metrics_snapshot();
        assert_eq!(m.workers_total, 3);
        assert_eq!(m.workers_healthy, 2);
        assert_eq!(m.workers_eligible, 2);
        assert_eq!(m.workers_quarantined, 1);
        assert!(m.fleet_ready && m.admission_allowed);
        assert_eq!(m.slots_capacity_total, 17);
        assert_eq!(m.slots_capacity_healthy, 7);
        assert_eq!(m.slots_capacity_eligible, 7);
        assert_eq!(m.slots_live_total, 2);
        assert_eq!(m.slots_live_eligible, 2);
        assert_eq!(m.slots_live_noneligible, 0);
        assert_eq!(m.slots_available_for_admission, 5);
        assert_eq!(m.workers[0].slot_capacity, 2);
        assert_eq!(m.workers[1].slot_capacity, 5);
        assert_eq!(m.workers[2].state, WorkerState::Quarantined);
        drop((a, b));
    }

    #[test]
    fn capacity_with_quarantined_live_slots() {
        // Phase 5 acceptance: live units on a quarantined worker
        // are noneligible — never in the eligible numerator —
        // and readiness stays ready degraded (1/2 quarantined).
        let c = AdmissionCoordinator::with_capacities(
            2,
            100,
            DrainConfig::default(),
            RestartConfig::default(),
            vec![4, 4],
        );
        let a = c.admit(1).unwrap();
        let b = c.admit(2).unwrap();
        a.start().unwrap();
        b.start().unwrap();
        c.quarantine(0);
        let m = c.metrics_snapshot();
        assert!(m.fleet_ready, "degraded but ready");
        assert_eq!(m.workers_healthy, 1);
        assert_eq!(m.workers_eligible, 1);
        assert_eq!(m.slots_capacity_eligible, 4);
        assert_eq!(m.slots_live_total, 2);
        assert_eq!(m.slots_live_eligible, 1);
        assert_eq!(m.slots_live_noneligible, 1);
        assert_eq!(m.slots_available_for_admission, 3);
        drop((a, b));
    }

    #[test]
    fn all_saturated_health_readiness() {
        // Phase 5 acceptance (B1): all healthy workers saturated
        // => fleet_ready true, admission typed Saturated.
        let c = AdmissionCoordinator::with_capacities(
            2,
            100,
            DrainConfig::default(),
            RestartConfig::default(),
            vec![1, 1],
        );
        let a = c.admit(1).unwrap();
        let b = c.admit(2).unwrap();
        let m = c.metrics_snapshot();
        assert_eq!(m.workers_saturated, 2);
        assert_eq!(m.workers_healthy, 2);
        assert_eq!(m.workers_eligible, 0);
        assert!(m.fleet_ready, "saturation is load, not health");
        assert!(!m.admission_allowed);
        assert_eq!(m.slots_available_for_admission, 0);
        assert_eq!(c.admit(3).err(), Some(AdmissionRejection::Saturated));
        // Already-admitted queued work still starts saturated.
        assert_eq!(a.start(), Ok(()));
        assert_eq!(c.metrics_snapshot().rejections[3], 1);
        drop((a, b));
    }

    #[test]
    fn saturation_hysteresis_driven_by_load() {
        // Phase 5: enter Saturated at capacity, leave only at
        // floor(0.8*cap); transitions counted.
        let c = AdmissionCoordinator::with_capacities(
            1,
            100,
            DrainConfig::default(),
            RestartConfig::default(),
            vec![5],
        );
        let mut held = Vec::new();
        for i in 0..5 {
            held.push(c.admit(i).unwrap());
        }
        assert_eq!(c.worker_state(0), Some(WorkerState::Saturated));
        // Drop one: load 4 = floor(0.8*5) -> Ready again.
        drop(held.pop());
        let m = c.metrics_snapshot();
        assert_eq!(m.workers[0].state, WorkerState::Ready);
        assert_eq!(m.saturation_transitions, 2);
        drop(held);
    }

    #[test]
    fn quarantine_events_count_transitions_not_repeats() {
        let c = AdmissionCoordinator::new(2, 100);
        assert_eq!(c.metrics_snapshot().quarantine_events, 0);
        c.quarantine(0);
        c.quarantine(0);
        assert_eq!(c.metrics_snapshot().quarantine_events, 1);
        c.quarantine(1);
        let m = c.metrics_snapshot();
        assert_eq!(m.quarantine_events, 2);
        assert_eq!(m.workers_quarantined, 2);
    }

    #[test]
    fn retired_generation_live_is_not_current_population() {
        // Dot P2-1: replacement with outstanding predecessor
        // work — current numerator/denominator share one
        // population, retired committed reported separately.
        let c = AdmissionCoordinator::with_capacities(
            2,
            100,
            DrainConfig::default(),
            RestartConfig::default(),
            vec![4, 4],
        );
        let a = c.admit(1).unwrap(); // worker 0, generation 0
        let b = c.admit(2).unwrap(); // worker 1
        a.start().unwrap();
        b.start().unwrap();
        c.quarantine_at(0, 0);
        let ticket = c.begin_replacement_at(0, 0).unwrap();
        let identity = c.complete_replacement_at(ticket, full_proof(), 10).unwrap();
        assert_eq!(identity.generation, 1);
        let m = c.metrics_snapshot();
        assert_eq!(m.slots_capacity_total, 8, "current capacity only");
        assert_eq!(m.slots_live_total, 1, "only worker 1 is current live");
        assert_eq!(m.slots_live_eligible, 1);
        assert_eq!(m.slots_live_noneligible, 0);
        assert_eq!(m.slots_live_retired, 1, "predecessor unit separate");
        assert_eq!(m.queue_pending_retired, 0, "predecessor had started");
        assert_eq!(m.workers[0].slots_live, 0, "successor starts clean");
        assert_eq!(
            m.slots_available_for_admission, 7,
            "retired unit does not consume current headroom"
        );
        // Teardown: predecessor ack drains the retired count.
        a.acknowledge_terminal();
        let m = c.metrics_snapshot();
        assert_eq!(m.slots_live_retired, 0);
        assert_eq!(m.slots_live_total, 1);
        drop(b);
    }

    #[test]
    fn unknown_capacity_never_falsifies_known_headroom() {
        // Dot P2-2 mixed fleet: configured worker idle,
        // unknown-capacity worker busy — known headroom stays.
        let c = AdmissionCoordinator::with_capacities(
            2,
            100,
            DrainConfig::default(),
            RestartConfig::default(),
            vec![4, 0],
        );
        let mut unknown_held = Vec::new();
        for i in 0..8u64 {
            let admission = c.admit(i).unwrap();
            if admission.worker_index() == 0 {
                admission.start().unwrap();
                admission.acknowledge_terminal();
            } else {
                unknown_held.push(admission);
            }
        }
        assert_eq!(unknown_held.len(), 4);
        let m = c.metrics_snapshot();
        assert_eq!(m.slots_capacity_eligible, 4, "known capacity only");
        assert_eq!(m.slots_live_eligible_known_capacity, 0);
        assert_eq!(m.slots_live_eligible_unknown_capacity, 4);
        assert_eq!(m.workers_eligible_unknown_capacity, 1);
        assert!(m.admission_capacity_unknown);
        assert_eq!(
            m.slots_available_for_admission, 4,
            "unknown live must not zero known headroom"
        );
        assert!(!m.workers[1].capacity_known);
        assert!(m.workers[0].capacity_known);
        drop(unknown_held);

        // All-unknown fleet: zero KNOWN headroom is flagged
        // unknown, never presented as no headroom; admission
        // still works on Ready slots.
        let c = AdmissionCoordinator::new(2, 100);
        let held: Vec<_> = (0..3u64).map(|i| c.admit(i).unwrap()).collect();
        let m = c.metrics_snapshot();
        assert_eq!(m.slots_capacity_eligible, 0);
        assert_eq!(m.slots_live_eligible_unknown_capacity, 3);
        assert_eq!(m.slots_available_for_admission, 0, "known headroom");
        assert!(m.admission_capacity_unknown, "but total is unknown");
        assert!(m.admission_allowed && m.fleet_ready);
        assert!(c.admit(99).is_ok(), "unknown capacity still admits");
        drop(held);

        // Dot P2: at a FULL hard physical bound the unknown
        // flag must not overstate headroom — true available is
        // exactly the known figure (zero), admission refuses
        // PhysicalCapacity.
        let c = AdmissionCoordinator::new(1, 1);
        let held = c.admit(0).unwrap();
        let m = c.metrics_snapshot();
        assert_eq!(m.workers_eligible_unknown_capacity, 1);
        assert_eq!(m.aggregate_physical_headroom, 0);
        assert_eq!(m.slots_available_for_admission, 0);
        assert!(
            !m.admission_capacity_unknown,
            "bound full: no headroom beyond the known figure"
        );
        assert_eq!(c.admit(1).err(), Some(AdmissionRejection::PhysicalCapacity));
        drop(held);

        // Draining view: admission shut, flag false even with
        // unknown capacity and physical room.
        let c = AdmissionCoordinator::new(1, 100);
        c.begin_drain();
        let m = c.metrics_snapshot();
        assert!(m.draining);
        assert_eq!(m.slots_available_for_admission, 0);
        assert!(!m.admission_capacity_unknown);
    }

    #[test]
    fn load_counters_exact_and_bounded_under_load() {
        // Dot P2-3: incremental per-generation counters stay
        // exact under reservation/start/ack/drop churn, and
        // counter state is bounded by generations with
        // outstanding work — admission/gates/metrics never scan
        // records (structural bound, no timing assertion).
        let c = AdmissionCoordinator::with_capacities(
            4,
            100_000,
            DrainConfig::default(),
            RestartConfig::default(),
            vec![1_000, 1_000, 1_000, 1_000],
        );
        let mut held: Vec<Option<Admission>> =
            (0..512u64).map(|i| Some(c.admit(i).unwrap())).collect();
        for admission in held.iter().take(256) {
            admission.as_ref().unwrap().start().unwrap();
        }
        for slot in held.iter_mut().take(128) {
            slot.take().unwrap().acknowledge_terminal();
        }
        for slot in held.iter_mut().skip(256).take(64) {
            drop(slot.take().unwrap()); // reserved drop unwinds
        }
        let m = c.metrics_snapshot();
        assert_eq!(m.slots_live_total, 320);
        assert_eq!(m.queue_pending_total, 192);
        assert_eq!(m.slots_live_retired, 0);
        assert_eq!(
            c.inner.lock().unwrap().generation_load.len(),
            4,
            "one counter per current generation, not per record"
        );
        // Duplicate ack / late transitions never double-count.
        for slot in held.iter_mut() {
            if let Some(admission) = slot.take() {
                admission.acknowledge_terminal();
                admission.acknowledge_terminal();
            }
        }
        let m = c.metrics_snapshot();
        assert_eq!(m.slots_live_total, 0);
        assert_eq!(m.queue_pending_total, 0);
        assert_eq!(
            c.inner.lock().unwrap().generation_load.len(),
            0,
            "drained counters are removed, history does not accrue"
        );
    }

    #[test]
    fn metrics_observation_does_not_prune_attempt_retention() {
        // Dot P3-1: a far-future injectable-clock observation
        // counts attempts out of window for that snapshot only;
        // retention survives for an earlier-instant decision.
        let c = AdmissionCoordinator::new(1, 100);
        c.quarantine_at(0, 0);
        let ticket = c.begin_replacement_at(0, 0).unwrap();
        c.complete_replacement_at(ticket, full_proof(), 0).unwrap();
        let far = c.metrics_snapshot_at(10_000_000);
        assert_eq!(far.workers[0].attempts_in_window, 0);
        let near = c.metrics_snapshot_at(1_000);
        assert_eq!(
            near.workers[0].attempts_in_window, 1,
            "observation must not destroy retention"
        );
        let far = c.replacement_snapshot_at(0, 10_000_000).unwrap();
        assert_eq!(far.attempts_in_window, 0);
        let near = c.replacement_snapshot_at(0, 1_000).unwrap();
        assert_eq!(near.attempts_in_window, 1);
        assert_eq!(
            near.budget_remaining,
            RestartConfig::default().per_slot_budget - 1
        );
    }

    #[test]
    fn metrics_zero_fleet_no_nan_population() {
        let c = AdmissionCoordinator::new(0, 0);
        let m = c.metrics_snapshot();
        assert_eq!(m.workers_total, 0);
        assert!(!m.fleet_ready);
        assert_eq!(m.slots_available_for_admission, 0);
        assert_eq!(m.aggregate_physical_headroom, 0);
    }
}
