//! Invocation-to-worker ownership tracking (M3-007-A, ADR-0036 §4).
//!
//! Every admitted invocation is bound to exactly one owning worker for
//! its entire lifetime. The registry is the routing primitive the
//! cancellation and shutdown paths (M3-007-B..D) build on: a cancel or
//! drain signal for invocation `id` goes to the worker that recorded it
//! — never to a guessed engine, never twice.
//!
//! Discipline (ADR-0036 §4, lifecycle/infrastructure shape): plain
//! host-side data behind one mutex, bounded by construction (at most
//! `capacity` live entries — the tracked set can never exceed the
//! dispatcher's total admission bound), saturating counters only, no
//! JS values, no locks held across JS execution. Shared across host
//! threads; the owning worker is an index, not a handle.

use std::collections::HashMap;
use std::sync::Mutex;

use crate::shared_handles::SharedAcrossWorkers;
use crate::worker_fleet::{InvocationOwner, TerminalOutcome, TerminalSettlement, WorkerIdentity};

/// Default live-invocation tracking capacity.
pub const DEFAULT_INVOCATION_TRACKING_CAPACITY: usize = 4_096;

/// Hard ceiling on configured tracking capacity (bounded configuration;
/// matches the dispatcher queue ceiling — tracking never becomes the
/// largest bound in the system).
pub const MAX_INVOCATION_TRACKING_CAPACITY: usize = 65_536;

/// Typed tracking violation. Closed set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackError {
    /// The registry is at its live-entry bound: the invocation was NOT
    /// tracked; the caller must fail the admission closed (this mirrors
    /// queue exhaustion — bounded memory over silent growth).
    AtCapacity { capacity: usize },
    /// A live entry already records this invocation under `worker`.
    /// Re-tracking a live id is a contract violation (one admission,
    /// one registration).
    AlreadyTracked { worker: usize },
    /// `worker` names no worker in this topology.
    UnknownWorker { worker: usize, workers: usize },
}

impl std::fmt::Display for TrackError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TrackError::AtCapacity { capacity } => {
                write!(
                    f,
                    "invocation tracking at capacity ({capacity}); admission rejected"
                )
            }
            TrackError::AlreadyTracked { worker } => {
                write!(f, "invocation already tracked by worker {worker}")
            }
            TrackError::UnknownWorker { worker, workers } => {
                write!(f, "worker {worker} out of range ({} workers)", workers)
            }
        }
    }
}

impl std::error::Error for TrackError {}

/// Fenced-settlement rejection. Closed set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettleError {
    NotTracked,
    OwnerMismatch { recorded: InvocationOwner },
}

struct OwnershipRecord {
    owner: InvocationOwner,
    settlement: TerminalSettlement,
    /// Cancel delivery claimed exactly once across every path
    /// that can request it (shutdown driver, connection-drop
    /// guard, outer-timeout notify): the first claim wins and
    /// delivers; later paths observe the claim and must not
    /// re-deliver cancel to the engine.
    cancel_claimed: bool,
    /// Dispatch gate (Dot P2): set exactly once when the host
    /// commits to enqueueing the invocation to the engine,
    /// under the engine lock. A cancel claimed before dispatch
    /// is durable in this record: `begin_dispatch` then refuses
    /// forever, so the invocation is never enqueued after its
    /// single cancel delivery was already spent on a worker
    /// that had no pending record for it.
    dispatched: bool,
}

struct OwnershipInner {
    /// invocation id -> generation-fenced owner + terminal CAS cell.
    /// Bounded by `capacity`.
    owners: HashMap<u64, OwnershipRecord>,
    registered: u64,
    settled: u64,
    rejected_at_capacity: u64,
    rejected_duplicate: u64,
    rejected_unknown_worker: u64,
}

/// Bounded registry binding each live invocation to its owning worker
/// (M3-007-A). The registry is the single source of truth for "which
/// worker owns invocation X": admission records the binding exactly
/// once, the terminal transition (response delivered OR cancellation
/// routed) settles it exactly once, and a settled id can never be
/// settled or cancelled again.
pub struct InvocationOwnership {
    workers: usize,
    capacity: usize,
    inner: Mutex<OwnershipInner>,
}

