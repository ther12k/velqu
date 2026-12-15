//! Worker fleet reliability primitives (Packet 2 Phase 1, #1423).
//!
//! Spec: `docs/specs/worker-fleet-reliability.md` (D3 approved,
//! Astra 99/98). Phase 1 lands the contract primitives only: the
//! per-worker state machine, generation-fenced identity, terminal
//! CAS settle-once, and invocation ownership binding. Admission over
//! the eligible set, the physical reservation ledger, shutdown /
//! shared-integrity latch, and replacement/backoff are Phases 2-4
//! and deliberately NOT implemented here; nothing in this module
//! changes serving admission behavior by itself. Phase 2 adds
//! the atomic AdmissionCoordinator + physical ledger below.

use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Mutex;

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

struct CoordinatorInner {
    slots: Vec<std::sync::Arc<WorkerSlot>>,
    cursor: usize,
    draining: bool,
    shared_integrity_latched: bool,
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
}

impl AdmissionCoordinator {
    /// Fleet of `worker_count` initialized (Ready, generation 0)
    /// workers with aggregate physical bound `bound`. A zero bound
    /// admits nothing (fail-closed, physical-capacity).
    pub fn new(worker_count: usize, bound: u64) -> Self {
        let slots = (0..worker_count)
            .map(|i| {
                let slot = WorkerSlot::new(i);
                let _ = slot.apply(WorkerEvent::InitOk);
                std::sync::Arc::new(slot)
            })
            .collect();
        AdmissionCoordinator {
            inner: std::sync::Arc::new(Mutex::new(CoordinatorInner {
                slots,
                cursor: 0,
                draining: false,
                shared_integrity_latched: false,
                live: 0,
                reserved: 0,
                bound,
                rejections: [0; 6],
                pending_terminal_acks: std::collections::HashMap::new(),
                next_admission_id: 1,
            })),
        }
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
        let g = self.inner.lock().unwrap();
        fleet_gates(g.states(), g.draining, g.shared_integrity_latched)
    }

