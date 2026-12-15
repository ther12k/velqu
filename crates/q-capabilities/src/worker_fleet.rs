//! Worker fleet reliability primitives (Packet 2 Phase 1, #1423).
//!
//! Spec: `docs/specs/worker-fleet-reliability.md` (D3 approved,
//! Astra 99/98). Phase 1 lands the contract primitives only: the
//! per-worker state machine, generation-fenced identity, terminal
//! CAS settle-once, and invocation ownership binding. Admission over
//! the eligible set, the physical reservation ledger, shutdown /
//! shared-integrity latch, and replacement/backoff are Phases 2-4
//! and deliberately NOT implemented here; nothing in this module
//! changes serving admission behavior by itself.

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
}