impl SharedAcrossWorkers for InvocationOwnership {}

impl InvocationOwnership {
    /// Registry for a `workers`-worker topology with a live-entry bound
    /// of `capacity` (clamped to `1..=MAX_INVOCATION_TRACKING_CAPACITY`).
    pub fn with_workers(workers: usize, capacity: usize) -> Self {
        assert!(workers >= 1, "a topology needs at least one worker");
        InvocationOwnership {
            workers,
            capacity: capacity.clamp(1, MAX_INVOCATION_TRACKING_CAPACITY),
            inner: Mutex::new(OwnershipInner {
                owners: HashMap::new(),
                registered: 0,
                settled: 0,
                rejected_at_capacity: 0,
                rejected_duplicate: 0,
                rejected_unknown_worker: 0,
            }),
        }
    }

    /// Registry with the default tracking capacity.
    pub fn new(workers: usize) -> Self {
        Self::with_workers(workers, DEFAULT_INVOCATION_TRACKING_CAPACITY)
    }

    /// Worker count of the topology this registry tracks.
    pub fn workers(&self) -> usize {
        self.workers
    }

    /// Live-entry bound.
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Record that invocation `id` is owned by `worker`. Called once at
    /// admission, before the job reaches the worker. Typed rejection —
    /// never a block, never silent growth.
    pub fn track(&self, id: u64, worker: usize) -> Result<(), TrackError> {
        self.track_owned(InvocationOwner {
            identity: WorkerIdentity {
                worker_index: worker,
                generation: 0,
            },
            invocation_id: id,
        })
    }

    /// Record a generation-fenced ownership binding (Packet 2
    /// Phase 1, spec B4). Same bounds as `track`.
    pub fn track_owned(&self, owner: InvocationOwner) -> Result<(), TrackError> {
        let worker = owner.identity.worker_index;
        let id = owner.invocation_id;
        if worker >= self.workers {
            let err = TrackError::UnknownWorker {
                worker,
                workers: self.workers,
            };
            let mut g = self.inner.lock().unwrap();
            g.rejected_unknown_worker = g.rejected_unknown_worker.saturating_add(1);
            return Err(err);
        }
        let mut g = self.inner.lock().unwrap();
        if let Some(existing) = g.owners.get(&id) {
            let existing_worker = existing.owner.identity.worker_index;
            g.rejected_duplicate = g.rejected_duplicate.saturating_add(1);
            return Err(TrackError::AlreadyTracked {
                worker: existing_worker,
            });
        }
        if g.owners.len() >= self.capacity {
            g.rejected_at_capacity = g.rejected_at_capacity.saturating_add(1);
            return Err(TrackError::AtCapacity {
                capacity: self.capacity,
            });
        }
        g.owners.insert(
            id,
            OwnershipRecord {
                owner,
                settlement: TerminalSettlement::new(),
                cancel_claimed: false,
                dispatched: false,
            },
        );
        g.registered = g.registered.saturating_add(1);
        Ok(())
    }

    /// Owning worker of `id`, if live. The cancel-route lookup: a
    /// cancellation for `id` is delivered to exactly this worker.
    pub fn owner_of(&self, id: u64) -> Option<usize> {
        self.inner
            .lock()
            .unwrap()
            .owners
            .get(&id)
            .map(|r| r.owner.identity.worker_index)
    }

    /// Full generation-fenced owner of `id`, if live.
    pub fn owner_record_of(&self, id: u64) -> Option<InvocationOwner> {
        self.inner.lock().unwrap().owners.get(&id).map(|r| r.owner)
    }

    /// Terminal CAS settlement (spec P1.7): removes the binding and
    /// commits `outcome` exactly once. `Some((owner, outcome))` for
    /// the single winner; a racing second settlement observes `None`
    /// and cannot overturn the linearized outcome.
    pub fn settle_terminal(
        &self,
        id: u64,
        outcome: TerminalOutcome,
    ) -> Option<(InvocationOwner, TerminalOutcome)> {
        let mut g = self.inner.lock().unwrap();
        let record = g.owners.remove(&id)?;
        let committed = record
            .settlement
            .try_settle(outcome)
            .expect("record removed under lock settles exactly once");
        g.settled = g.settled.saturating_add(1);
        Some((record.owner, committed))
    }