    pub fn ledger(&self) -> LedgerSnapshot {
        self.inner.lock().unwrap().ledger()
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
        if g.pending_terminal_acks.remove(&admission_id).is_some() {
            g.live = g.live.saturating_sub(1);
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
        let g = self.inner.lock().unwrap();
        match g.slots.get(idx) {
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
        let g = self.inner.lock().unwrap();
        let slot = g.slots.get(idx)?;
        if matches!(slot.state(), WorkerState::Ready | WorkerState::Saturated) {
            let _ = slot.apply(WorkerEvent::QuarantineFault);
        }
        Some(slot.state())
    }

    pub fn set_draining(&self, draining: bool) {
        self.inner.lock().unwrap().draining = draining;
    }

    pub fn set_shared_integrity_latched(&self, latched: bool) {
        self.inner.lock().unwrap().shared_integrity_latched = latched;
    }

    /// Apply externally-observed gate signals (engine poison
    /// flags, runtime drain) to coordinator state. Caller must
    /// already hold the coordinator lock: applying the snapshot
    /// and the admission/start decision it feeds are one
    /// linearization point.
    ///
    /// Sampled-flag contract: `quarantined`/`draining` are a
    /// snapshot the caller sampled BEFORE acquiring the
    /// coordinator lock; they are not re-read under the lock.
    /// A poison/drain flip that happens after sampling is
    /// therefore NOT guaranteed visible to this decision (it is
    /// observed by the next sync/admission/start, and drain
    /// additionally latches via `set_draining` from the shutdown
    /// task). What IS guaranteed: a flip present in the sampled
    /// snapshot can never slip between sync and decision.
    fn apply_gates_locked(g: &mut CoordinatorInner, draining: bool, quarantined: &[bool]) {
        for (i, slot) in g.slots.iter().enumerate() {
            if quarantined.get(i).copied().unwrap_or(false)
                && matches!(slot.state(), WorkerState::Ready | WorkerState::Saturated)
            {
                let _ = slot.apply(WorkerEvent::QuarantineFault);
            }
        }
        if draining {
            g.draining = true;
        }
    }

    /// Admit with gate sync linearized into the same lock
    /// acquisition as the admission decision (runtime dispatch
    /// path). Equivalent to syncing quarantine/drain and then
    /// `admit`, minus the interleaving window between them.
    /// `draining`/`quarantined` are caller-sampled (see
    /// sampled-flag contract on `apply_gates_locked`).
    pub fn admit_with_gates(
        &self,
        invocation_id: u64,
        draining: bool,
        quarantined: &[bool],
    ) -> Result<Admission, AdmissionRejection> {
        let mut g = self.inner.lock().unwrap();
        Self::apply_gates_locked(&mut g, draining, quarantined);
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
        let states = g.states();
        let healthy = states.iter().filter(|s| s.is_healthy()).count();
        let eligible: Vec<usize> = states
            .iter()
            .enumerate()
            .filter(|(_, s)| s.is_admission_eligible())
            .map(|(i, _)| i)
            .collect();
        let rejection = if g.shared_integrity_latched {
            Some(AdmissionRejection::SharedIntegrity)
        } else if g.draining {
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
        Ok(Admission {
            admission_id,
            owner,
            inner: std::sync::Arc::clone(&self.inner),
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
        self.start_with_gates(false, &[])
    }

    /// Start with gate sync linearized into the same lock
    /// acquisition as revalidation (runtime dispatch path):
    /// the caller-sampled quarantine/drain snapshot (sampled
    /// before this lock; a flip after sampling is observed by
    /// the next decision, not guaranteed here — see
    /// sampled-flag contract on `apply_gates_locked`) is
    /// applied and the Queued -> Running decision taken
    /// atomically, so no flip present in the snapshot can
    /// interleave between sync and start. Linearization contract vs shutdown:
    /// either this lock acquisition precedes `set_draining`
    /// (start succeeds; the invocation is in-flight work the
    /// drain then waits on) or it follows it (typed Draining,
    /// reservation unwound, never dispatched). No third
    /// outcome exists.
    pub fn start_with_gates(
        &self,
        draining: bool,
        quarantined: &[bool],
    ) -> Result<(), AdmissionRejection> {
        let mut phase = self.phase.lock().unwrap();
        if *phase != AdmissionPhase::Reserved {
            return Err(AdmissionRejection::WorkerIneligible);
        }
        let mut g = self.inner.lock().unwrap();
        AdmissionCoordinator::apply_gates_locked(&mut g, draining, quarantined);
        let (identity, state) = g
            .slots
            .get(self.owner.identity.worker_index)
            .map(|slot| slot.snapshot())
            .unwrap_or((self.owner.identity, WorkerState::Stopped));
        let rejection = if g.shared_integrity_latched {
            Some(AdmissionRejection::SharedIntegrity)
        } else if g.draining {
            Some(AdmissionRejection::Draining)
        } else if identity != self.owner.identity || !state.is_admission_eligible() {
            Some(AdmissionRejection::WorkerIneligible)
        } else {
            None
        };
        if let Some(reason) = rejection {
            g.reserved = g.reserved.saturating_sub(1);
            g.rejections[reason.index()] += 1;
            *phase = AdmissionPhase::Released;
            return Err(reason);
        }
        g.reserved = g.reserved.saturating_sub(1);
        g.live += 1;
        *phase = AdmissionPhase::Live;
        Ok(())
    }

    /// Caller is abandoning before the worker terminal ack
    /// (outer timeout): hold the live unit in the pending-ack
    /// registry instead of releasing it. Idempotent. A
    /// never-started admission just releases its reservation.
    pub fn detach_awaiting_terminal_ack(&self) {
        let mut phase = self.phase.lock().unwrap();
        let mut g = self.inner.lock().unwrap();
        match *phase {
            AdmissionPhase::Reserved => {
                g.reserved = g.reserved.saturating_sub(1);
                *phase = AdmissionPhase::Released;
            }
            AdmissionPhase::Live => {
                g.pending_terminal_acks
                    .insert(self.admission_id, self.owner);
                *phase = AdmissionPhase::AwaitingAck;
            }
            AdmissionPhase::AwaitingAck | AdmissionPhase::Released => {}
        }
    }

    /// Worker terminal ack: the worker has finished cleanup for
    /// this invocation, so its physical unit is released exactly
    /// once, from whichever phase the ack finds it. Safe to call
    /// repeatedly; a duplicate ack never double-releases.
    pub fn acknowledge_terminal(&self) {
        let mut phase = self.phase.lock().unwrap();
        let mut g = self.inner.lock().unwrap();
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
    }

    /// Alias kept for call sites that already hold the worker
    /// outcome (that outcome IS the terminal ack).
    pub fn finish(&self) {
        self.acknowledge_terminal();
    }
}

impl Drop for Admission {
    fn drop(&mut self) {
        // Never-started: release the reservation. Live: the
        // worker may still be cleaning up, so hold the unit in
        // the pending-ack registry until its terminal ack.
        self.detach_awaiting_terminal_ack();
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
        c.set_draining(true);
        assert_eq!(c.admit(2).err(), Some(R::Draining));
        c.set_shared_integrity_latched(true);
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
        c.set_draining(true);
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
        let a = c.admit(1).unwrap();
        assert_eq!(
            a.start_with_gates(false, &[true, false]),
            Err(AdmissionRejection::WorkerIneligible)
        );
        assert_eq!(c.ledger().committed(), 0, "reservation unwound");
        assert_eq!(c.worker_state(0), Some(WorkerState::Quarantined));
        let b = c.admit(2).unwrap();
        assert_eq!(b.worker_index(), 1);
        assert_eq!(b.start_with_gates(false, &[true, false]), Ok(()));
        b.acknowledge_terminal();
        // Drain in the snapshot latches and rejects typed.
        let d = c.admit(3).unwrap();
        assert_eq!(
            d.start_with_gates(true, &[false, false]),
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
                c2.set_draining(true);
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
}