    /// Fenced settlement: only the recorded generation may settle
    /// its invocation. A stale generation attempting to settle a
    /// replacement's invocation is rejected and the binding survives
    /// (spec B4).
    pub fn settle_terminal_as(
        &self,
        owner: InvocationOwner,
        outcome: TerminalOutcome,
    ) -> Result<(InvocationOwner, TerminalOutcome), SettleError> {
        let mut g = self.inner.lock().unwrap();
        match g.owners.get(&owner.invocation_id) {
            None => Err(SettleError::NotTracked),
            Some(record) if record.owner != owner => Err(SettleError::OwnerMismatch {
                recorded: record.owner,
            }),
            Some(_) => {
                let record = g.owners.remove(&owner.invocation_id).unwrap();
                let committed = record
                    .settlement
                    .try_settle(outcome)
                    .expect("record removed under lock settles exactly once");
                g.settled = g.settled.saturating_add(1);
                Ok((record.owner, committed))
            }
        }
    }

    /// Perform the terminal transition for `id`: remove the binding and
    /// return its owning worker. `Some(owner)` exactly once — a second
    /// settlement (or a cancel arriving after settlement) observes
    /// `None` and must not re-deliver. This is the exactly-once gate
    /// for cancellation and shutdown reporting.
    pub fn settle(&self, id: u64) -> Option<usize> {
        let mut g = self.inner.lock().unwrap();
        let record = g.owners.remove(&id)?;
        let _ = record.settlement.try_settle(TerminalOutcome::Failure);
        g.settled = g.settled.saturating_add(1);
        Some(record.owner.identity.worker_index)
    }

    /// Claim the single cancel delivery for `id`: `Some(worker)`
    /// for the first claim on a live binding, `None` if cancel
    /// was already claimed or the binding is settled/unknown.
    /// Callers deliver cancel only on `Some` — this is the
    /// exactly-once gate shared by the shutdown driver, the
    /// connection-drop guard, and the outer-timeout notify, so
    /// no interleaving delivers cancel twice. A claim consumed
    /// by a path that then loses the terminal settlement race
    /// is harmless: the outcome already linearized and no
    /// cancel is owed.
    pub fn claim_cancel(&self, id: u64) -> Option<usize> {
        let mut g = self.inner.lock().unwrap();
        let record = g.owners.get_mut(&id)?;
        if record.cancel_claimed {
            return None;
        }
        record.cancel_claimed = true;
        Some(record.owner.identity.worker_index)
    }

    /// `claim_cancel` fenced to the expected owning worker: a
    /// snapshot taken before an id was settled and re-tracked to
    /// a different worker must not consume the new binding's
    /// claim. Mismatch returns `None` and leaves the claim live.
    pub fn claim_cancel_on(&self, id: u64, worker: usize) -> bool {
        let mut g = self.inner.lock().unwrap();
        match g.owners.get_mut(&id) {
            Some(record)
                if record.owner.identity.worker_index == worker && !record.cancel_claimed =>
            {
                record.cancel_claimed = true;
                true
            }
            _ => false,
        }
    }

    /// Generation-fenced `claim_cancel`: only the recorded owner
    /// may claim; a stale generation gets `None` and the live
    /// binding's claim survives for its real owner.
    pub fn claim_cancel_as(&self, owner: InvocationOwner) -> bool {
        let mut g = self.inner.lock().unwrap();
        match g.owners.get_mut(&owner.invocation_id) {
            Some(record) if record.owner == owner && !record.cancel_claimed => {
                record.cancel_claimed = true;
                true
            }
            _ => false,
        }
    }

    /// Claim + publish as ONE linearization (Dot P2): the
    /// winning claim invokes `publish` while still holding the
    /// registry lock, so no other claimant — in particular the
    /// shared-integrity latch sweep, which must not skip a
    /// claimed-but-unpublished cancel and then let a reopen +
    /// fresh clear/invoke overtake it in the worker FIFO — can
    /// observe the claim before the cancel is enqueued. A
    /// claimant that claims first and publishes later (after
    /// coordinator settlement, say) leaves exactly that window:
    /// the sweep sees the claim consumed, skips delivery, and
    /// the delayed cancel queues behind fresh work whose clear
    /// already erased the latch interrupt while the old async
    /// work was still alive. `publish` must be bounded and
    /// non-blocking (an unbounded-channel send) and must not
    /// re-enter this registry; it runs only when the claim
    /// wins. Worker-fenced like `claim_cancel_on`.
    pub fn claim_cancel_on_and_publish(
        &self,
        id: u64,
        worker: usize,
        publish: impl FnOnce(),
    ) -> bool {
        let mut g = self.inner.lock().unwrap();
        match g.owners.get_mut(&id) {
            Some(record)
                if record.owner.identity.worker_index == worker && !record.cancel_claimed =>
            {
                record.cancel_claimed = true;
                publish();
                true
            }
            _ => false,
        }
    }

    /// `claim_cancel_on_and_publish` fenced to the recorded
    /// owner (connection-drop guard / outer-timeout notify):
    /// claim and cancel enqueue are indivisible, so a latch
    /// sweep racing this claimant either wins both or observes
    /// the cancel already in the worker FIFO ahead of any
    /// post-reopen clear. Same `publish` contract.
    pub fn claim_cancel_as_and_publish(
        &self,
        owner: InvocationOwner,
        publish: impl FnOnce(),
    ) -> bool {
        let mut g = self.inner.lock().unwrap();
        match g.owners.get_mut(&owner.invocation_id) {
            Some(record) if record.owner == owner && !record.cancel_claimed => {
                record.cancel_claimed = true;
                publish();
                true
            }
            _ => false,
        }
    }

    /// Commit to dispatching `owner`'s invocation to the engine.
    /// The caller must hold the owning engine's lock and enqueue
    /// the invocation before releasing it: the shutdown driver
    /// claims cancel only under that same lock, so claim and
    /// dispatch linearize — either the claim landed first and
    /// this returns `false` (the invocation must NOT be
    /// enqueued; its cancel was already delivered to a worker
    /// with no pending record), or dispatch commits first and
    /// a later claim delivers cancel to a worker that will
    /// observe the queued invocation ahead of it. Double
    /// dispatch and stale-owner dispatch also return `false`.
    pub fn begin_dispatch(&self, owner: InvocationOwner) -> bool {
        let mut g = self.inner.lock().unwrap();
        match g.owners.get_mut(&owner.invocation_id) {
            Some(record)
                if record.owner == owner && !record.cancel_claimed && !record.dispatched =>
            {
                record.dispatched = true;
                true
            }
            _ => false,
        }
    }

    /// Live (tracked, unsettled) invocations.
    pub fn pending(&self) -> usize {
        self.inner.lock().unwrap().owners.len()
    }

    /// Live invocations owned by `worker` (drain paths enumerate what
    /// they must settle or abort; M3-007-B..D).
    pub fn pending_of_worker(&self, worker: usize) -> usize {
        self.inner
            .lock()
            .unwrap()
            .owners
            .values()
            .filter(|r| r.owner.identity.worker_index == worker)
            .count()
    }

    /// Ids of live invocations owned by `worker`, ascending (drain
    /// enumeration is deterministic; bounded by `capacity`).
    pub fn invocations_of_worker(&self, worker: usize) -> Vec<u64> {
        let g = self.inner.lock().unwrap();
        let mut ids: Vec<u64> = g
            .owners
            .iter()
            .filter(|(_, r)| r.owner.identity.worker_index == worker)
            .map(|(&id, _)| id)
            .collect();
        ids.sort_unstable();
        ids
    }

    /// Every live binding as `(id, worker)`, ascending by id (shutdown
    /// audit enumerates the exact orphan set if any).
    pub fn snapshot(&self) -> Vec<(u64, usize)> {
        let g = self.inner.lock().unwrap();
        let mut all: Vec<(u64, usize)> = g
            .owners
            .iter()
            .map(|(&id, r)| (id, r.owner.identity.worker_index))
            .collect();
        all.sort_unstable();
        all
    }

    /// Every live binding as its full generation-fenced owner,
    /// ascending by invocation id (Phase 4 Dot P2: cancel /
    /// interrupt routing must address the owning generation,
    /// not just the slot's current engine after a replacement).
    pub fn snapshot_owners(&self) -> Vec<InvocationOwner> {
        let g = self.inner.lock().unwrap();
        let mut all: Vec<InvocationOwner> = g.owners.values().map(|r| r.owner).collect();
        all.sort_unstable_by_key(|o| o.invocation_id);
        all
    }

    /// Redacted observability snapshot: counters only, no invocation
    /// ids. `registered - settled == pending` holds between calls.
    pub fn stats(&self) -> InvocationOwnershipStats {
        let g = self.inner.lock().unwrap();
        InvocationOwnershipStats {
            workers: self.workers,
            capacity: self.capacity,
            pending: g.owners.len(),
            registered: g.registered,
            settled: g.settled,
            rejected_at_capacity: g.rejected_at_capacity,
            rejected_duplicate: g.rejected_duplicate,
            rejected_unknown_worker: g.rejected_unknown_worker,
        }
    }
}

/// Redacted ownership counters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvocationOwnershipStats {
    pub workers: usize,
    pub capacity: usize,
    pub pending: usize,
    pub registered: u64,
    pub settled: u64,
    pub rejected_at_capacity: u64,
    pub rejected_duplicate: u64,
    pub rejected_unknown_worker: u64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn capacity_is_bounded_and_clamped() {
        assert_eq!(
            InvocationOwnership::new(2).capacity(),
            DEFAULT_INVOCATION_TRACKING_CAPACITY
        );
        assert_eq!(InvocationOwnership::with_workers(2, 8).capacity(), 8);
        assert_eq!(
            InvocationOwnership::with_workers(2, MAX_INVOCATION_TRACKING_CAPACITY * 10).capacity(),
            MAX_INVOCATION_TRACKING_CAPACITY
        );
        assert_eq!(InvocationOwnership::with_workers(2, 0).capacity(), 1);
        assert_eq!(InvocationOwnership::new(3).workers(), 3);
    }

    #[test]
    fn track_and_settle_round_trip_records_the_owner() {
        let reg = InvocationOwnership::new(2);
        assert!(reg.track(1, 0).is_ok());
        assert!(reg.track(2, 1).is_ok());
        assert_eq!(reg.owner_of(1), Some(0), "cancel routes to the recorder");
        assert_eq!(reg.owner_of(2), Some(1));
        assert_eq!(reg.pending(), 2);
        // Terminal transition returns the owner exactly once.
        assert_eq!(reg.settle(1), Some(0));
        assert_eq!(reg.owner_of(1), None, "settled id has no owner");
        assert_eq!(reg.settle(1), None, "second settle is a no-op");
        assert_eq!(reg.pending(), 1);
    }

    #[test]
    fn unknown_worker_is_typed_and_counted() {
        let reg = InvocationOwnership::new(2);
        let err = reg.track(1, 2).unwrap_err();
        assert_eq!(
            err,
            TrackError::UnknownWorker {
                worker: 2,
                workers: 2
            }
        );
        assert!(err.to_string().contains("out of range"));
        assert_eq!(reg.owner_of(1), None, "nothing tracked on rejection");
        assert_eq!(reg.stats().rejected_unknown_worker, 1);
    }

    #[test]
    fn duplicate_track_is_typed_and_names_the_existing_owner() {
        let reg = InvocationOwnership::new(2);
        reg.track(7, 1).unwrap();
        let err = reg.track(7, 0).unwrap_err();
        assert_eq!(err, TrackError::AlreadyTracked { worker: 1 });
        assert_eq!(
            reg.owner_of(7),
            Some(1),
            "original binding survives the duplicate attempt"
        );
        let stats = reg.stats();
        assert_eq!(stats.rejected_duplicate, 1);
        assert_eq!(stats.registered, 1, "duplicate never inflates registered");
    }

    #[test]
    fn tracking_is_bounded_and_rejects_closed() {
        let reg = InvocationOwnership::with_workers(1, 2);
        reg.track(1, 0).unwrap();
        reg.track(2, 0).unwrap();
        let err = reg.track(3, 0).unwrap_err();
        assert_eq!(err, TrackError::AtCapacity { capacity: 2 });
        assert!(err.to_string().contains("at capacity"));
        assert_eq!(reg.stats().rejected_at_capacity, 1);
        // Settling frees the bound slot: bounded memory, reusable.
        reg.settle(1).unwrap();
        assert!(reg.track(3, 0).is_ok());
    }

    #[test]
    fn per_worker_enumeration_is_deterministic_and_bounded() {
        let reg = InvocationOwnership::with_workers(3, 16);
        for id in 5u64..8 {
            reg.track(id, 0).unwrap();
        }
        for id in 1u64..4 {
            reg.track(id, 2).unwrap();
        }
        assert_eq!(reg.pending_of_worker(0), 3);
        assert_eq!(reg.pending_of_worker(1), 0);
        assert_eq!(reg.pending_of_worker(2), 3);
        assert_eq!(reg.invocations_of_worker(0), [5, 6, 7], "ascending ids");
        assert_eq!(reg.invocations_of_worker(2), [1, 2, 3]);
        assert_eq!(
            reg.snapshot(),
            [(1, 2), (2, 2), (3, 2), (5, 0), (6, 0), (7, 0)],
            "whole-fleet audit, ascending by id"
        );
    }

    #[test]
    fn stats_balance_registered_settled_pending() {
        let reg = InvocationOwnership::new(2);
        for id in 1u64..=10 {
            reg.track(id, (id % 2) as usize).unwrap();
        }
        for id in 1u64..=6 {
            reg.settle(id).unwrap();
        }
        let s = reg.stats();
        assert_eq!(
            (s.registered, s.settled, s.pending),
            (10, 6, 4),
            "registered - settled == pending"
        );
        assert_eq!(s.workers, 2);
        assert_eq!(s.capacity, DEFAULT_INVOCATION_TRACKING_CAPACITY);
        // Redaction: no invocation ids in the debug output.
        let dbg = format!("{s:?}");
        for id in 7u64..=10 {
            assert!(!dbg.contains(&format!("id{id}")));
        }
    }

    #[test]
    fn settle_is_the_exactly_once_gate_for_cancel_routing() {
        // The M3-007 guard shape: first terminal transition (here the
        // cancel guard) consumes the binding; a racing second transition
        // observes None and never re-cancels.
        let reg = Arc::new(InvocationOwnership::new(2));
        reg.track(42, 1).unwrap();
        let (first, second) = (reg.clone(), reg.clone());
        let h1 = std::thread::spawn(move || first.settle(42));
        let h2 = std::thread::spawn(move || second.settle(42));
        let results = [h1.join().unwrap(), h2.join().unwrap()];
        assert_eq!(
            results.iter().filter(|r| r.is_some()).count(),
            1,
            "exactly one transition wins: {results:?}"
        );
        assert_eq!(results.iter().find_map(|r| *r), Some(1));
        assert_eq!(reg.stats().settled, 1);
        assert_eq!(reg.pending(), 0);
    }

    #[test]
    fn cancel_claim_is_exactly_once_across_paths() {
        // Driver claims first: the drop guard's later claim must
        // not re-deliver. Settlement removes the binding, so a
        // post-settle claim also fails; a re-tracked id (new
        // admission) starts with a fresh claim.
        let reg = InvocationOwnership::new(2);
        reg.track(7, 1).unwrap();
        assert_eq!(reg.claim_cancel(7), Some(1), "first claim wins");
        assert_eq!(reg.claim_cancel(7), None, "second claim refused");
        assert_eq!(reg.settle(7), Some(1));
        assert_eq!(reg.claim_cancel(7), None, "settled binding unclaimable");
        reg.track(7, 0).unwrap();
        assert_eq!(reg.claim_cancel(7), Some(0), "new admission, fresh claim");
        assert_eq!(reg.claim_cancel(99), None, "unknown id unclaimable");
        // Worker-fenced claim: mismatch leaves the claim live.
        reg.track(8, 1).unwrap();
        assert!(!reg.claim_cancel_on(8, 0), "wrong worker cannot claim");
        assert!(reg.claim_cancel_on(8, 1), "recorded worker claims");
        assert!(!reg.claim_cancel_on(8, 1), "claim is exactly once");
    }

    #[test]
    fn cancel_claimed_before_dispatch_refuses_dispatch_forever() {
        // Dot P2: the driver can claim cancel in the window
        // between admission start and engine enqueue. That claim
        // must be durable: dispatch afterwards is refused, so
        // the invocation never reaches a worker whose single
        // cancel delivery was already dropped as unknown.
        let reg = InvocationOwnership::new(2);
        let owner = |id, worker| InvocationOwner {
            identity: WorkerIdentity {
                worker_index: worker,
                generation: 0,
            },
            invocation_id: id,
        };
        reg.track_owned(owner(7, 1)).unwrap();
        assert!(reg.claim_cancel_on(7, 1), "driver claims pre-dispatch");
        assert!(
            !reg.begin_dispatch(owner(7, 1)),
            "claimed-before-dispatch invocation must not enqueue"
        );
        assert!(
            !reg.begin_dispatch(owner(7, 1)),
            "refusal is durable, not one-shot"
        );
        // Dispatch-first ordering: claim afterwards still works
        // (cancel queues behind the invocation at the worker).
        reg.track_owned(owner(8, 0)).unwrap();
        assert!(reg.begin_dispatch(owner(8, 0)), "first dispatch commits");
        assert!(!reg.begin_dispatch(owner(8, 0)), "double dispatch refused");
        assert!(reg.claim_cancel_on(8, 0), "post-dispatch claim delivers");
        // Stale owner cannot dispatch another generation's work.
        reg.track_owned(owner(9, 1)).unwrap();
        let stale = InvocationOwner {
            identity: WorkerIdentity {
                worker_index: 1,
                generation: 3,
            },
            invocation_id: 9,
        };
        assert!(!reg.begin_dispatch(stale), "stale generation refused");
        assert!(reg.begin_dispatch(owner(9, 1)), "recorded owner dispatches");
    }

    #[test]
    fn claim_and_publish_is_indivisible_against_other_claimants() {
        // Dot P2: a prior claimant (drop guard) held at a
        // barrier after claiming but before enqueueing let the
        // latch sweep observe the consumed claim, skip delivery,
        // and a reopen + fresh clear/invoke overtake the delayed
        // cancel. Claim+publish must be one linearization: while
        // the winner's publish is barrier-held, a second claimant
        // cannot even observe the claim, let alone complete.
        use std::sync::atomic::{AtomicUsize, Ordering};
        let reg = Arc::new(InvocationOwnership::new(1));
        let owner = InvocationOwner {
            identity: WorkerIdentity {
                worker_index: 0,
                generation: 0,
            },
            invocation_id: 7,
        };
        reg.track_owned(owner).unwrap();
        let published = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let claimant = {
            let (reg, published, barrier) = (reg.clone(), published.clone(), barrier.clone());
            std::thread::spawn(move || {
                reg.claim_cancel_as_and_publish(owner, || {
                    // Held between claim and enqueue: the exact
                    // window Dot flagged. The registry lock is
                    // held throughout, so the sweep below cannot
                    // linearize inside it.
                    let _ = entered_tx.send(());
                    barrier.wait();
                    published.fetch_add(1, Ordering::SeqCst);
                })
            })
        };
        entered_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("prior claimant inside publish");
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let sweep = {
            let reg = reg.clone();
            std::thread::spawn(move || {
                let claimed = reg.claim_cancel_on_and_publish(7, 0, || {
                    panic!("losing claimant must never publish")
                });
                let _ = done_tx.send(claimed);
            })
        };
        // Give the sweep every chance to (incorrectly) complete
        // inside the window; it must still be blocked.
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert!(
            done_rx.try_recv().is_err(),
            "sweep observed the claim before publication completed"
        );
        assert_eq!(published.load(Ordering::SeqCst), 0);
        barrier.wait(); // release the prior claimant's publish
        assert!(claimant.join().unwrap(), "prior claimant wins");
        assert_eq!(
            published.load(Ordering::SeqCst),
            1,
            "published exactly once"
        );
        assert!(
            !done_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("sweep completes after publication"),
            "sweep claim refused after prior publication"
        );
        sweep.join().unwrap();
    }

    #[test]
    fn concurrent_admission_and_settlement_stays_consistent() {
        // 4 producer threads × 250 admissions, interleaved settlements
        // from 2 other threads. Invariant under any interleaving:
        // registered - settled == pending, and every id settles once.
        let reg = Arc::new(InvocationOwnership::with_workers(2, 2_000));
        let mut handles = Vec::new();
        for t in 0..4usize {
            let r = reg.clone();
            handles.push(std::thread::spawn(move || {
                for i in 0..250u64 {
                    r.track(t as u64 * 1_000 + i, (t + i as usize) % 2).unwrap();
                }
            }));
        }
        let settler = {
            let r = reg.clone();
            std::thread::spawn(move || {
                let mut settled = 0u64;
                for id in 0..1_000u64 {
                    if r.settle(id).is_some() {
                        settled += 1;
                    }
                }
                settled
            })
        };
        for h in handles {
            h.join().unwrap();
        }
        let settled = settler.join().unwrap();
        let s = reg.stats();
        assert_eq!(s.registered, 1_000);
        assert_eq!(s.settled, settled);
        assert_eq!(
            s.registered - s.settled,
            s.pending as u64,
            "balance invariant holds after the race"
        );
        // Whatever remains is enumerable and settles exactly once each.
        let remaining = reg.snapshot();
        assert_eq!(remaining.len(), s.pending);
        for (id, _) in remaining {
            assert!(reg.settle(id).is_some());
        }
        assert_eq!(reg.pending(), 0);
        assert_eq!(reg.stats().settled, 1_000);
    }

    #[test]
    fn no_orphan_audit_over_a_full_admit_settle_cycle() {
        // Resource invariant: after every admission reaches a terminal
        // transition, the live set is empty — no orphan invocation.
        let reg = InvocationOwnership::with_workers(3, 64);
        for id in 1u64..=200 {
            let worker = (id as usize) % 3;
            reg.track(id, worker).unwrap();
            assert_eq!(reg.settle(id), Some(worker));
        }
        let s = reg.stats();
        assert_eq!((s.registered, s.settled, s.pending), (200, 200, 0));
        assert!(reg.snapshot().is_empty());
    }
    #[test]
    fn generation_fenced_ownership_and_terminal_settlement() {
        let reg = InvocationOwnership::new(2);
        let owner = InvocationOwner {
            identity: WorkerIdentity {
                worker_index: 1,
                generation: 3,
            },
            invocation_id: 9,
        };
        reg.track_owned(owner).unwrap();
        assert_eq!(reg.owner_record_of(9), Some(owner));
        assert_eq!(reg.owner_of(9), Some(1));
        let (settled_owner, outcome) = reg.settle_terminal(9, TerminalOutcome::Success).unwrap();
        assert_eq!((settled_owner, outcome), (owner, TerminalOutcome::Success));
        // Second settlement cannot overturn the linearized outcome.
        assert_eq!(reg.settle_terminal(9, TerminalOutcome::Cancelled), None);
        assert_eq!(reg.stats().settled, 1);
    }

    #[test]
    fn stale_generation_cannot_settle_replacement_invocation() {
        let reg = InvocationOwnership::new(1);
        let replacement = InvocationOwner {
            identity: WorkerIdentity {
                worker_index: 0,
                generation: 1,
            },
            invocation_id: 5,
        };
        reg.track_owned(replacement).unwrap();
        let stale = InvocationOwner {
            identity: WorkerIdentity {
                worker_index: 0,
                generation: 0,
            },
            invocation_id: 5,
        };
        assert_eq!(
            reg.settle_terminal_as(stale, TerminalOutcome::Cancelled),
            Err(SettleError::OwnerMismatch {
                recorded: replacement
            })
        );
        assert_eq!(reg.pending(), 1, "binding survives stale settle attempt");
        assert!(reg
            .settle_terminal_as(replacement, TerminalOutcome::Success)
            .is_ok());
        assert_eq!(
            reg.settle_terminal_as(replacement, TerminalOutcome::Success),
            Err(SettleError::NotTracked)
        );
    }
}
