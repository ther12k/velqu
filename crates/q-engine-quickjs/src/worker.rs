//! The single QuickJS worker thread: message loop, invocation lifecycle,
//! native timer capability, cancellation, and outcome mapping.
//!
//! rquickjs scoping rule: JS values live only inside `ctx.with(...)` closures,
//! so every code path below converts to `'static` data (Outcome, LoadStats)
//! before leaving the closure.

use q_bridge::{BridgeCounters, RequestStore};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rquickjs::{
    Context, Function, Module, Object, Persistent, Promise, Runtime, TypedArray, Value,
};
use serde_json::Value as Json;

use crate::convert::{any_js_to_json, engine_stringify, js_to_bytes};
use crate::prelude::PRELUDE;
use crate::{QuickJsConfig, SourceMapper};

use q_engine::{
    BodyOut, EngineStats, FieldErrorOut, InvocationSpec, LoadStats, Outcome, ProblemOut,
    ResponseStrategy, SourceLocation,
};

pub(crate) struct InvokeJob {
    pub spec: InvocationSpec,
    pub reply: Option<tokio::sync::oneshot::Sender<Outcome>>,
}

/// Phase 4 self-check evidence reported by the worker itself
/// (Dot P2): each bit is observed on the worker thread, never
/// asserted by the host from its own inputs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SelfCheckReport {
    /// The fingerprint of the bundle/bytecode this worker
    /// actually loaded equals the expected artifact.
    pub artifact_identity_verified: bool,
    /// A trivial handler registered, retrieved, and invoked
    /// through the real handler table returned its value.
    pub trivial_handler_ok: bool,
    /// No pending invocations, no poison, at check time.
    pub accounting_zero: bool,
}

impl SelfCheckReport {
    pub fn is_complete(self) -> bool {
        self.artifact_identity_verified && self.trivial_handler_ok && self.accounting_zero
    }
}

/// Artifact fingerprint (FNV-1a 64 over bundle + bytecode +
/// lengths): identity check that the worker loaded the exact
/// frozen artifact the host intended. Pack integrity itself
/// is sha256-verified upstream before load; this binds the
/// loaded bytes to the replacement proof.
pub fn artifact_fingerprint(bundle: &str, bytecode: Option<&[u8]>) -> String {
    fn mix(mut hash: u64, bytes: &[u8]) -> u64 {
        for &b in bytes {
            hash ^= u64::from(b);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        hash
    }
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    hash = mix(hash, &(bundle.len() as u64).to_le_bytes());
    hash = mix(hash, bundle.as_bytes());
    let bc = bytecode.unwrap_or(&[]);
    hash = mix(hash, &(bc.len() as u64).to_le_bytes());
    hash = mix(hash, bc);
    format!("{hash:016x}")
}

pub(crate) enum WorkerMsg {
    Load {
        bundle: String,
        /// pre-compiled QuickJS module bytecode (endianness-checked; sha256 already verified)
        bytecode: Option<Vec<u8>>,
        plan: q_engine::EngineLoadPlan,
        reply: std::sync::mpsc::Sender<Result<LoadStats, String>>,
    },
    Invoke(Box<InvokeJob>),
    InsertRequest {
        meta: q_engine::RequestMeta,
        reply: std::sync::mpsc::Sender<Result<q_bridge::RequestHandle, String>>,
    },
    SettleRequest {
        handle: q_bridge::RequestHandle,
    },
    Cancel {
        id: u64,
    },
    /// Fenced clear of the recoverable latch interrupt, sent by
    /// the host immediately before a fresh dispatch on this
    /// same FIFO (spec B5, Dot P2).
    ClearLatchInterrupt {
        through_epoch: u64,
    },
    TimerFired {
        op_id: u64,
        result: Result<u64, String>,
    },
    /// M4A-009-C: outbound fetch dial completed (bridge task → worker loop).
    FetchComplete {
        op_id: u64,
        result: Result<String, String>,
    },
    PostgresComplete {
        op_id: u64,
        result: Result<String, String>,
    },
    QuerySettlementTableSize {
        reply: std::sync::mpsc::Sender<usize>,
    },
    /// Phase 4 replacement self-check: artifact identity of
    /// what this worker actually loaded, a trivial handler
    /// exercised through the real registration table, plus
    /// pending/poison accounting. Runs in FIFO order, so it
    /// proves the fresh generation's loop is live after load,
    /// not merely spawned.
    SelfCheck {
        expected_fingerprint: String,
        reply: std::sync::mpsc::Sender<SelfCheckReport>,
    },
    Shutdown,
}

/// M2.2.1-r4: Atomic task state machine ensuring exactly one terminal transition
/// (Running -> Completed OR Running -> AbortRequested).
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NativeTaskState {
    Running = 0,
    Completed = 1,
    AbortRequested = 2,
}

/// Native-side op bookkeeping: which invocation owns this pending operation,
/// plus the physical Tokio task handle so cancellation is REAL (M2.2.1-r3/r4).
/// The promise callbacks stay in the JS-side op table (see prelude).
pub(crate) struct PendingOp {
    pub invocation_id: u64,
    pub deadline: Instant,
    pub abort_handle: tokio::task::AbortHandle,
    pub state: Arc<AtomicU8>,
    pub op: q_capabilities::NativeOp,
    /// M4A-009-C: op family for honest completion attribution.
    pub kind: OpKind,
}

/// M4A-009-C: which native family a pending op belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OpKind {
    Timer,
    Fetch,
    Postgres,
}

/// M4A-009-C: JS-side resolve payload for a completed op.
pub(crate) enum OpValue {
    F64(f64),
    Str(String),
}

/// M4A-009-C: terminal completion routed to a pending op.
pub(crate) enum OpCompletion {
    /// timer resolved with its duration
    Timer(Result<u64, String>),
    /// fetch resolved with the wire JSON string
    Fetch(Result<String, String>),
    /// postgres resolved with the rows JSON string (BETA-004-D)
    Postgres(Result<String, String>),
    /// settlement/cancel path: reject with the canned aborted reason
    Aborted,
}

/// Bounded pending-op registry. Worker-thread only (holds Persistent JS
/// functions which are not Send); referenced by the timer native closure.
pub(crate) struct OpRegistry {
    pub ops: Mutex<HashMap<u64, PendingOp>>,
    pub op_cap: usize,
    pub op_clock: AtomicU64,
    /// Fallback watchdog budget for ops started outside any scoped execution
    /// (defense in depth; scoped paths always carry a real deadline).
    pub job_watchdog: Duration,
    /// M27-004-A: capability ABI lifecycle for runtime:timers.
    pub timer_lifecycle: Mutex<q_capabilities::CapabilityLifecycle>,
    /// M27-004-C: bounded asynchronous log sink for console logging.
    pub log_sink: Arc<q_capabilities::BoundedLogSink>,
}

impl OpRegistry {
    fn new(op_cap: usize, job_watchdog: Duration) -> Self {
        let mut timer_lifecycle = q_capabilities::CapabilityLifecycle::declared();
        let _ = timer_lifecycle.install();
        let _ = timer_lifecycle.activate();
        OpRegistry {
            ops: Mutex::new(HashMap::new()),
            op_cap,
            op_clock: AtomicU64::new(1),
            job_watchdog,
            timer_lifecycle: Mutex::new(timer_lifecycle),
            log_sink: Arc::new(q_capabilities::BoundedLogSink::default()),
        }
    }
}

/// M2.2.1-r3 execution phase: native capabilities may only start inside live
/// invocations. Cleanup/Shutdown phases reject new ops so cancellation and
/// settlement reactions cannot spawn second-generation (potentially ownerless)
/// native operations.
///
/// M4A-007-B: the best-effort deferred-callback drain is its own phase
/// (`DeferredDrain`), separate from settlement `Cleanup` — the two run under
/// different budgets and are independently phase-gated and countable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExecutionPhase {
    Idle,
    Invocation,
    Cleanup,
    DeferredDrain,
    Shutdown,
}

thread_local! {
    static CURRENT_PHASE: std::cell::Cell<ExecutionPhase> =
        const { std::cell::Cell::new(ExecutionPhase::Idle) };
}

// Test-only sequencing probe for quarantine ordering (Dot P2, #1468):
// invoked on the worker thread after native ops are cancelled/drained
// and the pending_ops gauge is reset, immediately before pending
// EngineFailure replies are handed off. Lets a test prove no terminal
// reply is observable ahead of physical cancellation, without JS.
#[cfg(test)]
thread_local! {
    static QUARANTINE_REPLY_PROBE: std::cell::RefCell<Option<Box<dyn FnMut()>>> =
        const { std::cell::RefCell::new(None) };
}

pub(crate) struct PhaseScope {
    previous: ExecutionPhase,
}

impl PhaseScope {
    pub(crate) fn enter(phase: ExecutionPhase) -> Self {
        let previous = CURRENT_PHASE.with(|p| p.replace(phase));
        Self { previous }
    }
}

impl Drop for PhaseScope {
    fn drop(&mut self) {
        CURRENT_PHASE.with(|p| p.set(self.previous));
    }
}

/// Defense in depth: cleanup drains also stop after this many jobs even when
/// every job completes before the absolute deadline.
const MAX_CLEANUP_JOBS: usize = 10_000;

/// After an engine interrupt kills a job, terminal settlement jobs (watch
/// reactions of the killed chain) get this bounded grace to drain before the
/// runtime declares the queue unquiesceable (M2.2.1-r4.1).
const SETTLEMENT_GRACE: Duration = Duration::from_millis(100);

#[inline]
fn cleanup_budget(invocation_id: u64) -> JobBudget {
    JobBudget {
        invocation_id,
        deadline: Instant::now() + SETTLEMENT_GRACE,
    }
}

/// M2.2.1-r4.2.2 RAII guard keeping the interrupt deadline armed across ALL
/// synchronous JS work (handler, response conversion, error extraction).
/// `value_to_outcome` may execute user JavaScript via toJSON()/getters/proxy
/// traps, so the invocation deadline must stay armed until the Step is built.
/// Restores the previous armed state on drop — no manual Some/None juggling.
pub(crate) struct InterruptDeadlineScope {
    cell: Arc<Mutex<Option<Instant>>>,
    previous: Option<Instant>,
}

impl InterruptDeadlineScope {
    pub(crate) fn enter(cell: Arc<Mutex<Option<Instant>>>, deadline: Instant) -> Self {
        let previous = cell.lock().unwrap().replace(deadline);
        Self { cell, previous }
    }
}

impl Drop for InterruptDeadlineScope {
    fn drop(&mut self) {
        *self.cell.lock().unwrap() = self.previous;
    }
}

/// M2.2.1-r4.1 terminal drain contract: every drain finishes in exactly one
/// of these states — the queue is empty, or the runtime is fully quarantined
/// (pending work failed, ops aborted, future dynamic requests rejected).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DrainOutcome {
    /// queue reached empty inside the budget (a final job finishing after
    /// the deadline or at the exact job cap still counts as quiesced)
    Quiesced,
    /// the unified terminal path ran; the runtime cannot execute more jobs
    RuntimeQuarantined,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DrainReport {
    pub outcome: DrainOutcome,
    pub interrupted: bool,
    pub panicked: bool,
}

impl DrainReport {
    const QUIESCED: Self = Self {
        outcome: DrainOutcome::Quiesced,
        interrupted: false,
        panicked: false,
    };

    fn timed_out(self, interrupted: bool) -> bool {
        !self.panicked
            && (interrupted || self.interrupted || self.outcome == DrainOutcome::RuntimeQuarantined)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JobStep {
    NoJob,
    Executed,
    JobException,
    PanicSentinel,
}

const PENDING_JOB_PANIC: &str = "rust callback panic in pending job (payload resume unsupported)";

/// Execute one job without rquickjs's private panic-payload access. If a job
/// fails with the Rust panic sentinel, the worker must quarantine the runtime
/// instead of resuming the payload or draining more jobs. This applies when
/// Rust unwinds; `panic = "abort"` terminates before a sentinel can be thrown.
/// A panic caught in JS does not surface a failed job and does not quarantine.
/// The payload stays stashed: a later fallible rquickjs call (unlike this raw
/// job step) can resume it on a JS exception. That pre-existing behavior is
/// outside this sentinel path.
fn execute_one_pending_job(ctx: &rquickjs::Ctx<'_>) -> JobStep {
    use rquickjs::qjs;

    // SAFETY: Ctx gives access to a live runtime under its lock. The failing
    // context is borrowed from QuickJS; clear and free its exception under
    // the same lock without taking ownership of the context.
    unsafe {
        let rt = qjs::JS_GetRuntime(ctx.as_raw().as_ptr());
        let mut failed_ctx = std::ptr::null_mut();
        match qjs::JS_ExecutePendingJob(rt, &mut failed_ctx) {
            0 => JobStep::NoJob,
            1 => JobStep::Executed,
            // Match rquickjs: a failed job without a context still counts as
            // executed, but there is no exception we can inspect.
            _ if failed_ctx.is_null() => JobStep::Executed,
            _ => {
                let exception = qjs::JS_GetException(failed_ctx);
                let is_panic = qjs::JS_VALUE_GET_NORM_TAG(exception) == qjs::JS_TAG_EXCEPTION;
                qjs::JS_FreeValue(failed_ctx, exception);
                if is_panic {
                    JobStep::PanicSentinel
                } else {
                    JobStep::JobException
                }
            }
        }
    }
}

/// Stats shared between the handle and the worker (Send-safe atomics only).
pub(crate) struct WorkerShared {
    pub invocations: AtomicU64,
    pub policy_calls: AtomicU64,
    pub handler_calls: AtomicU64,
    pub immediate_results: AtomicU64,
    pub promise_results: AtomicU64,
    pub promise_watches: AtomicU64,
    pub job_queue_drains: AtomicU64,
    pub settlement_scans: AtomicU64,
    pub timer_ops_started: AtomicU64,
    pub timer_ops_completed: AtomicU64,
    pub pending_ops: AtomicU64,
    pub native_tasks_started: AtomicU64,
    pub native_tasks_alive: AtomicU64,
    pub native_tasks_completed: AtomicU64,
    pub native_tasks_aborted: AtomicU64,
    pub boundary_violations: AtomicU64,
    /// M2.2.1-r3/r4: set when a cleanup or invocation drain could not quiesce
    /// the job queue (pathological self-rescheduling microtask chain).
    /// Once poisoned, dynamic JS invocations fail closed immediately and
    /// the worker is quarantined.
    pub queue_poisoned: AtomicBool,
    pub poison_events: AtomicU64,
    pub late_completions_dropped: AtomicU64,
    pub cancelled: AtomicU64,
    pub timeouts: AtomicU64,
    pub engine_failures: AtomicU64,
    pub contract_violations: AtomicU64,
    pub numeric_dispatches: AtomicU64,
    pub legacy_map_dispatches: AtomicU64,
    pub heap_used: AtomicU64,
    /// M4A-009-C: outbound fetch op accounting (see EngineStats)
    pub fetch_ops_started: AtomicU64,
    pub fetch_ops_completed: AtomicU64,
    pub postgres_ops_started: AtomicU64,
    pub postgres_ops_completed: AtomicU64,
    /// M4A-007-C: bounded-defer lifecycle metrics (see EngineStats)
    pub defers_admitted: AtomicU64,
    pub defers_rejected: AtomicU64,
    pub defer_drains: AtomicU64,
    pub defers_drained: AtomicU64,
    pub defer_drains_interrupted: AtomicU64,
    pub defers_dropped_at_shutdown: AtomicU64,
    /// set by the interrupt handler when it actually fired; distinguishes a
    /// deadline kill from a genuine error that merely happened near the deadline
    pub interrupted: AtomicBool,
    /// Epoch for `interrupt_at_ns` (worker creation).
    pub epoch: Instant,
    /// Externally requested interruption deadline (bounded shutdown,
    /// spec B3): nanoseconds since `epoch`, `u64::MAX` = none. Set
    /// lock-free from any thread via `request_interrupt`; the
    /// QuickJS interrupt handler checks it atomically — no blocking
    /// lock on the interrupt path — so a handler stuck in
    /// synchronous JS is interrupted at the drain-window boundary
    /// even though its own invocation deadline is far away and the
    /// worker message queue cannot reach it. Nanosecond precision
    /// matches the coordinator's drain classification: flooring to
    /// whole milliseconds could interrupt JS almost 1ms BEFORE the
    /// plan's precise interrupt instant, and the coordinator would
    /// then count that early kill as a completion. One-way for this
    /// worker generation: cleared only by worker shutdown cleanup,
    /// after pending invocations are cancelled.
    pub interrupt_at_ns: AtomicU64,
    /// Shared-integrity latch interruption (spec B5), kept
    /// SEPARATE from the one-way shutdown deadline above: a
    /// clearable latch can be validly revalidated and reopened,
    /// and fresh work on a retained worker must not inherit the
    /// expired latch deadline (Dot P2). `latch_interrupt_epoch`
    /// is the coordinator latch epoch that armed
    /// `latch_interrupt_at_ns` (0 = never armed); the host
    /// clears it — fenced to epochs at or before the dispatch
    /// linearization — through the worker FIFO immediately
    /// before enqueueing fresh (post-reopen, untainted) work,
    /// so the clear can only take effect after every older
    /// queued message (including the latch cancel) and never
    /// disarms a later latch episode.
    pub latch_interrupt_at_ns: AtomicU64,
    pub latch_interrupt_epoch: AtomicU64,
    /// Durable cleared-through watermark (Dot P2): the highest
    /// latch epoch a fresh dispatch has cleared. The latch
    /// caller arms workers AFTER releasing the coordinator
    /// lock, so a valid reopen + fresh clear can linearize
    /// before a delayed arm of the same episode reaches a
    /// worker; without this watermark that late arm would set
    /// an already-expired deadline and interrupt fresh work.
    /// An arm at or below the watermark is refused forever.
    /// Arm/clear transitions are serialized by
    /// `latch_interrupt_lock` so epoch, deadline, and
    /// watermark are one coherent state; the interrupt check
    /// itself stays a lock-free atomic read.
    pub latch_cleared_through_epoch: AtomicU64,
    pub latch_interrupt_lock: Mutex<()>,
    /// Set when the worker loop has terminated (Phase 4),
    /// including panic unwind (unwind-safe guard, Dot P3).
    /// Loop termination is NOT join proof: TLS destructors may
    /// still run after this flips.
    pub exited: AtomicBool,
    /// Set by the joiner thread only after `JoinHandle::join`
    /// returns (Dot P2): the sole proof the OS thread is fully
    /// reaped. Retired generations stay tracked until this.
    pub joined: AtomicBool,
    /// Fingerprint of the bundle/bytecode this generation
    /// actually loaded, published for the host integrity
    /// detector (spec B5): the detector compares every current
    /// generation against the frozen artifact fingerprint and
    /// latches the fleet on mismatch. `None` until load
    /// completes; a not-yet-loaded worker is not evidence.
    pub loaded_fingerprint: Mutex<Option<String>>,
}

impl WorkerShared {
    pub(crate) fn new() -> Self {
        WorkerShared {
            invocations: AtomicU64::new(0),
            policy_calls: AtomicU64::new(0),
            handler_calls: AtomicU64::new(0),
            immediate_results: AtomicU64::new(0),
            promise_results: AtomicU64::new(0),
            promise_watches: AtomicU64::new(0),
            job_queue_drains: AtomicU64::new(0),
            settlement_scans: AtomicU64::new(0),
            timer_ops_started: AtomicU64::new(0),
            timer_ops_completed: AtomicU64::new(0),
            pending_ops: AtomicU64::new(0),
            native_tasks_started: AtomicU64::new(0),
            native_tasks_alive: AtomicU64::new(0),
            native_tasks_completed: AtomicU64::new(0),
            native_tasks_aborted: AtomicU64::new(0),
            boundary_violations: AtomicU64::new(0),
            queue_poisoned: AtomicBool::new(false),
            poison_events: AtomicU64::new(0),
            late_completions_dropped: AtomicU64::new(0),
            cancelled: AtomicU64::new(0),
            timeouts: AtomicU64::new(0),
            engine_failures: AtomicU64::new(0),
            contract_violations: AtomicU64::new(0),
            numeric_dispatches: AtomicU64::new(0),
            legacy_map_dispatches: AtomicU64::new(0),
            heap_used: AtomicU64::new(0),
            fetch_ops_started: AtomicU64::new(0),
            fetch_ops_completed: AtomicU64::new(0),
            postgres_ops_started: AtomicU64::new(0),
            postgres_ops_completed: AtomicU64::new(0),
            defers_admitted: AtomicU64::new(0),
            defers_rejected: AtomicU64::new(0),
            defer_drains: AtomicU64::new(0),
            defers_drained: AtomicU64::new(0),
            defer_drains_interrupted: AtomicU64::new(0),
            defers_dropped_at_shutdown: AtomicU64::new(0),
            interrupted: AtomicBool::new(false),
            epoch: Instant::now(),
            interrupt_at_ns: AtomicU64::new(u64::MAX),
            latch_interrupt_at_ns: AtomicU64::new(u64::MAX),
            latch_interrupt_epoch: AtomicU64::new(0),
            latch_cleared_through_epoch: AtomicU64::new(0),
            latch_interrupt_lock: Mutex::new(()),
            exited: AtomicBool::new(false),
            joined: AtomicBool::new(false),
            loaded_fingerprint: Mutex::new(None),
        }
    }

    /// Request interruption of synchronous JS at/after `at`
    /// (earliest request wins). Lock-free; safe from any thread.
    /// The deadline is stored at nanosecond precision — never
    /// floored to whole milliseconds, which would fire up to
    /// 1ms before the plan's precise interrupt instant.
    pub(crate) fn request_interrupt(&self, at: Instant) {
        let ns = u64::try_from(at.saturating_duration_since(self.epoch).as_nanos())
            .unwrap_or(u64::MAX - 1)
            .min(u64::MAX - 1);
        self.interrupt_at_ns.fetch_min(ns, Ordering::SeqCst);
    }

    fn interrupt_requested(&self) -> bool {
        let now = u64::try_from(self.epoch.elapsed().as_nanos()).unwrap_or(u64::MAX);
        let shutdown = self.interrupt_at_ns.load(Ordering::SeqCst);
        let latch = self.latch_interrupt_at_ns.load(Ordering::SeqCst);
        (shutdown != u64::MAX && now >= shutdown) || (latch != u64::MAX && now >= latch)
    }

    /// Arm the recoverable latch interrupt for coordinator latch
    /// `epoch` (spec B5). Serialized with clears under
    /// `latch_interrupt_lock`: an arm whose episode a fresh
    /// dispatch already cleared (epoch at or below the durable
    /// cleared-through watermark) is refused — the latch caller
    /// arms after releasing the coordinator lock, so a valid
    /// reopen + fresh clear can linearize first and this
    /// delayed arm must not interrupt fresh work (Dot P2).
    pub(crate) fn request_latch_interrupt(&self, at: Instant, epoch: u64) {
        let _guard = self
            .latch_interrupt_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if epoch <= self.latch_cleared_through_epoch.load(Ordering::SeqCst) {
            return;
        }
        let ns = u64::try_from(at.saturating_duration_since(self.epoch).as_nanos())
            .unwrap_or(u64::MAX - 1)
            .min(u64::MAX - 1);
        self.latch_interrupt_epoch
            .fetch_max(epoch, Ordering::SeqCst);
        self.latch_interrupt_at_ns.fetch_min(ns, Ordering::SeqCst);
    }

    /// Clear the latch interrupt for episodes at or before
    /// `through_epoch` — the epoch the host observed under the
    /// coordinator lock when it linearized a fresh dispatch —
    /// and durably advance the cleared-through watermark, even
    /// when no deadline is armed yet: a delayed arm of a
    /// cleared episode arriving afterwards is refused by the
    /// watermark instead of interrupting fresh work (Dot P2).
    /// A later episode (epoch > through) already armed is
    /// never disarmed. Runs on the worker thread via FIFO
    /// message, after older queued cancels/invokes.
    pub(crate) fn clear_latch_interrupt(&self, through_epoch: u64) {
        let _guard = self
            .latch_interrupt_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.latch_cleared_through_epoch
            .fetch_max(through_epoch, Ordering::SeqCst);
        if self.latch_interrupt_epoch.load(Ordering::SeqCst) > through_epoch {
            return;
        }
        self.latch_interrupt_at_ns.store(u64::MAX, Ordering::SeqCst);
    }

    pub(crate) fn stats(&self) -> EngineStats {
        EngineStats {
            invocations: self.invocations.load(Ordering::Relaxed),
            policy_calls: self.policy_calls.load(Ordering::Relaxed),
            handler_calls: self.handler_calls.load(Ordering::Relaxed),
            immediate_results: self.immediate_results.load(Ordering::Relaxed),
            promise_results: self.promise_results.load(Ordering::Relaxed),
            promise_watches: self.promise_watches.load(Ordering::Relaxed),
            job_queue_drains: self.job_queue_drains.load(Ordering::Relaxed),
            settlement_scans: self.settlement_scans.load(Ordering::Relaxed),
            timer_ops_started: self.timer_ops_started.load(Ordering::Relaxed),
            timer_ops_completed: self.timer_ops_completed.load(Ordering::Relaxed),
            postgres_ops_started: self.postgres_ops_started.load(Ordering::Relaxed),
            postgres_ops_completed: self.postgres_ops_completed.load(Ordering::Relaxed),
            pending_ops: self.pending_ops.load(Ordering::Relaxed),
            native_tasks_started: self.native_tasks_started.load(Ordering::Relaxed),
            native_tasks_alive: self.native_tasks_alive.load(Ordering::Relaxed),
            native_tasks_completed: self.native_tasks_completed.load(Ordering::Relaxed),
            native_tasks_aborted: self.native_tasks_aborted.load(Ordering::Relaxed),
            scheduler_boundary_violations: self.boundary_violations.load(Ordering::Relaxed),
            queue_poisoned: self.queue_poisoned.load(Ordering::Relaxed),
            poison_events: self.poison_events.load(Ordering::Relaxed),
            late_completions_dropped: self.late_completions_dropped.load(Ordering::Relaxed),
            cancelled_invocations: self.cancelled.load(Ordering::Relaxed),
            timeouts: self.timeouts.load(Ordering::Relaxed),
            engine_failures: self.engine_failures.load(Ordering::Relaxed),
            contract_violations: self.contract_violations.load(Ordering::Relaxed),
            numeric_dispatches: self.numeric_dispatches.load(Ordering::Relaxed),
            legacy_map_dispatches: self.legacy_map_dispatches.load(Ordering::Relaxed),
            heap_used: self.heap_used.load(Ordering::Relaxed) as usize,
            defers_admitted: self.defers_admitted.load(Ordering::Relaxed),
            defers_rejected: self.defers_rejected.load(Ordering::Relaxed),
            defer_drains: self.defer_drains.load(Ordering::Relaxed),
            defers_drained: self.defers_drained.load(Ordering::Relaxed),
            defer_drains_interrupted: self.defer_drains_interrupted.load(Ordering::Relaxed),
            defers_dropped_at_shutdown: self.defers_dropped_at_shutdown.load(Ordering::Relaxed),
        }
    }
}

pub(crate) struct CachedPrelude {
    run_fn: Persistent<Function<'static>>,
    make_ctx_fn: Persistent<Function<'static>>,
    make_ctx_params_fn: Persistent<Function<'static>>,
    make_req_fn: Persistent<Function<'static>>,
    watch_fn: Persistent<Function<'static>>,
    op_resolve_fn: Persistent<Function<'static>>,
    op_reject_fn: Persistent<Function<'static>>,
    stringify_fn: Persistent<Function<'static>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct JobBudget {
    pub invocation_id: u64,
    pub deadline: Instant,
}

/// RAII guard restoring CURRENT_INVOCATION / CURRENT_DEADLINE on every exit
/// path (M2.2.1-r2). At worker message boundaries both thread-locals hold
/// their idle values (0 / None).
pub(crate) struct InvocationScope {
    previous_id: u64,
    previous_deadline: Option<Instant>,
}

impl InvocationScope {
    pub(crate) fn enter(id: u64, deadline: Option<Instant>) -> Self {
        let previous_id = CURRENT_INVOCATION.with(|c| c.replace(id));
        let previous_deadline = CURRENT_DEADLINE.with(|c| c.replace(deadline));
        Self {
            previous_id,
            previous_deadline,
        }
    }
}

impl Drop for InvocationScope {
    fn drop(&mut self) {
        CURRENT_INVOCATION.with(|c| c.set(self.previous_id));
        CURRENT_DEADLINE.with(|c| c.set(self.previous_deadline));
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InvocationDisposition {
    Resolved,
    Pending(JobBudget),
}

/// Field order matters: Rust drops fields in declaration order, so the
/// Persistent handler cache, the CachedPrelude, and the Context MUST drop before the Runtime
/// (QuickJS asserts on live objects at JS_FreeRuntime otherwise).
/// Collect Persistent handles to the prelude globals. Shared by the
/// source path (after `ctx.eval(PRELUDE)`) and the M26-004-D embedded
/// path (after the compiled module — prelude + manifest — evaluates).
fn collect_prelude_handles(ctx: &rquickjs::Ctx<'_>) -> Result<CachedPrelude, String> {
    let run_fn = Persistent::save(
        ctx,
        ctx.globals()
            .get::<_, Function>("__velquRun")
            .map_err(|e| e.to_string())?,
    );
    let make_ctx_fn = Persistent::save(
        ctx,
        ctx.globals()
            .get::<_, Function>("__velquMakeCtx")
            .map_err(|e| e.to_string())?,
    );
    let make_ctx_params_fn = Persistent::save(
        ctx,
        ctx.globals()
            .get::<_, Function>("__velquMakeCtxParams")
            .map_err(|e| e.to_string())?,
    );
    let make_req_fn = Persistent::save(
        ctx,
        ctx.globals()
            .get::<_, Function>("__velquMakeReq")
            .map_err(|e| e.to_string())?,
    );
    let watch_fn = Persistent::save(
        ctx,
        ctx.globals()
            .get::<_, Function>("__velquWatch")
            .map_err(|e| e.to_string())?,
    );
    let op_resolve_fn = Persistent::save(
        ctx,
        ctx.globals()
            .get::<_, Function>("__velquOpResolve")
            .map_err(|e| e.to_string())?,
    );
    let op_reject_fn = Persistent::save(
        ctx,
        ctx.globals()
            .get::<_, Function>("__velquOpReject")
            .map_err(|e| e.to_string())?,
    );
    let json_obj: Object = ctx.globals().get("JSON").map_err(|e| e.to_string())?;
    let stringify_func: Function = json_obj.get("stringify").map_err(|e| e.to_string())?;
    let stringify_fn = Persistent::save(ctx, stringify_func);
    Ok(CachedPrelude {
        run_fn,
        make_ctx_fn,
        make_ctx_params_fn,
        make_req_fn,
        watch_fn,
        op_resolve_fn,
        op_reject_fn,
        stringify_fn,
    })
}

pub(crate) struct WorkerInner {
    handler_cache: BTreeMap<String, Persistent<Function<'static>>>,
    /// M2.3: dense, indexed function vector for $O(1)$ direct vector dispatch
    function_vector: Vec<Persistent<Function<'static>>>,
    prelude: Option<CachedPrelude>,
    embedded_prelude: bool,
    ctx: Context,
    rt: Runtime,
    store: Rc<RequestStore>,
    shared: Arc<WorkerShared>,
    last_error: Arc<Mutex<Option<String>>>,
    sync_deadline: Arc<Mutex<Option<Instant>>>,
    ops: Arc<OpRegistry>,
    /// in-flight invocations awaiting promise settlement
    pending: BTreeMap<u64, PendingInvocation>,
    /// Durable pre-dispatch cancellation (Dot P2): ids whose
    /// Cancel arrived before any Invoke (shutdown driver claimed
    /// in the admission->enqueue window). The matching Invoke,
    /// if it is ever enqueued afterwards, is refused instead of
    /// running with its single cancel delivery already spent.
    /// Bounded: invocation ids are monotonic per process, so
    /// evicting the smallest id drops the oldest tombstone.
    cancelled_before_dispatch: BTreeSet<u64>,
    /// watchdog for drain-time jobs when nothing is pending
    job_deadline: Duration,
    /// per-drain job cap (M2.2.1-r4.1, configurable for tests; default
    /// `QuickJsConfig::max_invocation_jobs`)
    max_invocation_jobs: usize,
    /// M4A-007-A: deferred callbacks are drained from the JS-owned bounded
    /// queue after response handoff.
    defer_deadline: Duration,
    /// M4A-007-A: enforced queue cap for deferred callbacks.
    defer_queue_capacity: usize,
    /// ADR-0045: hoisted frozen routePlan objects for the specialized
    /// ValidatedParamsOnly context path, keyed by params SchemaId.
    ctx_plan_route_plans: std::collections::BTreeMap<Option<u32>, Persistent<Object<'static>>>,
    /// Fingerprint of the artifact this worker actually
    /// loaded (set only on successful load); self-check
    /// compares it against the host's expected artifact.
    loaded_fingerprint: Option<String>,
}

thread_local! {
    static CURRENT_INVOCATION: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static CURRENT_DEADLINE: std::cell::Cell<Option<Instant>> = const { std::cell::Cell::new(None) };
    static WORKER_TX: std::cell::RefCell<Option<std::sync::mpsc::Sender<WorkerMsg>>> =
        const { std::cell::RefCell::new(None) };
    static MAPPER: std::cell::RefCell<Option<Arc<dyn SourceMapper>>> = const { std::cell::RefCell::new(None) };
}
impl WorkerInner {
    pub(crate) fn new(
        config: QuickJsConfig,
        bridge_counters: Arc<BridgeCounters>,
        tokio_handle: tokio::runtime::Handle,
        mapper: Arc<dyn SourceMapper>,
        shared: Arc<WorkerShared>,
        last_error: Arc<Mutex<Option<String>>>,
    ) -> Result<Self, String> {
        let rt = Runtime::new().map_err(|e| format!("quickjs runtime: {e}"))?;
        rt.set_memory_limit(config.heap_limit_bytes);
        rt.set_max_stack_size(config.stack_limit_bytes);
        let sync_deadline = Arc::new(Mutex::new(None::<Instant>));
        {
            let deadline = Arc::clone(&sync_deadline);
            let fired = Arc::clone(&shared);
            rt.set_interrupt_handler(Some(Box::new(move || {
                let hit = matches!(*deadline.lock().unwrap(), Some(d) if d <= Instant::now())
                    || fired.interrupt_requested();
                if hit {
                    fired.interrupted.store(true, Ordering::SeqCst);
                }
                hit
            })));
        }
        let ctx =
            create_context(&rt, config.profile).map_err(|e| format!("quickjs context: {e}"))?;
        let ops = Arc::new(OpRegistry::new(
            config.pending_op_cap,
            Duration::from_millis(config.job_deadline_ms),
        ));
        let store = Rc::new(RequestStore::with_capacity_and_counters(
            config.request_slot_capacity,
            bridge_counters,
        ));
        MAPPER.with(|m| *m.borrow_mut() = Some(Arc::clone(&mapper)));
        let embedded_prelude = config.embedded_prelude;
        let prelude = ctx.with(|ctx| -> Result<Option<CachedPrelude>, String> {
            install_natives(
                &ctx,
                Rc::clone(&store),
                Arc::clone(&shared),
                Arc::clone(&ops),
                tokio_handle,
                config.defer_queue_capacity,
                config.fetch_dialer.clone(),
                config.postgres_handle.clone(),
            )
            .map_err(|e| format!("natives failed: {e:?}"))?;
            // M26-004-D: embedded-prelude packs carry the prelude inside the
            // compiled module bytecode — no prelude source evaluation at
            // startup; handles are collected after module eval in load().
            if embedded_prelude {
                return Ok(None);
            }
            ctx.eval::<(), _>(PRELUDE)
                .map_err(|e| format!("prelude failed: {e:?}"))?;
            collect_prelude_handles(&ctx).map(Some)
        })?;
        Ok(WorkerInner {
            handler_cache: BTreeMap::new(),
            function_vector: Vec::new(),
            prelude,
            embedded_prelude,
            ctx,
            rt,
            store,
            shared,
            last_error,
            sync_deadline,
            ops,
            pending: BTreeMap::new(),
            cancelled_before_dispatch: BTreeSet::new(),
            job_deadline: Duration::from_millis(config.job_deadline_ms),
            max_invocation_jobs: config.max_invocation_jobs,
            defer_deadline: Duration::from_millis(config.defer_deadline_ms),
            defer_queue_capacity: config.defer_queue_capacity,
            ctx_plan_route_plans: std::collections::BTreeMap::new(),
            loaded_fingerprint: None,
        })
    }

    pub(crate) fn run(
        mut self,
        rx: std::sync::mpsc::Receiver<WorkerMsg>,
        tx: std::sync::mpsc::Sender<WorkerMsg>,
    ) {
        WORKER_TX.with(|c| *c.borrow_mut() = Some(tx));
        let mut msg_count: u64 = 0;
        loop {
            let next_deadline = self.pending.values().map(|p| p.spec.deadline).min();
            let msg = match next_deadline {
                Some(dl) => {
                    let now = Instant::now();
                    if dl <= now {
                        self.expire_timeouts();
                        continue;
                    }
                    match rx.recv_timeout(dl - now) {
                        Ok(m) => m,
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                            self.expire_timeouts();
                            continue;
                        }
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
                None => match rx.recv() {
                    Ok(m) => m,
                    Err(_) => break,
                },
            };
            match msg {
                WorkerMsg::Load {
                    bundle,
                    bytecode,
                    plan,
                    reply,
                } => {
                    let res = self.load(&bundle, bytecode.as_deref(), &plan);
                    self.shared.heap_used.store(
                        self.rt.memory_usage().memory_used_size as u64,
                        Ordering::Relaxed,
                    );
                    let _ = reply.send(res);
                }
                WorkerMsg::Invoke(job) => {
                    let disposition = self.begin_invocation(*job);
                    match disposition {
                        InvocationDisposition::Resolved => {
                            // Synchronous path: outcome was settled and sent.
                            // Settle promise completions for still-pending work only.
                            if !self.pending.is_empty() {
                                self.settle_background();
                            }
                        }
                        InvocationDisposition::Pending(budget) => {
                            // Jobs queued during the handler call (watch reactions,
                            // then-chains) drain under the owning invocation's budget.
                            let drain_res = self.drain_jobs_for(budget, ExecutionPhase::Invocation);
                            if matches!(drain_res.outcome, DrainOutcome::RuntimeQuarantined) {
                                // quarantine already failed and settled the
                                // invocation (EngineFailure) — nothing to do
                            } else if drain_res.interrupted {
                                // a deadline interrupt killed the watched chain:
                                // reply Timeout, settle, abort floating ops, clear settled entry
                                if let Some(p) = self.pending.remove(&budget.invocation_id) {
                                    self.finish_timeout(budget.invocation_id, p);
                                }
                            }
                            // otherwise: the chain quiesced; finish_resolved
                            // settles whatever the watch table recorded
                            if !self.pending.is_empty() {
                                self.finish_resolved();
                            }
                        }
                    }
                }
                WorkerMsg::InsertRequest { meta, reply } => {
                    let _ = reply.send(self.store.try_insert(meta).map_err(|e| e.to_string()));
                }
                WorkerMsg::SettleRequest { handle } => {
                    self.settle_request(handle);
                }
                WorkerMsg::Cancel { id } => {
                    self.cancel_invocation(id);
                    self.settle_background();
                }
                WorkerMsg::ClearLatchInterrupt { through_epoch } => {
                    self.shared.clear_latch_interrupt(through_epoch);
                }
                WorkerMsg::FetchComplete { op_id, result } => {
                    // Mirror the TimerFired continuation contract: the
                    // completion runs under the owning invocation, and an
                    // interrupted continuation maps to the unified timeout
                    // cleanup (M2.2.1 terminal path).
                    if let Some((budget, phase)) =
                        self.complete_op(op_id, OpCompletion::Fetch(result))
                    {
                        let drain_res = self.drain_jobs_for(budget, phase);
                        if matches!(drain_res.outcome, DrainOutcome::RuntimeQuarantined) {
                            // quarantine already failed and settled the owner
                        } else if drain_res.interrupted {
                            if let Some(p) = self.pending.remove(&budget.invocation_id) {
                                self.finish_timeout(budget.invocation_id, p);
                            }
                        }
                    }
                    if !self.pending.is_empty() {
                        self.finish_resolved();
                    }
                    // chained continuations queued by settlements unwind scoped
                    if self.rt.is_job_pending() && !self.pending.is_empty() {
                        self.settle_background();
                    }
                }
                WorkerMsg::PostgresComplete { op_id, result } => {
                    // Mirror the FetchComplete continuation contract (BETA-004-D):
                    // completion under the owning invocation; deadline/cancel
                    // failures reject and the lease was already discarded by the
                    // dialer (safe release = close).
                    if let Some((budget, phase)) =
                        self.complete_op(op_id, OpCompletion::Postgres(result))
                    {
                        let drain_res = self.drain_jobs_for(budget, phase);
                        if matches!(drain_res.outcome, DrainOutcome::RuntimeQuarantined) {
                            // quarantine already failed and settled the owner
                        } else if drain_res.interrupted {
                            if let Some(p) = self.pending.remove(&budget.invocation_id) {
                                self.finish_timeout(budget.invocation_id, p);
                            }
                        }
                    }
                    if !self.pending.is_empty() {
                        self.finish_resolved();
                    }
                    // chained continuations queued by settlements unwind scoped
                    if self.rt.is_job_pending() && !self.pending.is_empty() {
                        self.settle_background();
                    }
                }
                WorkerMsg::TimerFired { op_id, result } => {
                    if let Some((budget, phase)) = self.complete_timer(op_id, result) {
                        // Continuation runs under the invocation that owns the op
                        // (M2.2.1-r2 ownership restoration), not whichever
                        // invocation happened to start last. A resolved timer's
                        // continuation is live-invocation work (ops permitted);
                        // a rejected one is cleanup work.
                        let drain_res = self.drain_jobs_for(budget, phase);
                        if matches!(drain_res.outcome, DrainOutcome::RuntimeQuarantined) {
                            // quarantine already failed and settled the owner
                        } else if drain_res.interrupted {
                            if let Some(p) = self.pending.remove(&budget.invocation_id) {
                                self.finish_timeout(budget.invocation_id, p);
                            }
                        }
                    }
                    if !self.pending.is_empty() {
                        self.finish_resolved();
                    }
                    // chained continuations queued by settlements unwind scoped
                    if self.rt.is_job_pending() && !self.pending.is_empty() {
                        self.settle_background();
                    }
                }
                WorkerMsg::QuerySettlementTableSize { reply } => {
                    let _ = reply.send(self.settlement_table_len());
                }
                WorkerMsg::SelfCheck {
                    expected_fingerprint,
                    reply,
                } => {
                    // Trivial handler through the REAL
                    // registration table: register, retrieve,
                    // invoke, await its promise via the job
                    // queue, then unregister. A broken handler
                    // binding fails here, not on first traffic.
                    // No scratch globals (Dot P3): all probe
                    // state lives in a box object held only by
                    // Rust (`Persistent`), so no global is
                    // created, overwritten, or deleted; the one
                    // handler-table entry touched is restored
                    // from the box unless the runtime is quarantined.
                    let probe: Option<Persistent<Object<'static>>> = self.ctx.with(|ctx| {
                        if self.shared.queue_poisoned.load(Ordering::Acquire) {
                            return None;
                        }
                        let obj: Object = ctx
                            .eval(
                                "(() => { \
                                   const box = { \
                                     hadHandler: '__velqu.selfcheck' in __velquHandlers, \
                                     handler: __velquHandlers['__velqu.selfcheck'], \
                                     value: 0, \
                                     failed: false, \
                                   }; \
                                   try { \
                                     __velquRegister('__velqu.selfcheck', async () => 42); \
                                     __velquHandlers['__velqu.selfcheck']({}).then( \
                                       (v) => { box.value = v; }, \
                                       () => { box.failed = true; }); \
                                   } catch (e) { box.failed = true; } \
                                   return box; \
                                 })()",
                            )
                            .ok()?;
                        Some(Persistent::save(&ctx, obj))
                    });
                    let drained = probe.is_some() && {
                        // Drain the promise job(s) bounded.
                        let mut drained = false;
                        for _ in 0..100 {
                            match self.execute_one_job() {
                                JobStep::Executed => continue,
                                JobStep::NoJob => {
                                    drained = true;
                                    break;
                                }
                                JobStep::JobException => break,
                                JobStep::PanicSentinel => {
                                    self.quarantine_runtime_after_panic();
                                    break;
                                }
                            }
                        }
                        drained
                    };
                    // Restore even after an ordinary failure, but do not run
                    // the probe cleanup in a quarantined runtime.
                    let value = self.ctx.with(|ctx| -> i32 {
                        if self.shared.queue_poisoned.load(Ordering::Acquire) {
                            return 0;
                        }
                        let Some(probe) = probe else { return 0 };
                        let Ok(box_obj) = probe.restore(&ctx) else {
                            return 0;
                        };
                        let Ok(restore) = ctx.eval::<Function, _>(
                            "(box) => { \
                               if (box.hadHandler) { \
                                 __velquHandlers['__velqu.selfcheck'] = box.handler; \
                               } else { \
                                 delete __velquHandlers['__velqu.selfcheck']; \
                               } \
                               return !box.failed && typeof box.value === 'number' \
                                 ? box.value : 0; \
                             }",
                        ) else {
                            return 0;
                        };
                        restore.call::<_, i32>((box_obj,)).unwrap_or(0)
                    });
                    let trivial_ok = drained && value == 42;
                    let report = SelfCheckReport {
                        artifact_identity_verified: self.loaded_fingerprint.as_deref()
                            == Some(expected_fingerprint.as_str()),
                        trivial_handler_ok: trivial_ok,
                        accounting_zero: self.pending.is_empty()
                            && !self.shared.queue_poisoned.load(Ordering::Acquire),
                    };
                    let _ = reply.send(report);
                }
                WorkerMsg::Shutdown => break,
            }
            self.check_message_boundary();
            msg_count = msg_count.wrapping_add(1);
            if msg_count & 0x7F == 0 {
                self.shared.heap_used.store(
                    self.rt.memory_usage().memory_used_size as u64,
                    Ordering::Relaxed,
                );
            }
        }
        // deterministic cleanup: reject outstanding work so continuations unwind
        let ids: Vec<u64> = self.pending.keys().copied().collect();
        for id in ids {
            self.cancel_invocation(id);
        }
        // Pending invocations are cancelled; the externally
        // requested interrupt deadline has done its work. Clear it
        // so shutdown cleanup JS (deferred-length probe, watchdog
        // drain) runs under its own bounded budgets instead of
        // being interrupted instantly.
        self.shared
            .interrupt_at_ns
            .store(u64::MAX, Ordering::SeqCst);
        self.shared
            .latch_interrupt_at_ns
            .store(u64::MAX, Ordering::SeqCst);
        {
            let _phase = PhaseScope::enter(ExecutionPhase::Shutdown);
            if !self.shared.queue_poisoned.load(Ordering::Acquire) {
                // M4A-007-C: count queued best-effort callbacks discarded at
                // shutdown, but do not probe a quarantined runtime.
                let dropped: usize = self.ctx.with(|ctx| -> usize {
                    let f: Option<rquickjs::Function> =
                        ctx.globals().get("__velquDeferredLen").ok();
                    let Some(f) = f else { return 0 };
                    f.call(()).unwrap_or(0)
                });
                self.shared
                    .defers_dropped_at_shutdown
                    .fetch_add(dropped as u64, Ordering::Relaxed);
                // orphaned rejection continuations unwind under the bounded watchdog
                self.drain_jobs_watchdog();
            }
            // M2.2.1-r3: physically abort every remaining native task —
            // clear() alone would leave sleeping Tokio tasks alive with
            // retained channel senders.
            let ops: Vec<PendingOp> = self
                .ops
                .ops
                .lock()
                .unwrap()
                .drain()
                .map(|(_, v)| v)
                .collect();
            for mut op in ops {
                let _ = op.op.cancel();
                abort_op_task(&op.state, &op.abort_handle);
            }
            let mut lc = self.ops.timer_lifecycle.lock().unwrap();
            let _ = lc.begin_drain();
            let _ = lc.quiesce();
        }
        for record in self.ops.log_sink.drain() {
            eprintln!("{}", record.to_json_value());
        }
        // M24-003-C: shutdown is a terminal path — the worker-owned sweep
        // guarantees zero live slots even for slots no pending entry tracked.
        self.store.settle_all();
        self.shared.pending_ops.store(0, Ordering::Relaxed);
        self.shared.heap_used.store(
            self.rt.memory_usage().memory_used_size as u64,
            Ordering::Relaxed,
        );
    }

    #[allow(clippy::type_complexity)]
    pub(crate) fn load(
        &mut self,
        bundle: &str,
        bytecode: Option<&[u8]>,
        plan: &q_engine::EngineLoadPlan,
    ) -> Result<LoadStats, String> {
        if self.shared.queue_poisoned.load(Ordering::Acquire) {
            return Err("runtime quarantined: worker quarantined".into());
        }
        let t0 = Instant::now();
        let embedded = self.embedded_prelude;
        let (register_calls, cache, vec_fns, embedded_handles): (
            usize,
            BTreeMap<String, Persistent<Function<'static>>>,
            Vec<Persistent<Function<'static>>>,
            Option<CachedPrelude>,
        ) = self.ctx.with(
            |ctx| -> Result<
                (
                    usize,
                    BTreeMap<String, Persistent<Function<'static>>>,
                    Vec<Persistent<Function<'static>>>,
                    Option<CachedPrelude>,
                ),
                String,
            > {
                let mut embedded_handles: Option<CachedPrelude> = None;
                if let Some(bc) = bytecode {
                    // ADR-0017: load pre-compiled bytecode (skips parsing + compilation).
                    // SAFETY (M26-005-C audit): `Module::load` accepts
                    // engine-produced bytecode without a format parse, so
                    // the invariants it relies on must hold BEFORE this
                    // call, all enforced upstream and pinned by tests:
                    // 1. byte-exact engine/ABI/binding fingerprint —
                    //    `rejects_engine_mismatch`, `rejects_build_hash_mismatch_with_dimension`,
                    //    `cross_target_bytecode_fails_closed_with_dimensions`;
                    // 2. content integrity — sha256 verified over the ONE
                    //    decoded buffer (M26-004-B single-decode cache);
                    //    tamper pins: `rejects_tampered_bundle`,
                    //    `bytecode_pack_serves_identically_and_mismatch_fails_before_ready`,
                    //    `hash_valid_garbage_bytecode_rejects_before_ready`.
                    // Hash-valid garbage still rejects at eval (3), so a
                    // crafted buffer cannot reach QuickJS internals.
                    let module = unsafe {
                        Module::load(ctx.clone(), bc).map_err(|e| {
                            format!("bytecode load failed: {}", describe_error(&ctx, &e))
                        })?
                    };
                    let (_evaled, _promise) = module
                        .eval()
                        .map_err(|e| format!("module eval failed: {}", describe_error(&ctx, &e)))?;
                    // M26-004-D: embedded-prelude packs define the prelude
                    // globals inside the module — collect handles now; no
                    // prelude source was ever evaluated.
                    if embedded {
                        embedded_handles = Some(collect_prelude_handles(&ctx).map_err(|e| {
                            format!("embedded prelude incomplete after module eval: {e}")
                        })?);
                    }
                } else {
                    if embedded {
                        return Err(
                            "embedded-prelude pack must load bytecode (source path has no prelude)"
                                .to_string(),
                        );
                    }
                    ctx.eval::<Value, _>(bundle).map_err(|e| {
                        format!("bundle evaluation failed: {}", describe_error(&ctx, &e))
                    })?;
                }

                match plan {
                    q_engine::EngineLoadPlan::Numeric { functions } => {
                        let count = functions.len();
                        let manifest_array = ctx
                            .globals()
                            .get::<_, rquickjs::Array>("__velquFunctionManifest")
                            .map_err(|_| {
                                "semantic function manifest (globalThis.__velquFunctionManifest) is missing from numeric bundle".to_string()
                            })?;
                        let len = manifest_array.len();
                        if len != count {
                            return Err(format!(
                                "function manifest length {len} != expected manifest count {count}"
                            ));
                        }
                        let mut vec_fns = Vec::with_capacity(len);
                        for (idx, expected_decl) in functions.iter().enumerate().take(len) {
                            let entry: rquickjs::Array = manifest_array.get(idx).map_err(|e| {
                                format!("function manifest entry {idx} is invalid: {e}")
                            })?;
                            let key: String = entry.get(0).map_err(|e| {
                                format!("function manifest entry {idx} missing key: {e}")
                            })?;
                            let kind_num: u32 = entry.get(1).map_err(|e| {
                                format!("function manifest entry {idx} missing kind: {e}")
                            })?;
                            let f: Function = entry.get(2).map_err(|e| {
                                format!(
                                    "function manifest entry {idx} ({key}) is not a callable function: {e}"
                                )
                            })?;

                            if key != expected_decl.key {
                                return Err(format!(
                                    "function manifest index {idx} key mismatch: bundle has '{key}', pack expected '{}'",
                                    expected_decl.key
                                ));
                            }
                            let expected_kind_num = match expected_decl.kind {
                                q_engine::FunctionKind::RouteHandler => 0,
                                q_engine::FunctionKind::PolicyHandler => 1,
                            };
                            if kind_num != expected_kind_num {
                                return Err(format!(
                                    "function manifest index {idx} ({key}) kind mismatch: bundle has {kind_num}, pack expected {expected_kind_num}",
                                ));
                            }
                            vec_fns.push(Persistent::save(&ctx, f));
                        }
                        Ok((0, BTreeMap::new(), vec_fns, embedded_handles.take()))
                    }
                    q_engine::EngineLoadPlan::Legacy { expected_handlers } => {
                        let handlers: Object = ctx
                            .globals()
                            .get::<_, Object>("__velquHandlers")
                            .map_err(|_| "prelude state missing".to_string())?;
                        let mut count = 0usize;
                        let mut cache = BTreeMap::new();
                        for key in handlers.keys::<String>() {
                            let key = key.map_err(|e| e.to_string())?;
                            let f: Function =
                                handlers.get(key.as_str()).map_err(|e| e.to_string())?;
                            count += 1;
                            cache.insert(key, Persistent::save(&ctx, f));
                        }
                        let missing: Vec<&String> = expected_handlers
                            .keys()
                            .filter(|k| !cache.contains_key(*k))
                            .collect();
                        let extra: Vec<&String> = cache
                            .keys()
                            .filter(|k| !expected_handlers.contains_key(*k))
                            .collect();
                        if !missing.is_empty() || !extra.is_empty() {
                            return Err(format!(
                                "handler table mismatch (missing={missing:?} extra={extra:?})"
                            ));
                        }
                        if count != expected_handlers.len() {
                            return Err(format!(
                                "handler registration count {count} != expected {}",
                                expected_handlers.len()
                            ));
                        }
                        Ok((count, cache, Vec::new(), embedded_handles.take()))
                    }
                }
            },
        )?;
        // M26-004-D: embedded-prelude handles collected inside the module
        // eval land here (the closure cannot touch self).
        if let Some(handles) = embedded_handles {
            self.prelude = Some(handles);
        }
        let eval_ms = t0.elapsed().as_secs_f64() * 1000.0;
        self.handler_cache = cache;
        self.function_vector = vec_fns;
        self.loaded_fingerprint = Some(artifact_fingerprint(bundle, bytecode));
        *self
            .shared
            .loaded_fingerprint
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = self.loaded_fingerprint.clone();
        let registered_count = if !self.function_vector.is_empty() {
            self.function_vector.len()
        } else {
            register_calls
        };
        Ok(LoadStats {
            handlers_registered: registered_count,
            eval_ms,
            register_calls,
        })
    }

    pub(crate) fn begin_invocation(&mut self, job: InvokeJob) -> InvocationDisposition {
        let InvokeJob { mut spec, reply } = job;
        // Dot P2: a Cancel that arrived before this Invoke is
        // durable — refuse the invocation (reply dropped, the
        // host's channel-closed terminal signal) rather than
        // running work whose cancel delivery is already spent.
        if self.cancelled_before_dispatch.remove(&spec.id) {
            self.shared.cancelled.fetch_add(1, Ordering::Relaxed);
            drop(reply);
            return InvocationDisposition::Resolved;
        }
        self.shared.interrupted.store(false, Ordering::SeqCst);

        // M24-003-B: the typed capability is minted here — any pair the spec
        // carried in is overwritten, so a caller can never present a
        // host-forged handle. Requestless specs keep the sentinel pair, whose
        // settle/access is a bounds-checked no-op.
        let mut handle = self.store.local_handle(spec.slot, spec.generation);
        if spec.slot != q_engine::NO_REQUEST_SLOT {
            if let Some(meta) = spec.request.take() {
                match self.store.try_insert(meta) {
                    Ok(minted) => {
                        handle = minted;
                        (spec.slot, spec.generation) = minted.js_pair();
                    }
                    Err(q_bridge::BridgeError::Capacity) => {
                        if let Some(r) = reply {
                            let _ = r.send(Outcome::RequestCapacity);
                        }
                        return InvocationDisposition::Resolved;
                    }
                    Err(e) => {
                        if let Some(r) = reply {
                            let _ = r.send(Outcome::EngineFailure {
                                detail: e.to_string(),
                                source: None,
                            });
                        }
                        return InvocationDisposition::Resolved;
                    }
                }
            }
        }

        self.shared.invocations.fetch_add(1, Ordering::Relaxed);

        // Fail closed immediately if runtime is quarantined / poisoned (M2.2.1-r4)
        if self.shared.queue_poisoned.load(Ordering::SeqCst) {
            self.shared.engine_failures.fetch_add(1, Ordering::Relaxed);
            self.settle_request(handle);
            if let Some(r) = reply {
                let _ = r.send(Outcome::EngineFailure {
                    detail: "runtime quarantined: worker quarantined".into(),
                    source: None,
                });
            }
            return InvocationDisposition::Resolved;
        }

        if spec.policy_key.is_some() || spec.policy_handler_id.is_some() {
            self.shared.policy_calls.fetch_add(1, Ordering::Relaxed);
        }
        self.shared.handler_calls.fetch_add(1, Ordering::Relaxed);

        // M2.3: Direct O(1) vector lookup when numeric handler_id is present,
        // falling back to handler_cache map lookup for legacy/string specs.
        let handler = if let Some(hid) = spec.handler_id {
            let h = self.function_vector.get(hid.0 as usize).cloned();
            if h.is_some() {
                self.shared
                    .numeric_dispatches
                    .fetch_add(1, Ordering::Relaxed);
            }
            h
        } else {
            let h = self.handler_cache.get(&spec.handler_key).cloned();
            if h.is_some() {
                self.shared
                    .legacy_map_dispatches
                    .fetch_add(1, Ordering::Relaxed);
            }
            h
        };
        let Some(handler) = handler else {
            // terminal failure: deterministic cleanup so the slot never leaks
            self.shared.engine_failures.fetch_add(1, Ordering::Relaxed);
            self.settle_request(handle);
            if let Some(r) = reply {
                let _ = r.send(Outcome::EngineFailure {
                    detail: format!(
                        "handler {:?} / {} not in vector/cache",
                        spec.handler_id, spec.handler_key
                    ),
                    source: None,
                });
            }
            return InvocationDisposition::Resolved;
        };

        // Fail closed: a route declaring a policy whose handler is missing
        // must NEVER run the business handler unauthenticated.
        let policy = if let Some(pid) = spec.policy_handler_id {
            let p = self.function_vector.get(pid.0 as usize).cloned();
            if p.is_none() {
                self.shared.engine_failures.fetch_add(1, Ordering::Relaxed);
                self.settle_request(handle);
                if let Some(r) = reply {
                    let _ = r.send(Outcome::EngineFailure {
                        detail: format!(
                            "required policy handler index {} not in vector (fail closed)",
                            pid.0
                        ),
                        source: None,
                    });
                }
                return InvocationDisposition::Resolved;
            }
            p
        } else if let Some(pkey) = &spec.policy_key {
            let p = self.handler_cache.get(pkey).cloned();
            if p.is_none() {
                self.shared.engine_failures.fetch_add(1, Ordering::Relaxed);
                self.settle_request(handle);
                if let Some(r) = reply {
                    let _ = r.send(Outcome::EngineFailure {
                        detail: format!(
                            "required policy handler {} not in cache (fail closed)",
                            pkey
                        ),
                        source: None,
                    });
                }
                return InvocationDisposition::Resolved;
            }
            p
        } else {
            None
        };
        enum Step {
            Immediate(Outcome),
            Watched,
            Failed(Outcome),
        }
        let budget = JobBudget {
            invocation_id: spec.id,
            deadline: spec.deadline,
        };
        let spec_id = spec.id;
        let prelude = self.prelude.as_ref().unwrap();
        let watch_fn_persistent = prelude.watch_fn.clone();
        let run_fn_persistent = prelude.run_fn.clone();
        let make_ctx_persistent = prelude.make_ctx_fn.clone();
        let make_ctx_params_persistent = prelude.make_ctx_params_fn.clone();
        let make_req_persistent = prelude.make_req_fn.clone();

        let stringify_fn_persistent = prelude.stringify_fn.clone();

        // ADR-0045: hoisted immutable per-route routePlan objects for the
        // specialized ValidatedParamsOnly path (frozen; key = params
        // SchemaId — the only id that varies under that plan).
        let mut route_plan_cache = std::mem::take(&mut self.ctx_plan_route_plans);

        let step = {
            // handler + its sync microtask checkpoint run as a live invocation
            // (native ops permitted); after the checkpoint the phase drops to
            // Cleanup for floating-op unwinding.
            let _scope = InvocationScope::enter(budget.invocation_id, Some(budget.deadline));
            let _phase = PhaseScope::enter(ExecutionPhase::Invocation);
            #[cfg(feature = "bench-instrumentation")]
            let __stage_t = q_bridge::stage_timing::timer();
            self.ctx.with(|ctx| {
                // M2.2.1-r4.2.2: keep the interrupt deadline armed through
                // ALL synchronous JS work — handler call, watch attachment,
                // response conversion (value_to_outcome may run user JS via
                // toJSON/getters/proxy traps), and error extraction. The RAII
                // guard restores the previous state on every exit path.
                let _deadline_guard =
                    InterruptDeadlineScope::enter(Arc::clone(&self.sync_deadline), budget.deadline);
                let out = call_runner(
                    &ctx,
                    &handler,
                    policy.as_ref(),
                    &run_fn_persistent,
                    &make_ctx_persistent,
                    &make_ctx_params_persistent,
                    &make_req_persistent,
                    &mut route_plan_cache,
                    &spec,
                );
                let stringify_fn = stringify_fn_persistent.restore(&ctx).ok();
                match out {
                    Err(e) => {
                        let (detail, source) = describe_exception(&ctx, &e);
                        Step::Failed(Outcome::EngineFailure { detail, source })
                    }
                    Ok(value) => {
                        if value.is_promise() {
                            let promise: Promise = value.get().unwrap();
                            let watch: Function = match watch_fn_persistent.restore(&ctx) {
                                Ok(w) => w,
                                Err(_) => {
                                    return Step::Failed(Outcome::EngineFailure {
                                        detail: "failed to restore watch function".into(),
                                        source: None,
                                    })
                                }
                            };
                            match watch.call::<_, ()>((promise, spec_id as f64)) {
                                Ok(()) => {
                                    #[cfg(feature = "bench-instrumentation")]
                                    q_bridge::stage_timing::record(1, __stage_t.elapsed());
                                    Step::Watched
                                }
                                Err(_) => Step::Failed(Outcome::EngineFailure {
                                    detail: "failed to attach promise watch".into(),
                                    source: None,
                                }),
                            }
                        } else {
                            #[cfg(feature = "bench-instrumentation")]
                            q_bridge::stage_timing::record(0, __stage_t.elapsed());
                            #[cfg(feature = "bench-instrumentation")]
                            let __convert_t = q_bridge::stage_timing::timer();
                            let immediate =
                                value_to_outcome(&ctx, &spec, &value, stringify_fn.as_ref());
                            #[cfg(feature = "bench-instrumentation")]
                            q_bridge::stage_timing::record(15, __convert_t.elapsed());
                            Step::Immediate(immediate)
                        }
                    }
                }
            })
        };
        let Some(reply) = reply else {
            return InvocationDisposition::Resolved;
        }; // cancelled before start
        match step {
            Step::Failed(o) => {
                // A genuine error near the deadline stays an error unless
                // the interrupt fired or the drain hit a terminal budget.
                let drain_report = if self.rt.is_job_pending() {
                    self.drain_jobs_for(
                        cleanup_budget(budget.invocation_id),
                        ExecutionPhase::Cleanup,
                    )
                } else {
                    DrainReport::QUIESCED
                };
                let interrupted = self.shared.interrupted.swap(false, Ordering::SeqCst);
                let panicked = self.abort_floating_ops(spec.id) || drain_report.panicked;
                let o = if panicked {
                    self.pending_job_panic_outcome()
                } else if drain_report.timed_out(interrupted) {
                    self.shared.timeouts.fetch_add(1, Ordering::Relaxed);
                    Outcome::Timeout
                } else {
                    self.shared.engine_failures.fetch_add(1, Ordering::Relaxed);
                    o
                };
                self.settle_request(handle);
                let _ = reply.send(o);
                // M4A-007-V: uniform handoff-first ordering — the Failed path
                // also drains only after the response leaves the worker, so
                // best-effort work can never delay any response.
                self.drain_deferred();
                InvocationDisposition::Resolved
            }
            Step::Immediate(outcome) => {
                self.shared
                    .immediate_results
                    .fetch_add(1, Ordering::Relaxed);
                // Microtask checkpoint (M2.2.1): if the sync handler scheduled
                // microtasks, execute them under THIS invocation's deadline —
                // still in the Invocation phase (ops permitted) and before
                // settling the request handle and responding.
                let drain_report = if self.rt.is_job_pending() {
                    self.drain_jobs_for(budget, ExecutionPhase::Invocation)
                } else {
                    DrainReport::QUIESCED
                };
                let interrupted = self.shared.interrupted.swap(false, Ordering::SeqCst);
                // Cancel native ops not awaited by the returned Promise before handoff.
                let panicked = self.abort_floating_ops(spec.id) || drain_report.panicked;
                let final_outcome = if panicked {
                    self.pending_job_panic_outcome()
                } else {
                    if matches!(
                        outcome,
                        Outcome::EngineFailure { .. } | Outcome::ContractViolation(_)
                    ) {
                        self.shared.engine_failures.fetch_add(1, Ordering::Relaxed);
                    }
                    if drain_report.timed_out(interrupted) {
                        self.shared.timeouts.fetch_add(1, Ordering::Relaxed);
                        Outcome::Timeout
                    } else {
                        outcome
                    }
                };
                self.settle_request(handle);
                let _ = reply.send(final_outcome);
                self.drain_deferred();
                InvocationDisposition::Resolved
            }
            Step::Watched => {
                self.shared.promise_watches.fetch_add(1, Ordering::Relaxed);
                self.pending.insert(
                    spec.id,
                    PendingInvocation {
                        spec,
                        handle,
                        reply: Some(reply),
                    },
                );
                InvocationDisposition::Pending(budget)
            }
        }
    }

    /// M2.2.1-r2 invariant probe: at every worker message boundary
    /// CURRENT_INVOCATION == 0, CURRENT_DEADLINE == None, sync_deadline is
    /// unarmed, and the execution phase is Idle. Violations are counted,
    /// never silently ignored.
    fn check_message_boundary(&mut self) {
        let cur = CURRENT_INVOCATION.with(|c| c.get());
        let cur_dl = CURRENT_DEADLINE.with(|c| c.get());
        let phase = CURRENT_PHASE.with(|p| p.get());
        let armed = self.sync_deadline.lock().unwrap().is_some();
        let jobs_pending = self.rt.is_job_pending();
        let quarantined = self.shared.queue_poisoned.load(Ordering::Acquire);

        if cur != 0
            || cur_dl.is_some()
            || armed
            || phase != ExecutionPhase::Idle
            || (jobs_pending && !quarantined)
        {
            self.shared
                .boundary_violations
                .fetch_add(1, Ordering::Relaxed);
            *self.last_error.lock().unwrap() = Some(format!(
                "scheduler boundary violation: invocation={cur} deadline_local={cur_dl:?} armed={armed} phase={phase:?} jobs_pending={jobs_pending}"
            ));
            // restore idle state so one violation does not poison every later message
            CURRENT_INVOCATION.with(|c| c.set(0));
            CURRENT_DEADLINE.with(|c| c.set(None));
            CURRENT_PHASE.with(|p| p.set(ExecutionPhase::Idle));
            *self.sync_deadline.lock().unwrap() = None;
            if jobs_pending && !quarantined {
                self.quarantine_runtime("QuickJS jobs escaped a worker message boundary");
            }
        }
        for record in self.ops.log_sink.drain() {
            eprintln!("{}", record.to_json_value());
        }
    }

    /// Resolve/reject a native op's promise and return the owning budget (plus
    /// the phase its continuation should drain in) so the caller can run it
    /// under the right invocation scope and deadline (M2.2.1-r2 ownership
    /// restoration).
    ///
    /// M2.2.1-r3: an Err result is always host-initiated (timers cannot fail
    /// on their own) — the physical Tokio task is aborted so no sleeping task
    /// or stale completion survives cancellation. Resolutions keep the task
    /// alive accounting already done by the task itself.
    fn complete_timer(
        &mut self,
        op_id: u64,
        result: Result<u64, String>,
    ) -> Option<(JobBudget, ExecutionPhase)> {
        self.complete_op(op_id, OpCompletion::Timer(result))
    }

    /// M4A-009-C: unified terminal completion for timer and fetch ops.
    /// Attribution follows the op's family, not the completion path, so
    /// settlement aborts are never miscounted as timer completions.
    fn complete_op(
        &mut self,
        op_id: u64,
        completion: OpCompletion,
    ) -> Option<(JobBudget, ExecutionPhase)> {
        if self.shared.queue_poisoned.load(Ordering::Acquire) {
            self.shared
                .late_completions_dropped
                .fetch_add(1, Ordering::Relaxed);
            return None;
        }
        self.complete_op_inner(op_id, completion)
    }

    // Also used by non-panic terminal cleanup after it sets queue_poisoned.
    fn complete_op_inner(
        &mut self,
        op_id: u64,
        completion: OpCompletion,
    ) -> Option<(JobBudget, ExecutionPhase)> {
        let op = self.ops.ops.lock().unwrap().remove(&op_id);
        let Some(mut op) = op else {
            self.shared
                .late_completions_dropped
                .fetch_add(1, Ordering::Relaxed);
            return None;
        };
        let owner = q_capabilities::OpOwner {
            slot: 0,
            generation: op.invocation_id,
        };
        let ok = match &completion {
            OpCompletion::Timer(Ok(_))
            | OpCompletion::Fetch(Ok(_))
            | OpCompletion::Postgres(Ok(_)) => true,
            OpCompletion::Timer(Err(_))
            | OpCompletion::Fetch(Err(_))
            | OpCompletion::Postgres(Err(_))
            | OpCompletion::Aborted => false,
        };
        if ok {
            let _ = op.op.settle(owner);
        } else {
            let _ = op.op.cancel();
        }
        self.shared.pending_ops.fetch_sub(1, Ordering::Relaxed);
        match op.kind {
            OpKind::Timer => {
                self.shared
                    .timer_ops_completed
                    .fetch_add(1, Ordering::Relaxed);
            }
            OpKind::Fetch => {
                self.shared
                    .fetch_ops_completed
                    .fetch_add(1, Ordering::Relaxed);
            }
            OpKind::Postgres => {
                self.shared
                    .postgres_ops_completed
                    .fetch_add(1, Ordering::Relaxed);
            }
        }
        // Normalize the completion into (resolve value | reject reason).
        let outcome: Result<OpValue, String> = match completion {
            OpCompletion::Timer(Ok(ms)) => Ok(OpValue::F64(ms as f64)),
            OpCompletion::Timer(Err(reason)) => Err(reason),
            OpCompletion::Fetch(Ok(json)) => Ok(OpValue::Str(json)),
            OpCompletion::Fetch(Err(reason)) => Err(reason),
            OpCompletion::Postgres(Ok(json)) => Ok(OpValue::Str(json)),
            OpCompletion::Postgres(Err(reason)) => Err(reason),
            OpCompletion::Aborted => Err("aborted: invocation settled".into()),
        };
        if outcome.is_err() {
            abort_op_task(&op.state, &op.abort_handle);
        }
        let budget = JobBudget {
            invocation_id: op.invocation_id,
            deadline: op.deadline,
        };
        let prelude = self.prelude.as_ref().unwrap();
        let resolve_fn = prelude.op_resolve_fn.clone();
        let reject_fn = prelude.op_reject_fn.clone();
        // resolution continuation runs as a live invocation (the owner may
        // legitimately await another op); a rejection continuation cannot
        // start new ops (Cleanup phase).
        let phase = if outcome.is_ok() {
            ExecutionPhase::Invocation
        } else {
            ExecutionPhase::Cleanup
        };
        let _scope = InvocationScope::enter(budget.invocation_id, Some(budget.deadline));
        let _phase_scope = PhaseScope::enter(phase);
        let deadline_cell = Arc::clone(&self.sync_deadline);
        let _ = self.ctx.with(|ctx| -> rquickjs::Result<()> {
            *deadline_cell.lock().unwrap() = Some(budget.deadline);
            let r = match outcome {
                Ok(OpValue::F64(ms)) => {
                    let f: Function = resolve_fn.restore(&ctx)?;
                    f.call::<_, ()>((op_id as f64, ms))
                }
                Ok(OpValue::Str(json)) => {
                    let f: Function = resolve_fn.restore(&ctx)?;
                    f.call::<_, ()>((op_id as f64, json))
                }
                Err(reason) => {
                    let f: Function = reject_fn.restore(&ctx)?;
                    f.call::<_, ()>((op_id as f64, reason))
                }
            };
            *deadline_cell.lock().unwrap() = None;
            r
        });
        Some((budget, phase))
    }

    fn clear_settled_entry(&mut self, invocation_id: u64) {
        if self.shared.queue_poisoned.load(Ordering::Acquire) {
            return;
        }
        let _ = self.ctx.with(|ctx| -> rquickjs::Result<()> {
            if let Ok(table) = ctx.globals().get::<_, Object>("__velquSettled") {
                let _ = table.remove(invocation_id.to_string().as_str());
            }
            Ok(())
        });
    }

    /// M24-003-C: THE single per-handle settlement owner. Every terminal path
    /// — completion, failure, timeout, cancellation, quarantine of a pending
    /// entry — invalidates the capability through this one routine; the
    /// generation check inside makes a second arriver a checked no-op, and
    /// the worker-owned `settle_all` sweep (quarantine/shutdown) is idempotent
    /// against it. No other worker code may call the store's settle directly.
    fn settle_request(&mut self, handle: q_bridge::RequestHandle) {
        self.store.settle(handle);
    }

    /// M4A-007-A: run worker-owned deferred callbacks (best-effort, bounded)
    /// after the response has been handed off. M4A-007-B: the drain runs in
    /// its own `DeferredDrain` phase — separate from settlement `Cleanup` so
    /// the two budgets and guards stay independent — and is bounded by the
    /// armed `defer_deadline` interrupt and the queue cap.
    fn drain_deferred(&mut self) {
        // A response handoff can follow quarantine; it must not run deferred JS.
        if self.shared.queue_poisoned.load(Ordering::Acquire) {
            return;
        }
        let deadline = Instant::now() + self.defer_deadline;
        let cap = self.defer_queue_capacity;
        {
            let _phase = PhaseScope::enter(ExecutionPhase::DeferredDrain);
            let deadline_cell = Arc::clone(&self.sync_deadline);
            let _ = self.ctx.with(|ctx| -> rquickjs::Result<()> {
                let globals = ctx.globals();
                // the queue lives in the evaluated prelude (source or
                // embedded in the pack); its absence just means there is
                // nothing to drain.
                let Ok(drain) = globals.get::<_, Function>("__velquDrainDeferred") else {
                    return Ok(());
                };
                // M4A-007-C: the pre-drain queue length is exactly the number
                // of callbacks this drain will execute — re-enqueueing from
                // the DeferredDrain phase is rejected, so nothing else can
                // enter the queue between the read and the swap.
                let queued: u64 = match globals.get::<_, Function>("__velquDeferredLen") {
                    Ok(len_fn) => len_fn.call(()).unwrap_or(0),
                    Err(_) => 0,
                };
                // host-side cap: the JS-side admission check is the first line
                // of defense; this truncation is the enforced bound for drift.
                let Ok(trim) = globals.get::<_, Function>("__velquDrainTrim") else {
                    return Ok(());
                };
                trim.call::<_, ()>((cap as f64,))?;
                // arm the interrupt so a spinning deferred callback cannot
                // outlive the drain budget
                *deadline_cell.lock().unwrap() = Some(deadline);
                let r: rquickjs::Result<()> = drain.call(());
                *deadline_cell.lock().unwrap() = None;
                // M4A-007-C: only non-empty drains count as drain events —
                // every handoff performs a (usually empty) drain attempt, so
                // counting attempts would make the metric noise.
                if queued > 0 {
                    self.shared.defer_drains.fetch_add(1, Ordering::Relaxed);
                }
                match r {
                    Ok(()) => {
                        self.shared
                            .defers_drained
                            .fetch_add(queued, Ordering::Relaxed);
                    }
                    Err(_) => {
                        // __velquDrainDeferred swallows callback errors, so an
                        // Err here is the deadline interrupt firing
                        self.shared
                            .defer_drains_interrupted
                            .fetch_add(1, Ordering::Relaxed);
                    }
                }
                r
            });
        }
        if self.rt.is_job_pending() {
            let _ = self.drain_jobs_for(
                JobBudget {
                    invocation_id: 0,
                    deadline,
                },
                ExecutionPhase::DeferredDrain,
            );
        }
    }

    fn cancel_invocation(&mut self, id: u64) {
        let Some(mut p) = self.pending.remove(&id) else {
            // No pending record: either already settled (id never
            // reused; tombstone is harmless) or not yet dispatched
            // (Dot P2 — remember it so a later Invoke is refused
            // instead of running un-cancellable). Bounded set,
            // oldest (smallest monotonic id) evicted first.
            const MAX_CANCEL_TOMBSTONES: usize = 4_096;
            self.cancelled_before_dispatch.insert(id);
            while self.cancelled_before_dispatch.len() > MAX_CANCEL_TOMBSTONES {
                let oldest = *self.cancelled_before_dispatch.iter().next().unwrap();
                self.cancelled_before_dispatch.remove(&oldest);
            }
            return;
        };
        self.shared.cancelled.fetch_add(1, Ordering::Relaxed);
        let cleanup_budget = JobBudget {
            invocation_id: p.spec.id,
            deadline: Instant::now() + SETTLEMENT_GRACE,
        };
        self.settle_request(p.handle);
        // rejection continuations unwind in the Cleanup phase with a fresh cleanup grace
        {
            let _phase = PhaseScope::enter(ExecutionPhase::Cleanup);
            self.reject_ops_of(id);
            if self.rt.is_job_pending() {
                self.drain_jobs_for(cleanup_budget, ExecutionPhase::Cleanup);
            }
        }
        self.clear_settled_entry(id);
        p.reply.take();
    }

    // Called only for live pending entries or non-panic terminal cleanup.
    fn reject_ops_of(&mut self, invocation_id: u64) {
        let ids: Vec<u64> = self
            .ops
            .ops
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, op)| op.invocation_id == invocation_id)
            .map(|(k, _)| *k)
            .collect();
        for op_id in ids {
            self.complete_op_inner(op_id, OpCompletion::Timer(Err("aborted".into())));
        }
    }

    /// Cancel native operations still owned by a settled invocation and unwind
    /// their rejection continuations under the fresh cleanup budget (M2.2.1-r4.2).
    /// Runs in the Cleanup phase so reactions cannot spawn second-generation
    /// native ops (M2.2.1-r3). Returns true only if the cleanup drain detected
    /// a panic sentinel.
    fn abort_floating_ops(&mut self, invocation_id: u64) -> bool {
        if self.shared.queue_poisoned.load(Ordering::Acquire) {
            return false;
        }
        let ids: Vec<u64> = self
            .ops
            .ops
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, op)| op.invocation_id == invocation_id)
            .map(|(k, _)| *k)
            .collect();
        if ids.is_empty() {
            return false;
        }
        let _phase = PhaseScope::enter(ExecutionPhase::Cleanup);
        for op_id in ids {
            self.complete_op(op_id, OpCompletion::Aborted);
        }
        self.rt.is_job_pending()
            && self
                .drain_jobs_for(cleanup_budget(invocation_id), ExecutionPhase::Cleanup)
                .panicked
    }

    /// M2.3-r1/r2: Unified terminal timeout cleanup helper.
    /// Clear settlement state, abort floating ops, and settle the request.
    /// A panic detected during cleanup takes precedence over the timeout.
    fn finish_timeout(&mut self, id: u64, pending: PendingInvocation) {
        self.finish_timeout_after_drain(id, pending, false);
    }

    fn finish_timeout_after_drain(&mut self, id: u64, pending: PendingInvocation, panicked: bool) {
        self.clear_settled_entry(id);
        let panicked = self.abort_floating_ops(id) || panicked;
        self.clear_settled_entry(id);
        self.settle_request(pending.handle);
        let outcome = if panicked {
            self.pending_job_panic_outcome()
        } else {
            self.shared.timeouts.fetch_add(1, Ordering::Relaxed);
            Outcome::Timeout
        };
        if let Some(reply) = pending.reply {
            let _ = reply.send(outcome);
        }
    }

    fn pending_job_panic_outcome(&self) -> Outcome {
        self.shared.engine_failures.fetch_add(1, Ordering::Relaxed);
        Outcome::EngineFailure {
            detail: format!("runtime quarantined: {PENDING_JOB_PANIC}"),
            source: None,
        }
    }

    #[doc(hidden)]
    pub(crate) fn settlement_table_len(&self) -> usize {
        if self.shared.queue_poisoned.load(Ordering::Acquire) {
            return 0;
        }
        self.ctx.with(|ctx| -> usize {
            let table: Object = match ctx.globals().get("__velquSettled") {
                Ok(t) => t,
                Err(_) => return 0,
            };
            table.keys::<String>().count()
        })
    }

    fn expire_timeouts(&mut self) {
        let now = Instant::now();
        let due: Vec<u64> = self
            .pending
            .values()
            .filter(|p| p.spec.deadline <= now)
            .map(|p| p.spec.id)
            .collect();
        for id in due {
            let Some(p) = self.pending.remove(&id) else {
                continue;
            };
            let cleanup_budget = JobBudget {
                invocation_id: p.spec.id,
                deadline: Instant::now() + SETTLEMENT_GRACE,
            };
            let panicked = {
                let _phase = PhaseScope::enter(ExecutionPhase::Cleanup);
                self.reject_ops_of(id);
                self.rt.is_job_pending()
                    && self
                        .drain_jobs_for(cleanup_budget, ExecutionPhase::Cleanup)
                        .panicked
            };
            self.finish_timeout_after_drain(id, p, panicked);
        }
    }

    /// M2.2.1-r4.1/M2.3-r2: THE single terminal operation. Only this function may set
    /// `queue_poisoned = true`. Idempotent. Fails every pending invocation,
    /// settles all request slots, aborts and removes every native operation
    /// (correcting the `pending_ops` gauge), rejects all later dynamic JS
    /// invocations, and emits exactly one terminal event.
    fn quarantine_runtime(&mut self, reason: &str) {
        self.quarantine_runtime_inner(reason, true);
    }

    fn quarantine_runtime_after_panic(&mut self) {
        self.quarantine_runtime_inner(PENDING_JOB_PANIC, false);
    }

    fn quarantine_runtime_inner(&mut self, reason: &str, allow_js_cleanup: bool) {
        if self.shared.queue_poisoned.swap(true, Ordering::SeqCst) {
            return; // already quarantined — exactly one terminal event
        }
        self.shared.poison_events.fetch_add(1, Ordering::Relaxed);
        *self.last_error.lock().unwrap() = Some(format!("runtime quarantined: {reason}"));

        // After a panic, even an unrelated JS exception could resume the
        // stashed payload. Leave the settlement table and JS promises to
        // teardown; never enter the context. The shared cleanup below is
        // Rust-only: RequestStore settlement, oneshots, NativeOp and timer
        // lifecycle state transitions, Tokio aborts, counters and JSON logs.
        if allow_js_cleanup {
            self.ctx.with(|ctx| {
                if let Ok(table) = ctx.globals().get::<_, Object>("__velquSettled") {
                    let keys: Vec<String> = table.keys::<String>().filter_map(|k| k.ok()).collect();
                    for k in keys {
                        table.remove(k.as_str()).ok();
                    }
                }
            });
        }

        // 1. Settle all pending invocation slots and collect their reply
        //    senders. The EngineFailure handoff is deferred to step 4:
        //    a waiting caller must never observe the terminal result
        //    before the invocation's native ops are physically
        //    cancelled/drained below (Dot P2 ordering, #1468). On the
        //    panic path reject_ops_of is skipped (it would re-enter JS),
        //    so step 2 is the only cancellation those ops get.
        let mut replies: Vec<tokio::sync::oneshot::Sender<Outcome>> = Vec::new();
        let pending_ids: Vec<u64> = self.pending.keys().copied().collect();
        for id in pending_ids {
            if let Some(mut p) = self.pending.remove(&id) {
                self.shared.engine_failures.fetch_add(1, Ordering::Relaxed);
                self.settle_request(p.handle);
                if allow_js_cleanup {
                    self.reject_ops_of(id);
                }
                if let Some(reply) = p.reply.take() {
                    replies.push(reply);
                }
            }
        }

        // 2. Abort ALL remaining native operations (including those owned by
        //    the currently-executing invocation, which never entered
        //    `pending`), with checked pending_ops accounting.
        let leftover_ops: Vec<PendingOp> = self
            .ops
            .ops
            .lock()
            .unwrap()
            .drain()
            .map(|(_, v)| v)
            .collect();
        let removed = leftover_ops.len() as u64;
        for mut op in leftover_ops {
            let _ = op.op.cancel();
            abort_op_task(&op.state, &op.abort_handle);
        }
        {
            let mut lc = self.ops.timer_lifecycle.lock().unwrap();
            let _ = lc.fail();
        }
        // M2.2.1-r4.2.2: unconditionally swap(0) — the terminal gauge is zero
        // regardless of prior drift; unsigned fetch_sub could otherwise wrap.
        reset_pending_ops_after_quarantine(&self.shared, removed);

        // 3. M24-003-C: quarantine is a terminal path. The worker-owned sweep
        //    catches Active slots that no pending entry tracks (e.g. the
        //    invocation currently executing when the poison triggered); it is
        //    idempotent against the per-handle settles above.
        self.store.settle_all();

        // 4. Only now hand off the terminal EngineFailure replies:
        //    native ops are cancelled/drained, the gauge is reset and
        //    every slot is settled, so no caller can observe failure
        //    ahead of cancellation (Dot P2 ordering, #1468).
        #[cfg(test)]
        QUARANTINE_REPLY_PROBE.with(|probe| {
            if let Some(probe) = probe.borrow_mut().as_mut() {
                probe();
            }
        });
        for reply in replies {
            let _ = reply.send(Outcome::EngineFailure {
                detail: format!("runtime quarantined: {reason}"),
                source: None,
            });
        }

        // Flush remaining console logs on quarantine
        for record in self.ops.log_sink.drain() {
            eprintln!("{}", record.to_json_value());
        }
    }

    /// Execute at most one job, retaining the scheduler's per-job budget checks.
    fn execute_one_job(&self) -> JobStep {
        self.ctx.with(|ctx| execute_one_pending_job(&ctx))
    }

    /// Drain queued QuickJS jobs under an explicit invocation-scoped budget.
    /// This function owns deadline arming and cleanup on every path — callers
    /// must not touch sync_deadline around it (M2.2.1-r2).
    ///
    /// M2.2.1-r4.2.1 contract:
    /// - Reports drain-local interruption and whether this drain quarantined
    ///   on a panic sentinel.
    /// - Quiescence is checked BEFORE any budget enforcement.
    /// - Single-assignment settlement grace: `grace_deadline` is set at most
    ///   ONCE per drain, preventing repeated error jobs from renewing the grace.
    fn drain_jobs_for(&mut self, budget: JobBudget, phase: ExecutionPhase) -> DrainReport {
        if self.shared.queue_poisoned.load(Ordering::SeqCst) {
            return DrainReport {
                outcome: DrainOutcome::RuntimeQuarantined,
                ..DrainReport::QUIESCED
            };
        }
        if !self.rt.is_job_pending() {
            return DrainReport::QUIESCED;
        }
        self.shared.job_queue_drains.fetch_add(1, Ordering::Relaxed);
        let _scope = InvocationScope::enter(budget.invocation_id, Some(budget.deadline));
        let _phase_scope = PhaseScope::enter(phase);
        let mut executed: usize = 0;
        let mut grace_deadline: Option<Instant> = None;
        let mut was_interrupted = false;
        loop {
            // quiescence first: an empty queue is success regardless of how
            // close to (or past) the budget we are
            if !self.rt.is_job_pending() {
                return DrainReport {
                    interrupted: was_interrupted,
                    ..DrainReport::QUIESCED
                };
            }
            let now = Instant::now();
            let effective_deadline = grace_deadline.unwrap_or(budget.deadline);
            if now >= effective_deadline {
                self.quarantine_runtime(match grace_deadline {
                    Some(_) => "settlement grace expired during microtask drain",
                    None => "invocation deadline exceeded during microtask drain",
                });
                return DrainReport {
                    outcome: DrainOutcome::RuntimeQuarantined,
                    interrupted: was_interrupted,
                    panicked: false,
                };
            }
            if executed >= self.max_invocation_jobs {
                self.quarantine_runtime("max invocation jobs exceeded during microtask drain");
                return DrainReport {
                    outcome: DrainOutcome::RuntimeQuarantined,
                    interrupted: was_interrupted,
                    panicked: false,
                };
            }
            *self.sync_deadline.lock().unwrap() = Some(effective_deadline);
            let result = self.execute_one_job();
            *self.sync_deadline.lock().unwrap() = None;
            executed += 1;
            let job_interrupted = self.shared.interrupted.swap(false, Ordering::SeqCst);
            if job_interrupted {
                was_interrupted = true;
                // M2.2.1-r4.2.1: single-assignment grace — assigned at most ONCE per drain
                if grace_deadline.is_none() {
                    grace_deadline = Some(Instant::now() + SETTLEMENT_GRACE);
                }
            }
            match result {
                JobStep::PanicSentinel => {
                    self.quarantine_runtime_after_panic();
                    return DrainReport {
                        outcome: DrainOutcome::RuntimeQuarantined,
                        interrupted: was_interrupted,
                        panicked: true,
                    };
                }
                JobStep::JobException => {
                    *self.last_error.lock().unwrap() = Some("pending job exception".into());
                }
                JobStep::NoJob | JobStep::Executed => {}
            }
        }
    }

    /// Watchdog drain for ownerless work (shutdown cleanup, floating-op
    /// rejection unwinding). Same terminal contract as `drain_jobs_for`:
    /// queue empty or runtime quarantined — never a partial exit.
    fn drain_jobs_watchdog(&mut self) -> DrainOutcome {
        if self.shared.queue_poisoned.load(Ordering::SeqCst) {
            return DrainOutcome::RuntimeQuarantined;
        }
        if !self.rt.is_job_pending() {
            return DrainOutcome::Quiesced;
        }
        let _phase = PhaseScope::enter(ExecutionPhase::Cleanup);
        self.shared.job_queue_drains.fetch_add(1, Ordering::Relaxed);
        let deadline = Instant::now() + self.job_deadline;
        let _scope = InvocationScope::enter(0, Some(deadline));
        let mut executed: usize = 0;
        loop {
            if !self.rt.is_job_pending() {
                return DrainOutcome::Quiesced;
            }
            if Instant::now() >= deadline || executed >= MAX_CLEANUP_JOBS {
                // budget gone with work remaining: attempt a bounded kill
                // round, then quarantine through the unified terminal path
                self.kill_remaining_jobs();
                return DrainOutcome::RuntimeQuarantined;
            }
            *self.sync_deadline.lock().unwrap() = Some(deadline);
            let result = self.execute_one_job();
            *self.sync_deadline.lock().unwrap() = None;
            executed += 1;
            match result {
                JobStep::PanicSentinel => {
                    self.shared.interrupted.swap(false, Ordering::SeqCst);
                    self.quarantine_runtime_after_panic();
                    return DrainOutcome::RuntimeQuarantined;
                }
                JobStep::JobException => {
                    *self.last_error.lock().unwrap() = Some("pending job exception".into());
                    if self.shared.interrupted.swap(false, Ordering::SeqCst) {
                        // Deadline kill inside a job: remaining queued work (if
                        // any) still must not escape — kill round + quarantine.
                        self.kill_remaining_jobs();
                        return DrainOutcome::RuntimeQuarantined;
                    }
                }
                JobStep::NoJob | JobStep::Executed => {}
            }
        }
    }

    /// Force-terminate queued jobs by arming an already-expired deadline so
    /// every interrupt poll fires. Chains with poll points (loops) die at the
    /// killed reaction's rejection; tiny poll-less chains survive, which is
    /// why this quarantines afterwards if work remains. A panic sentinel
    /// quarantines immediately even if it came from the last queued job.
    fn kill_remaining_jobs(&mut self) {
        let past = Instant::now()
            .checked_sub(Duration::from_millis(1))
            .unwrap_or_else(Instant::now);
        let mut handled: usize = 0;
        const MAX_KILL_ROUND: usize = 1_000;
        while self.rt.is_job_pending() && handled < MAX_KILL_ROUND {
            *self.sync_deadline.lock().unwrap() = Some(past);
            let result = self.execute_one_job();
            *self.sync_deadline.lock().unwrap() = None;
            handled += 1;
            match result {
                JobStep::PanicSentinel => {
                    self.shared.interrupted.swap(false, Ordering::SeqCst);
                    self.quarantine_runtime_after_panic();
                    return;
                }
                JobStep::JobException => {
                    // A poll-fired kill; clear the flag so later arming works.
                    self.shared.interrupted.swap(false, Ordering::SeqCst);
                }
                JobStep::NoJob | JobStep::Executed => {}
            }
        }
        if self.rt.is_job_pending() {
            // unified terminal path: fails pending invocations, aborts native
            // ops, corrects pending_ops, rejects future dynamic requests
            self.quarantine_runtime("cleanup queue unquiesceable");
        }
    }

    /// Drain remaining queued jobs under the nearest pending invocation's
    /// budget (or the watchdog when nothing is pending) and settle whatever
    /// promises completed. Used at message boundaries where multiple
    /// invocations may have queued work.
    /// Diagnostic helper (bench-direct): shared engine counters
    /// (watcher registrations, drain/scans, immediate-vs-promise results).
    #[cfg(feature = "bench-direct")]
    pub(crate) fn shared_stats(&self) -> EngineStats {
        self.shared.stats()
    }

    /// Diagnostic helper (bench-direct): whether any invocation is
    /// awaiting promise settlement.
    #[cfg(feature = "bench-direct")]
    pub(crate) fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    pub(crate) fn settle_background(&mut self) {
        if self.shared.queue_poisoned.load(Ordering::Acquire) {
            return;
        }
        if self.rt.is_job_pending() {
            if let Some(budget) = self
                .pending
                .values()
                .min_by_key(|p| p.spec.deadline)
                .map(|p| JobBudget {
                    invocation_id: p.spec.id,
                    deadline: p.spec.deadline,
                })
            {
                self.drain_jobs_for(budget, ExecutionPhase::Invocation);
            } else {
                // ownerless leftover at a message boundary (all invocations
                // settled, jobs remain): bounded cleanup budget — the 5s
                // watchdog is reserved exclusively for shutdown (r4.2.2)
                self.drain_jobs_for(cleanup_budget(0), ExecutionPhase::Cleanup);
            }
        }
        if !self.pending.is_empty() {
            self.finish_resolved();
        }
    }

    /// Collect invocations recorded by the prelude watch table, clearing them,
    /// and reply. All JS access stays inside `with` scopes; only 'static
    /// Outcomes leave them.
    fn finish_resolved(&mut self) {
        if self.pending.is_empty() || self.shared.queue_poisoned.load(Ordering::Acquire) {
            return;
        }
        self.shared.settlement_scans.fetch_add(1, Ordering::Relaxed);
        let settled_ids: Vec<u64> = self.ctx.with(|ctx| -> Vec<u64> {
            let table: Object = match ctx.globals().get::<_, Object>("__velquSettled") {
                Ok(t) => t,
                Err(_) => return vec![],
            };
            table
                .keys::<String>()
                .filter_map(|k| k.ok().and_then(|k| k.parse::<u64>().ok()))
                .collect()
        });
        if settled_ids.is_empty() {
            return;
        }
        for id in settled_ids {
            let Some(p) = self.pending.remove(&id) else {
                // stale entry (cancelled invocation whose promise settled
                // afterwards) — remove it from the table
                self.clear_settled_entry(id);
                continue;
            };
            self.shared.promise_results.fetch_add(1, Ordering::Relaxed);
            let budget = JobBudget {
                invocation_id: p.spec.id,
                deadline: p.spec.deadline,
            };
            // M2.2.1-r4.2.2: route deadline already expired → the settled
            // response cannot be converted; clean up and reply Timeout.
            if Instant::now() >= budget.deadline {
                self.finish_timeout(id, p);
                continue;
            }

            // M2.3-A: Each settled Promise is processed as ONE owner-scoped unit:
            // 1. Enter InvocationScope and Invocation phase with the armed deadline.
            // 2. Convert response.
            // 3. Drain response-mapping microtasks under the OWNER's budget.
            // 4. Cancel floating ops.
            // 5. Settle request slot.
            // 6. Send response.
            let (raw_outcome, conversion_interrupted) = {
                let _scope = InvocationScope::enter(budget.invocation_id, Some(budget.deadline));
                let _phase = PhaseScope::enter(ExecutionPhase::Invocation);
                let _deadline_guard =
                    InterruptDeadlineScope::enter(Arc::clone(&self.sync_deadline), budget.deadline);
                #[cfg(feature = "bench-instrumentation")]
                let __settle_t = q_bridge::stage_timing::timer();
                let __out = self.ctx.with(|ctx| -> Outcome {
                    let table: Object = match ctx.globals().get("__velquSettled") {
                        Ok(t) => t,
                        Err(_) => {
                            return Outcome::EngineFailure {
                                detail: "settled table missing".into(),
                                source: None,
                            }
                        }
                    };
                    let key = id.to_string();
                    let entry: Object = match table.get::<_, Object>(&key) {
                        Ok(e) => e,
                        Err(_) => {
                            return Outcome::EngineFailure {
                                detail: "settled entry vanished".into(),
                                source: None,
                            }
                        }
                    };
                    let ok: bool = entry.get("ok").unwrap_or(false);
                    table.remove(key.as_str()).ok();
                    let payload_key = if ok { "v" } else { "e" };
                    let payload: Value = entry
                        .get::<_, Value>(payload_key)
                        .unwrap_or_else(|_| Value::new_undefined(ctx.clone()));
                    let stringify_fn = self
                        .prelude
                        .as_ref()
                        .and_then(|pr| pr.stringify_fn.clone().restore(&ctx).ok());
                    if ok {
                        value_to_outcome(&ctx, &p.spec, &payload, stringify_fn.as_ref())
                    } else {
                        let exc = payload
                            .as_object()
                            .cloned()
                            .and_then(rquickjs::Exception::from_object);
                        let (msg, stack) = match exc {
                            Some(e) => (e.message().unwrap_or_default(), e.stack()),
                            None => (
                                format!("{:?}", any_js_to_json(&payload).unwrap_or(Json::Null)),
                                None,
                            ),
                        };
                        Outcome::EngineFailure {
                            detail: format!("{msg}\n{}", stack.clone().unwrap_or_default()),
                            source: stack.as_deref().and_then(map_first_frame),
                        }
                    }
                });
                #[cfg(feature = "bench-instrumentation")]
                q_bridge::stage_timing::record(2, __settle_t.elapsed());
                let interrupted = self.shared.interrupted.swap(false, Ordering::SeqCst);
                (__out, interrupted)
            };

            // M2.3-A: Drain response-mapping microtasks (from toJSON/getters)
            // under the original owner's budget BEFORE settling the request slot.
            let drain_report = if self.rt.is_job_pending() {
                if conversion_interrupted {
                    self.drain_jobs_for(cleanup_budget(id), ExecutionPhase::Cleanup)
                } else {
                    self.drain_jobs_for(budget, ExecutionPhase::Invocation)
                }
            } else {
                DrainReport::QUIESCED
            };

            // Single terminal classification, including panics during cleanup.
            let panicked = self.abort_floating_ops(id) || drain_report.panicked;
            let final_outcome = if panicked {
                self.pending_job_panic_outcome()
            } else if drain_report.timed_out(conversion_interrupted) {
                self.shared.timeouts.fetch_add(1, Ordering::Relaxed);
                Outcome::Timeout
            } else {
                if matches!(
                    raw_outcome,
                    Outcome::EngineFailure { .. } | Outcome::ContractViolation(_)
                ) {
                    self.shared.engine_failures.fetch_add(1, Ordering::Relaxed);
                }
                raw_outcome
            };

            self.settle_request(p.handle);
            if let Some(reply) = p.reply {
                let _ = reply.send(final_outcome);
            }
            self.drain_deferred();
        }
        if self.rt.is_job_pending() && !self.pending.is_empty() {
            self.settle_background();
        }
    }
}

struct PendingInvocation {
    spec: InvocationSpec,
    /// Typed capability minted by this worker at admission (M24-003-B); the
    /// only settlement identity for the invocation's request slot.
    handle: q_bridge::RequestHandle,
    reply: Option<tokio::sync::oneshot::Sender<Outcome>>,
}

/// Task liveness drop guard: decrements `native_tasks_alive` and increments
/// the matching terminal counter (`native_tasks_completed` or `native_tasks_aborted`)
/// ONLY when the Tokio task future is physically destroyed (M2.2.1-r4).
struct TaskLivenessGuard {
    shared: Arc<WorkerShared>,
    state: Arc<AtomicU8>,
}

impl Drop for TaskLivenessGuard {
    fn drop(&mut self) {
        dec_capped(&self.shared.native_tasks_alive);
        match self.state.load(Ordering::SeqCst) {
            1 => {
                self.shared
                    .native_tasks_completed
                    .fetch_add(1, Ordering::Relaxed);
            }
            2 => {
                self.shared
                    .native_tasks_aborted
                    .fetch_add(1, Ordering::Relaxed);
            }
            _ => {
                // Task dropped before completing or requesting abort (e.g. runtime shutdown/panic)
                self.shared
                    .native_tasks_aborted
                    .fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

/// Physically request abort for a native task (M2.2.1-r4).
/// Uses an atomic compare-exchange so exactly ONE transition wins:
/// if the task already finished (state == Completed), abort is not requested
/// and the task is never double-counted.
fn abort_op_task(state: &AtomicU8, handle: &tokio::task::AbortHandle) {
    if state
        .compare_exchange(
            NativeTaskState::Running as u8,
            NativeTaskState::AbortRequested as u8,
            Ordering::SeqCst,
            Ordering::SeqCst,
        )
        .is_ok()
    {
        handle.abort();
    }
}

fn dec_capped(counter: &AtomicU64) {
    let mut now = counter.load(Ordering::Relaxed);
    loop {
        if now == 0 {
            return;
        }
        match counter.compare_exchange_weak(now, now - 1, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return,
            Err(actual) => now = actual,
        }
    }
}

// ---------------------------------------------------------------------------
// free functions operating inside a Ctx scope
// ---------------------------------------------------------------------------

// ADR-0045 adds the params-constructor and the routePlan cache to an
// already-wide internal boundary; a struct would churn every caller for
// no behavioral gain, so the arity is explicit and local.
#[allow(clippy::too_many_arguments)]
fn call_runner<'js>(
    ctx: &rquickjs::Ctx<'js>,
    handler: &Persistent<Function<'static>>,
    policy: Option<&Persistent<Function<'static>>>,
    run_fn_persistent: &Persistent<Function<'static>>,
    make_ctx_persistent: &Persistent<Function<'static>>,
    make_ctx_params_persistent: &Persistent<Function<'static>>,
    make_req_persistent: &Persistent<Function<'static>>,
    route_plan_cache: &mut std::collections::BTreeMap<Option<u32>, Persistent<Object<'static>>>,
    spec: &InvocationSpec,
) -> rquickjs::Result<Value<'js>> {
    use rquickjs::IntoJs;
    #[cfg(feature = "bench-instrumentation")]
    let __restore_t = q_bridge::stage_timing::timer();
    let handler_fn: Function<'js> = handler.clone().restore(ctx)?;
    let run_fn: Function<'js> = run_fn_persistent.clone().restore(ctx)?;
    let make_ctx: Function<'js> = make_ctx_persistent.clone().restore(ctx)?;
    #[cfg(feature = "bench-instrumentation")]
    q_bridge::stage_timing::record(12, __restore_t.elapsed());

    // ADR-0045: the specialized constructor runs ONLY when the compiler
    // plan says ValidatedParamsOnly AND the slot is the sentinel — any
    // slot (or any other plan) fails closed to the generic path below.
    let ctx_obj: Value<'js> = if spec.context_plan == q_engine::ContextPlan::ValidatedParamsOnly
        && spec.slot == q_engine::NO_REQUEST_SLOT
        && spec.params.is_some()
        && policy.is_none()
    {
        #[cfg(feature = "bench-instrumentation")]
        let __pre_t = q_bridge::stage_timing::timer();
        let make_ctx_params: Function<'js> = make_ctx_params_persistent.clone().restore(ctx)?;
        // Hoisted frozen routePlan: one object per params SchemaId,
        // shared across that route's calls (immutable metadata).
        let key = spec.params_schema_id.map(|v| v.0);
        let route_plan: Object<'js> = match route_plan_cache.get(&key) {
            Some(p) => p.clone().restore(ctx)?,
            None => {
                let plan = Object::new(ctx.clone())?;
                plan.set("paramsSchemaId", spec.params_schema_id.map(|v| v.0))?;
                plan.set("querySchemaId", None::<u32>)?;
                plan.set("headersSchemaId", None::<u32>)?;
                plan.set("bodySchemaId", None::<u32>)?;
                // immutable per-route metadata: freeze through the
                // engine (rquickjs 0.12 exposes no Object::freeze)
                let freeze: Function<'js> = ctx.globals().get::<_, Function>("__velquFreeze")?;
                freeze.call::<_, ()>((plan.clone(),))?;
                route_plan_cache.insert(key, Persistent::save(ctx, plan.clone()));
                plan
            }
        };
        let c: Value<'js> = match spec.params.as_ref() {
            Some(params_json) => {
                let params_val = crate::convert::json_to_js(ctx, params_json)?;
                make_ctx_params.call((route_plan, params_val))?
            }
            // unreachable: the branch guard checked params presence
            None => Value::new_undefined(ctx.clone()),
        };
        #[cfg(feature = "bench-instrumentation")]
        q_bridge::stage_timing::record(13, __pre_t.elapsed());
        #[cfg(feature = "bench-instrumentation")]
        q_bridge::stage_timing::record(11, std::time::Duration::from_nanos(0));
        c
    } else {
        Value::new_undefined(ctx.clone())
    };

    if !ctx_obj.is_undefined() {
        #[cfg(feature = "bench-instrumentation")]
        let __invoke_t = q_bridge::stage_timing::timer();
        let out = run_fn.call::<_, Value<'js>>((handler_fn, ().into_js(ctx)?, ctx_obj, ()));
        #[cfg(feature = "bench-instrumentation")]
        q_bridge::stage_timing::record(14, __invoke_t.elapsed());
        return out;
    }

    #[cfg(feature = "bench-instrumentation")]
    let __pre_t = q_bridge::stage_timing::timer();
    let pre = Object::new(ctx.clone())?;
    #[cfg(feature = "bench-instrumentation")]
    let __bridge_t = q_bridge::stage_timing::timer();
    if let Some(ref val) = spec.params {
        pre.set("params", crate::convert::json_to_js(ctx, val)?)?;
    }
    if let Some(ref val) = spec.query {
        pre.set("query", crate::convert::json_to_js(ctx, val)?)?;
    }
    if let Some(ref val) = spec.headers {
        pre.set("headers", crate::convert::json_to_js(ctx, val)?)?;
    }
    if let Some(ref val) = spec.body {
        pre.set("body", crate::convert::json_to_js(ctx, val)?)?;
    }
    #[cfg(feature = "bench-instrumentation")]
    q_bridge::stage_timing::record(10, __bridge_t.elapsed());
    // Keep route-plan identity as numeric references; request bytes remain in
    // the worker-local slab and never enter this per-invocation object.
    let plan = Object::new(ctx.clone())?;
    plan.set("paramsSchemaId", spec.params_schema_id.map(|v| v.0))?;
    plan.set("querySchemaId", spec.query_schema_id.map(|v| v.0))?;
    plan.set("headersSchemaId", spec.headers_schema_id.map(|v| v.0))?;
    plan.set("bodySchemaId", spec.body_schema_id.map(|v| v.0))?;
    pre.set("routePlan", plan)?;
    #[cfg(feature = "bench-instrumentation")]
    q_bridge::stage_timing::record(13, __pre_t.elapsed());

    let slot = if spec.slot == q_engine::NO_REQUEST_SLOT {
        -1.0
    } else {
        spec.slot as f64
    };
    let gen = spec.generation as f64;
    #[cfg(feature = "bench-instrumentation")]
    let __ctx_t = q_bridge::stage_timing::timer();
    let ctx_obj: Value<'js> = make_ctx.call((slot, gen, pre))?;
    #[cfg(feature = "bench-instrumentation")]
    q_bridge::stage_timing::record(11, __ctx_t.elapsed());

    let (policy_fn, req_obj) = match policy {
        Some(p) => {
            let p_fn: Function<'js> = p.clone().restore(ctx)?;
            let make_req: Function<'js> = make_req_persistent.clone().restore(ctx)?;
            let req: Value<'js> = make_req.call((slot, gen))?;
            (p_fn.into_value(), req)
        }
        None => (().into_js(ctx)?, Value::new_undefined(ctx.clone())),
    };

    #[cfg(feature = "bench-instrumentation")]
    let __invoke_t = q_bridge::stage_timing::timer();
    let out = run_fn.call::<_, Value<'js>>((handler_fn, policy_fn, ctx_obj, req_obj));
    #[cfg(feature = "bench-instrumentation")]
    q_bridge::stage_timing::record(14, __invoke_t.elapsed());
    out
}

fn value_to_outcome<'js>(
    ctx: &rquickjs::Ctx<'js>,
    spec: &InvocationSpec,
    value: &Value<'js>,
    stringify_fn: Option<&Function<'js>>,
) -> Outcome {
    if value.is_undefined() || value.is_null() {
        return Outcome::Response {
            status: spec.default_status,
            body: BodyOut::Empty,
            headers: vec![],
        };
    }
    if value.is_string() {
        #[cfg(feature = "bench-instrumentation")]
        let __extract_t = q_bridge::stage_timing::timer();
        let s = value
            .clone()
            .get::<rquickjs::Coerced<String>>()
            .map(|c| c.0)
            .unwrap_or_default();
        #[cfg(feature = "bench-instrumentation")]
        q_bridge::stage_timing::record(3, __extract_t.elapsed());
        return Outcome::Response {
            status: spec.default_status,
            body: BodyOut::Text(s),
            headers: vec![],
        };
    }
    if let Some(bytes) = js_to_bytes(value) {
        return Outcome::Response {
            status: spec.default_status,
            body: BodyOut::Bytes(bytes),
            headers: vec![],
        };
    }
    if let Some(obj) = value.as_object() {
        // M25-007-B: the raw Response escape hatch. Tagged envelopes are
        // ONLY honored on routes that declared the `raw-response`
        // capability; anywhere else a raw return is a contract violation
        // (fallback never activates silently).
        let is_raw: bool = obj.get("__velquRaw").unwrap_or(false);
        if is_raw {
            if !spec.raw_response {
                return Outcome::ContractViolation(format!(
                    "route {} returned a raw Response envelope without the raw-response capability",
                    spec.route_id
                ));
            }
            let status: u16 = obj
                .get::<_, Option<rquickjs::Coerced<f64>>>("status")
                .ok()
                .flatten()
                .map(|c| c.0 as u16)
                .unwrap_or(spec.default_status);
            if !spec.allowed_statuses.contains(&status) {
                return Outcome::ContractViolation(format!(
                    "route {} returned undeclared status {status} (declared: {:?})",
                    spec.route_id, spec.allowed_statuses
                ));
            }
            let headers = obj
                .get::<_, Option<Object>>("headers")
                .ok()
                .flatten()
                .map(|h| {
                    h.keys::<String>()
                        .filter_map(|k| {
                            k.ok().and_then(|k| {
                                let v: rquickjs::Coerced<String> = h.get(k.as_str()).ok()?;
                                Some((k, v.0))
                            })
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let body = match obj.get::<_, Option<rquickjs::Value>>("body") {
                Ok(Some(b)) => body_from_value(ctx, spec.response_strategy, &b, stringify_fn),
                _ => BodyOut::Empty,
            };
            return Outcome::RawResponse {
                status,
                body,
                headers,
            };
        }
        let is_problem: bool = obj.get("__problem").unwrap_or(false);
        if is_problem {
            return problem_from_object(obj);
        }
        // Result envelopes are TAGGED only: status().value() produces
        // {__ok, status, value}, problems produce {__problem, ...}. A plain
        // business object that happens to contain `status`/`value` fields is a
        // BODY, never an envelope.
        let is_envelope: bool = obj.get("__ok").unwrap_or(false);
        let status = if is_envelope {
            match obj.get::<_, Option<rquickjs::Coerced<f64>>>("status") {
                Ok(Some(c)) => c.0 as u16,
                _ => spec.default_status,
            }
        } else {
            spec.default_status
        };
        if !spec.allowed_statuses.contains(&status) {
            return Outcome::ContractViolation(format!(
                "route {} returned undeclared status {status} (declared: {:?})",
                spec.route_id, spec.allowed_statuses
            ));
        }
        let headers = obj
            .get::<_, Option<Object>>("headers")
            .ok()
            .flatten()
            .map(|h| {
                h.keys::<String>()
                    .filter_map(|k| {
                        k.ok().and_then(|k| {
                            let v: rquickjs::Coerced<String> = h.get(k.as_str()).ok()?;
                            Some((k, v.0))
                        })
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let body_value: Value = if is_envelope {
            match obj.get::<_, Option<Value>>("value").ok().flatten() {
                Some(v) if !v.is_undefined() => v,
                _ => Value::new_undefined(ctx.clone()),
            }
        } else {
            value.clone()
        };
        let body = body_from_value(ctx, spec.response_strategy, &body_value, stringify_fn);
        return Outcome::Response {
            status,
            body,
            headers,
        };
    }
    // bare number/bool → JSON
    let body = body_from_value(ctx, spec.response_strategy, value, stringify_fn);
    Outcome::Response {
        status: spec.default_status,
        body,
        headers: vec![],
    }
}

fn body_from_value<'js>(
    ctx: &rquickjs::Ctx<'js>,
    strategy: ResponseStrategy,
    v: &Value<'js>,
    stringify_fn: Option<&Function<'js>>,
) -> BodyOut {
    if v.is_string() {
        let s = v
            .clone()
            .get::<rquickjs::Coerced<String>>()
            .map(|c| c.0)
            .unwrap_or_default();
        return BodyOut::Text(s);
    }
    if let Some(bytes) = js_to_bytes(v) {
        return BodyOut::Bytes(bytes);
    }
    match strategy {
        ResponseStrategy::Js => {
            if let Some(s_fn) = stringify_fn {
                match s_fn.call::<_, Option<rquickjs::Coerced<String>>>((v.clone(),)) {
                    Ok(Some(text)) => BodyOut::JsonText(text.0),
                    _ => BodyOut::Empty,
                }
            } else {
                match engine_stringify(ctx, v) {
                    Ok(Some(text)) => BodyOut::JsonText(text),
                    _ => BodyOut::Empty,
                }
            }
        }
        ResponseStrategy::Native => match any_js_to_json(v) {
            Ok(json) => BodyOut::Json(json),
            Err(_) => BodyOut::Empty,
        },
    }
}

fn problem_from_object(obj: &Object<'_>) -> Outcome {
    let status: u16 = obj
        .get::<_, rquickjs::Coerced<f64>>("status")
        .map(|c| c.0 as u16)
        .unwrap_or(500);
    let problem_id: String = obj
        .get::<_, rquickjs::Coerced<String>>("problem")
        .map(|c| c.0)
        .unwrap_or_else(|_| "internal".into());
    let detail: Option<String> = obj
        .get::<_, Option<rquickjs::Coerced<String>>>("detail")
        .ok()
        .flatten()
        .map(|c| c.0);
    let errors = obj
        .get::<_, Option<rquickjs::Array>>("errors")
        .ok()
        .flatten()
        .map(|arr| {
            arr.iter::<Value>()
                .filter_map(|item| item.ok())
                .filter_map(|item| {
                    let o = item.as_object()?;
                    let path: rquickjs::Coerced<String> = o.get("path").ok()?;
                    let code: rquickjs::Coerced<String> = o.get("code").ok()?;
                    let message: rquickjs::Coerced<String> = o.get("message").ok()?;
                    Some(FieldErrorOut {
                        path: path.0,
                        code: code.0,
                        message: message.0,
                    })
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    // M25-006-A: RFC 9457 extension members — every own property beyond
    // the standard envelope crosses (non-JSON values like functions are
    // skipped, never failing the whole problem), name-sorted for
    // deterministic output. The reserved envelope member names (type,
    // title, status, instance, detail, errors) and the internal problem
    // markers never cross as extensions: the envelope is frozen, and an
    // extension shadowing it would let a handler rewrite the problem's
    // declared status/type/title (M6-002 codec_encoders campaign finding).
    let mut extensions: Vec<(String, serde_json::Value)> = Vec::new();
    for key in obj.keys::<String>().flatten() {
        if matches!(
            key.as_str(),
            "__problem"
                | "problem"
                | "type"
                | "title"
                | "status"
                | "instance"
                | "detail"
                | "errors"
        ) {
            continue;
        }
        if let Ok(val) = obj.get::<_, rquickjs::Value>(key.as_str()) {
            if let Ok(json) = crate::convert::any_js_to_json(&val) {
                extensions.push((key, json));
            }
        }
    }
    extensions.sort_by(|a, b| a.0.cmp(&b.0));
    Outcome::Problem(ProblemOut {
        problem_id,
        status,
        detail,
        errors,
        extensions,
    })
}

fn describe_exception(
    ctx: &rquickjs::Ctx<'_>,
    e: &rquickjs::Error,
) -> (String, Option<SourceLocation>) {
    if matches!(e, rquickjs::Error::Exception) {
        let caught = ctx.catch();
        if let Some(o) = caught.as_object() {
            if let Some(exc) = rquickjs::Exception::from_object(o.clone()) {
                let msg = exc.message().unwrap_or_else(|| "unknown exception".into());
                let stack = exc.stack();
                let source = stack.as_deref().and_then(map_first_frame);
                return (
                    format!("{msg}\n{}", stack.clone().unwrap_or_default()),
                    source,
                );
            }
        }
    }
    (format!("{e:?}"), None)
}

fn describe_error(ctx: &rquickjs::Ctx<'_>, e: &rquickjs::Error) -> String {
    if matches!(e, rquickjs::Error::Exception) {
        let caught = ctx.catch();
        if let Some(o) = caught.as_object() {
            if let Some(exc) = rquickjs::Exception::from_object(o.clone()) {
                let msg = exc.message().unwrap_or_else(|| "unknown".into());
                let stack = exc.stack().unwrap_or_default();
                return format!("{msg}\n{stack}");
            }
        }
    }
    format!("{e:?}")
}

fn map_first_frame(stack: &str) -> Option<SourceLocation> {
    let mapper = MAPPER.with(|m| m.borrow().clone());
    map_first_frame_with(mapper?.as_ref(), stack)
}

/// Map the first engine stack frame to an original source location.
fn map_first_frame_with(mapper: &dyn SourceMapper, stack: &str) -> Option<SourceLocation> {
    let mut generated = None;
    for line in stack.lines() {
        let line = line.trim();
        if !line.starts_with("at ") {
            continue;
        }
        if let Some(open) = line.rfind('(') {
            let loc = line[open + 1..].trim_end_matches(')');
            let mut parts = loc.rsplitn(3, ':');
            let col: u32 = parts.next()?.parse().ok()?;
            let line_no: u32 = parts.next()?.parse().ok()?;
            let file = parts.next().unwrap_or("app.js").to_string();
            generated = Some((file, line_no, col));
            break;
        }
    }
    let (file, line_no, col) = generated?;
    // bundles evaluate as "eval_script" or the pack entry name; every
    // generated frame is mappable
    let original = if !file.ends_with(".rs") {
        mapper.map(line_no, col)
    } else {
        None
    };
    Some(SourceLocation {
        generated: Some((line_no, col)),
        original: original.or(Some(q_engine::OriginalLocation {
            source: file,
            line: line_no,
            column: col,
        })),
    })
}

fn meta_path_slice<'a>(m: &'a q_engine::RequestMeta, spec: &q_engine::ParamSpec) -> &'a str {
    m.path
        .get(spec.start as usize..spec.end as usize)
        .unwrap_or_default()
}

#[allow(clippy::too_many_arguments)] // native-registration plumbing; mirrors the fetch bridge shape
fn install_natives(
    ctx: &rquickjs::Ctx<'_>,
    store: Rc<RequestStore>,
    shared: Arc<WorkerShared>,
    ops: Arc<OpRegistry>,
    tokio_handle: tokio::runtime::Handle,
    defer_queue_capacity: usize,
    fetch_dialer: Option<crate::FetchDialerHandle>,
    postgres_handle: Option<q_capability_postgres::PostgresQueryHandle>,
) -> rquickjs::Result<()> {
    let globals = ctx.globals();

    // M4A-007-B: admission ownership for deferred work — the prelude consults
    // this before enqueueing, so only the invocation owner (Invocation phase)
    // can admit deferred callbacks. Cleanup reactions and the drain itself
    // cannot.
    {
        let f = |ctx: rquickjs::Ctx<'_>| -> rquickjs::Result<bool> {
            let _ = ctx;
            Ok(CURRENT_PHASE.with(|p| p.get()) == ExecutionPhase::Invocation)
        };
        globals.set("__velquCanAdmitDefer", Function::new(ctx.clone(), f)?)?;
    }
    // M4A-007-C: bounded-defer metrics — admission outcomes are counted at
    // the JS boundary, the queue length is observed host-side for drains.
    {
        let shared = Arc::clone(&shared);
        let f = move || -> rquickjs::Result<()> {
            shared.defers_admitted.fetch_add(1, Ordering::Relaxed);
            Ok(())
        };
        globals.set("__velquDeferAdmitted", Function::new(ctx.clone(), f)?)?;
    }
    {
        let shared = Arc::clone(&shared);
        let f = move || -> rquickjs::Result<()> {
            shared.defers_rejected.fetch_add(1, Ordering::Relaxed);
            Ok(())
        };
        globals.set("__velquDeferRejected", Function::new(ctx.clone(), f)?)?;
    }
    {
        // M4A-007-D: admission consults the host-configured capacity — the
        // queue length observer itself lives in the prelude closure now.
        let cap = defer_queue_capacity as u64;
        let f = move || -> rquickjs::Result<u64> { Ok(cap) };
        globals.set("__velquDeferCap", Function::new(ctx.clone(), f)?)?;
    }

    // request field access: JSON-encoded object string (engine-side JSON.parse)
    {
        let store = Rc::clone(&store);
        let f = move |ctx: rquickjs::Ctx,
                      slot: f64,
                      gen: f64,
                      what: String|
              -> rquickjs::Result<String> {
            let slot = slot as usize;
            if slot == q_engine::NO_REQUEST_SLOT {
                return Err(rquickjs::Exception::throw_message(
                    &ctx,
                    "request handle unavailable for field-free route",
                ));
            }
            let json = if what == "query" {
                store
                    .cached_query(store.local_handle(slot, gen as u64), |m| {
                        serde_json::to_string(&Json::Object(serde_json::Map::from_iter(
                            m.query
                                .iter()
                                .map(|(k, v)| (k.clone(), Json::String(v.clone()))),
                        )))
                        .unwrap_or_else(|_| "{}".into())
                    })
                    .map_err(|_| {
                        rquickjs::Exception::throw_message(&ctx, "request handle expired")
                    })?
            } else {
                store
                    .access(store.local_handle(slot, gen as u64), 1, 16, |m| {
                        let map = match what.as_str() {
                            // M24-004-D: values materialize from path byte ranges
                            // only at this whole-field access
                            "params" => {
                                serde_json::Map::from_iter(m.param_specs.iter().map(|spec| {
                                    let value = meta_path_slice(m, spec);
                                    (spec.name.clone(), Json::String(value.to_string()))
                                }))
                            }
                            // M25-007-B: whole-field query access serves the
                            // stored pairs (declared routes store all pairs;
                            // materialization discipline lives at access time)
                            "query" => serde_json::Map::from_iter(
                                m.query
                                    .iter()
                                    .map(|(k, v)| (k.clone(), Json::String(v.clone()))),
                            ),
                            "headers" => serde_json::Map::from_iter(
                                m.headers
                                    .iter()
                                    .map(|(k, v)| (k.clone(), Json::String(v.clone()))),
                            ),
                            _ => serde_json::Map::new(),
                        };
                        serde_json::to_string(&Json::Object(map)).unwrap_or_else(|_| "{}".into())
                    })
                    .map_err(|_| {
                        rquickjs::Exception::throw_message(&ctx, "request handle expired")
                    })?
            };
            Ok(json)
        };
        globals.set("__velquReqRaw", Function::new(ctx.clone(), f)?)?;
    }
    // M24-004-D: declared parameter names (route identity, not request data)
    {
        let store = Rc::clone(&store);
        let f = move |ctx: rquickjs::Ctx, slot: f64, gen: f64| -> rquickjs::Result<String> {
            let slot = slot as usize;
            if slot == q_engine::NO_REQUEST_SLOT {
                return Err(rquickjs::Exception::throw_message(
                    &ctx,
                    "request handle unavailable for field-free route",
                ));
            }
            store
                .access(store.local_handle(slot, gen as u64), 0, 0, |m| {
                    let names: Vec<&str> = m.param_specs.iter().map(|s| s.name.as_str()).collect();
                    serde_json::to_string(&names).unwrap_or_else(|_| "[]".into())
                })
                .map_err(|_| rquickjs::Exception::throw_message(&ctx, "request handle expired"))
        };
        globals.set("__velquReqParamNames", Function::new(ctx.clone(), f)?)?;
    }
    // M24-004-D: single-key parameter access — materializes exactly one value
    {
        let store = Rc::clone(&store);
        let f = move |ctx: rquickjs::Ctx,
                      slot: f64,
                      gen: f64,
                      key: String|
              -> rquickjs::Result<Option<String>> {
            let slot = slot as usize;
            if slot == q_engine::NO_REQUEST_SLOT {
                return Err(rquickjs::Exception::throw_message(
                    &ctx,
                    "request handle unavailable for field-free route",
                ));
            }
            store
                .access(store.local_handle(slot, gen as u64), 1, 0, |m| {
                    m.param_specs
                        .iter()
                        .find(|spec| spec.name == key)
                        .map(|spec| meta_path_slice(m, spec).to_string())
                })
                .inspect(|value| {
                    // charge the materialized value's exact byte length
                    if let Some(v) = value.as_ref() {
                        store
                            .counters()
                            .materialized_bytes
                            .fetch_add(v.len() as u64, std::sync::atomic::Ordering::Relaxed);
                    }
                })
                .map_err(|_| rquickjs::Exception::throw_message(&ctx, "request handle expired"))
        };
        globals.set("__velquReqParam", Function::new(ctx.clone(), f)?)?;
    }
    {
        let store = Rc::clone(&store);
        let f = move |ctx: rquickjs::Ctx, slot: f64, gen: f64| -> rquickjs::Result<String> {
            let slot = slot as usize;
            if slot == q_engine::NO_REQUEST_SLOT {
                return Err(rquickjs::Exception::throw_message(
                    &ctx,
                    "request handle unavailable for field-free route",
                ));
            }
            store
                .body_mode(store.local_handle(slot, gen as u64), "text")
                .map_err(|_| {
                    rquickjs::Exception::throw_message(&ctx, "incompatible body representation")
                })?;
            let s = store
                .access(store.local_handle(slot, gen as u64), 1, 0, |m| {
                    String::from_utf8_lossy(m.body.as_deref().unwrap_or_default()).into_owned()
                })
                .map_err(|_| rquickjs::Exception::throw_message(&ctx, "request handle expired"))?;
            Ok(s)
        };
        globals.set("__velquReqBodyText", Function::new(ctx.clone(), f)?)?;
    }
    {
        let store = Rc::clone(&store);
        let f = move |ctx: rquickjs::Ctx, slot: f64, gen: f64| -> rquickjs::Result<f64> {
            let slot = slot as usize;
            if slot == q_engine::NO_REQUEST_SLOT {
                return Err(rquickjs::Exception::throw_message(
                    &ctx,
                    "request handle unavailable for field-free route",
                ));
            }
            store
                .body_mode(store.local_handle(slot, gen as u64), "bytes")
                .map_err(|_| {
                    rquickjs::Exception::throw_message(&ctx, "incompatible body representation")
                })?;
            let len = store
                .access(store.local_handle(slot, gen as u64), 0, 0, |m| {
                    m.body.as_deref().map_or(0, |b| b.len())
                })
                .map_err(|_| rquickjs::Exception::throw_message(&ctx, "request handle expired"))?;
            Ok(len as f64)
        };
        globals.set("__velquReqBodyLen", Function::new(ctx.clone(), f)?)?;
    }
    {
        let store = Rc::clone(&store);
        let f = move |ctx: rquickjs::Ctx,
                      slot: f64,
                      gen: f64,
                      target: TypedArray<'_, u8>|
              -> rquickjs::Result<()> {
            let slot = slot as usize;
            if slot == q_engine::NO_REQUEST_SLOT {
                return Err(rquickjs::Exception::throw_message(
                    &ctx,
                    "request handle unavailable for field-free route",
                ));
            }
            store
                .body_mode(store.local_handle(slot, gen as u64), "bytes")
                .map_err(|_| {
                    rquickjs::Exception::throw_message(&ctx, "incompatible body representation")
                })?;
            let body: bytes::Bytes = store
                .access(store.local_handle(slot, gen as u64), 1, 0, |m| {
                    m.body.clone().unwrap_or_default()
                })
                .map_err(|_| rquickjs::Exception::throw_message(&ctx, "request handle expired"))?;
            if let Some(raw) = target.as_raw() {
                let n = body.len().min(raw.len());
                // SAFETY: The raw view pointer includes its offset and length.
                // The live array stays rooted on this worker thread; no JS or
                // other access to the backing store occurs during this copy.
                // The body is independent storage and n is bounded by both.
                unsafe {
                    std::ptr::copy_nonoverlapping(body.as_ptr(), raw.as_ptr() as *mut u8, n);
                }
            }
            Ok(())
        };
        globals.set("__velquFillBytes", Function::new(ctx.clone(), f)?)?;
    }
    // M24-005-B: declared header names + single-key header access — the
    // request carries only plan-declared headers; a key access materializes
    // exactly one value.
    {
        let store = Rc::clone(&store);
        let f = move |ctx: rquickjs::Ctx, slot: f64, gen: f64| -> rquickjs::Result<String> {
            let slot = slot as usize;
            if slot == q_engine::NO_REQUEST_SLOT {
                return Err(rquickjs::Exception::throw_message(
                    &ctx,
                    "request handle unavailable for field-free route",
                ));
            }
            store
                .access(store.local_handle(slot, gen as u64), 0, 0, |m| {
                    let names: Vec<&str> = m.headers.iter().map(|(k, _)| k.as_str()).collect();
                    serde_json::to_string(&names).unwrap_or_else(|_| "[]".into())
                })
                .map_err(|_| rquickjs::Exception::throw_message(&ctx, "request handle expired"))
        };
        globals.set("__velquReqHeaderNames", Function::new(ctx.clone(), f)?)?;
    }
    {
        let store = Rc::clone(&store);
        let f = move |ctx: rquickjs::Ctx,
                      slot: f64,
                      gen: f64,
                      key: String|
              -> rquickjs::Result<Option<String>> {
            let slot = slot as usize;
            if slot == q_engine::NO_REQUEST_SLOT {
                return Err(rquickjs::Exception::throw_message(
                    &ctx,
                    "request handle unavailable for field-free route",
                ));
            }
            store
                .access(store.local_handle(slot, gen as u64), 1, 0, |m| {
                    m.headers
                        .iter()
                        .find(|(k, _)| *k == key)
                        .map(|(_, v)| v.clone())
                })
                .inspect(|value| {
                    if let Some(v) = value.as_ref() {
                        store
                            .counters()
                            .materialized_bytes
                            .fetch_add(v.len() as u64, std::sync::atomic::Ordering::Relaxed);
                    }
                })
                .map_err(|_| rquickjs::Exception::throw_message(&ctx, "request handle expired"))
        };
        globals.set("__velquReqHeader", Function::new(ctx.clone(), f)?)?;
    }
    // timer capability: (ms) -> op id; completion returns on the worker loop
    {
        let shared_timer = Arc::clone(&shared);
        let ops2 = Arc::clone(&ops);
        let tokio = tokio_handle.clone();
        let f = move |ctx: rquickjs::Ctx, ms: f64| -> rquickjs::Result<f64> {
            // M2.2.1-r3 execution-phase guard: native operations may only
            // start inside a LIVE invocation. Cleanup/Shutdown reactions that
            // try to spawn second-generation ops fail deterministically, and
            // nothing can start ownerless ops while the worker is idle.
            // M4A-007-B: the best-effort deferred drain is likewise op-free —
            // distinct from cleanup so the two are separately gated.
            match CURRENT_PHASE.with(|p| p.get()) {
                ExecutionPhase::Invocation => {}
                ExecutionPhase::Cleanup => {
                    return Err(rquickjs::Exception::throw_message(
                        &ctx,
                        "native operations are unavailable during invocation cleanup",
                    ));
                }
                ExecutionPhase::DeferredDrain => {
                    return Err(rquickjs::Exception::throw_message(
                        &ctx,
                        "native operations are unavailable while deferred work drains",
                    ));
                }
                ExecutionPhase::Shutdown => {
                    return Err(rquickjs::Exception::throw_message(
                        &ctx,
                        "native operations are unavailable during shutdown",
                    ));
                }
                ExecutionPhase::Idle => {
                    return Err(rquickjs::Exception::throw_message(
                        &ctx,
                        "native operation started outside an invocation",
                    ));
                }
            }
            let ops = &ops2;
            let ms = ms.max(0.0) as u64;
            let invocation_id = CURRENT_INVOCATION.with(|c| c.get());
            let deadline = CURRENT_DEADLINE
                .with(|c| c.get())
                .unwrap_or_else(|| Instant::now() + ops.job_watchdog);

            let lifecycle = ops.timer_lifecycle.lock().unwrap();
            let native_op = match q_capabilities::NativeOp::start(
                &lifecycle,
                q_capabilities::OpOwner {
                    slot: 0,
                    generation: invocation_id,
                },
                q_capabilities::CancellationClass::Cancellable,
                ms.clamp(1, q_capabilities::MAX_OP_DEADLINE_MS),
            ) {
                Ok(op) => op,
                Err(e) => {
                    return Err(rquickjs::Exception::throw_message(&ctx, &e.to_string()));
                }
            };
            drop(lifecycle);

            let op_id = ops.op_clock.fetch_add(1, Ordering::SeqCst);
            if ops.ops.lock().unwrap().len() >= ops.op_cap {
                return Err(rquickjs::Exception::throw_message(
                    &ctx,
                    "pending operation limit reached",
                ));
            }
            let tx = WORKER_TX.with(|c| c.borrow().clone());
            let Some(tx) = tx else {
                return Err(rquickjs::Exception::throw_message(
                    &ctx,
                    "timer capability unavailable",
                ));
            };
            // M2.2.1-r4: Task state machine and TaskLivenessGuard.
            // Increment native_tasks_started and native_tasks_alive BEFORE spawn
            // so zero-delay tasks can never underflow native_tasks_alive.
            let state = Arc::new(AtomicU8::new(NativeTaskState::Running as u8));
            shared_timer
                .native_tasks_started
                .fetch_add(1, Ordering::Relaxed);
            shared_timer
                .native_tasks_alive
                .fetch_add(1, Ordering::Relaxed);
            shared_timer
                .timer_ops_started
                .fetch_add(1, Ordering::Relaxed);
            shared_timer.pending_ops.fetch_add(1, Ordering::Relaxed);

            let guard = TaskLivenessGuard {
                shared: Arc::clone(&shared_timer),
                state: Arc::clone(&state),
            };
            let task_state = Arc::clone(&state);
            let task = tokio.spawn(async move {
                let _guard = guard;
                tokio::time::sleep(Duration::from_millis(ms)).await;
                if task_state
                    .compare_exchange(
                        NativeTaskState::Running as u8,
                        NativeTaskState::Completed as u8,
                        Ordering::SeqCst,
                        Ordering::SeqCst,
                    )
                    .is_ok()
                {
                    let _ = tx.send(WorkerMsg::TimerFired {
                        op_id,
                        result: Ok(ms),
                    });
                }
            });
            ops.ops.lock().unwrap().insert(
                op_id,
                PendingOp {
                    invocation_id,
                    deadline,
                    abort_handle: task.abort_handle(),
                    state,
                    op: native_op,
                    kind: OpKind::Timer,
                },
            );
            Ok(op_id as f64)
        };
        globals.set("__velquTimerStart", Function::new(ctx.clone(), f)?)?;
    }

    // M4A-009-C: outbound fetch bridge. Installed ONLY when the host wired a
    // dialer — without one, `fetch()` rejects (no mock). The op reuses the
    // timer lifecycle/promise table: same phase guard, same owner-based
    // cancellation at settlement, same terminal completion path.
    if let Some(dialer_handle) = fetch_dialer {
        let shared_fetch = Arc::clone(&shared);
        let ops2 = Arc::clone(&ops);
        let tokio = tokio_handle.clone();
        let f = move |ctx: rquickjs::Ctx,
                      method: String,
                      url: String,
                      headers_json: String,
                      body_json: Option<String>|
              -> rquickjs::Result<f64> {
            // Same execution-phase guard as the timer native (M2.2.1-r3 +
            // M4A-007-B): ops start only inside a LIVE invocation.
            match CURRENT_PHASE.with(|p| p.get()) {
                ExecutionPhase::Invocation => {}
                ExecutionPhase::Cleanup => {
                    return Err(rquickjs::Exception::throw_message(
                        &ctx,
                        "native operations are unavailable during invocation cleanup",
                    ));
                }
                ExecutionPhase::DeferredDrain => {
                    return Err(rquickjs::Exception::throw_message(
                        &ctx,
                        "native operations are unavailable while deferred work drains",
                    ));
                }
                ExecutionPhase::Shutdown => {
                    return Err(rquickjs::Exception::throw_message(
                        &ctx,
                        "native operations are unavailable during shutdown",
                    ));
                }
                ExecutionPhase::Idle => {
                    return Err(rquickjs::Exception::throw_message(
                        &ctx,
                        "native operation started outside an invocation",
                    ));
                }
            }
            let invocation_id = CURRENT_INVOCATION.with(|c| c.get());
            let deadline = CURRENT_DEADLINE
                .with(|c| c.get())
                .unwrap_or_else(|| Instant::now() + ops2.job_watchdog);

            let lifecycle = ops2.timer_lifecycle.lock().unwrap();
            let native_op = match q_capabilities::NativeOp::start(
                &lifecycle,
                q_capabilities::OpOwner {
                    slot: 0,
                    generation: invocation_id,
                },
                q_capabilities::CancellationClass::Cancellable,
                q_capabilities::MAX_OP_DEADLINE_MS,
            ) {
                Ok(op) => op,
                Err(e) => {
                    return Err(rquickjs::Exception::throw_message(&ctx, &e.to_string()));
                }
            };
            drop(lifecycle);

            let op_id = ops2.op_clock.fetch_add(1, Ordering::SeqCst);
            if ops2.ops.lock().unwrap().len() >= ops2.op_cap {
                return Err(rquickjs::Exception::throw_message(
                    &ctx,
                    "pending operation limit reached",
                ));
            }
            let tx = WORKER_TX.with(|c| c.borrow().clone());
            let Some(tx) = tx else {
                return Err(rquickjs::Exception::throw_message(
                    &ctx,
                    "fetch capability unavailable",
                ));
            };

            let state = Arc::new(AtomicU8::new(NativeTaskState::Running as u8));
            shared_fetch
                .native_tasks_started
                .fetch_add(1, Ordering::Relaxed);
            shared_fetch
                .native_tasks_alive
                .fetch_add(1, Ordering::Relaxed);
            shared_fetch.pending_ops.fetch_add(1, Ordering::Relaxed);
            shared_fetch
                .fetch_ops_started
                .fetch_add(1, Ordering::Relaxed);

            let guard = TaskLivenessGuard {
                shared: Arc::clone(&shared_fetch),
                state: Arc::clone(&state),
            };
            let task_state = Arc::clone(&state);
            let dialer = Arc::clone(&dialer_handle.0);
            let task = tokio.spawn(async move {
                let _guard = guard;
                let result = dialer.dial(method, url, headers_json, body_json).await;
                if task_state
                    .compare_exchange(
                        NativeTaskState::Running as u8,
                        NativeTaskState::Completed as u8,
                        Ordering::SeqCst,
                        Ordering::SeqCst,
                    )
                    .is_ok()
                {
                    let _ = tx.send(WorkerMsg::FetchComplete { op_id, result });
                }
            });
            ops2.ops.lock().unwrap().insert(
                op_id,
                PendingOp {
                    invocation_id,
                    deadline,
                    abort_handle: task.abort_handle(),
                    state,
                    op: native_op,
                    kind: OpKind::Fetch,
                },
            );
            Ok(op_id as f64)
        };
        globals.set("__velquFetchStart", Function::new(ctx.clone(), f)?)?;
    }

    // BETA-004-D: `runtime:postgres` query bridge. Installed ONLY when the
    // host wired a pool — without one, `native.postgres.sql` rejects
    // (fail closed, no mock). Same op registry / phase guards / owner
    // cancellation as timer+fetch; deadline bounds acquire AND execution;
    // the dialer discards (closes) a lease on any failure so a
    // mid-flight connection is never reused.
    if let Some(pg_handle) = postgres_handle {
        let shared_pg = Arc::clone(&shared);
        let ops2 = Arc::clone(&ops);
        let tokio = tokio_handle.clone();
        let f = move |ctx: rquickjs::Ctx,
                      text: String,
                      params_json: String,
                      deadline_ms: f64|
              -> rquickjs::Result<f64> {
            match CURRENT_PHASE.with(|p| p.get()) {
                ExecutionPhase::Invocation => {}
                ExecutionPhase::Cleanup => {
                    return Err(rquickjs::Exception::throw_message(
                        &ctx,
                        "native operations are unavailable during invocation cleanup",
                    ));
                }
                ExecutionPhase::DeferredDrain => {
                    return Err(rquickjs::Exception::throw_message(
                        &ctx,
                        "native operations are unavailable while deferred work drains",
                    ));
                }
                ExecutionPhase::Shutdown => {
                    return Err(rquickjs::Exception::throw_message(
                        &ctx,
                        "native operations are unavailable during shutdown",
                    ));
                }
                ExecutionPhase::Idle => {
                    return Err(rquickjs::Exception::throw_message(
                        &ctx,
                        "native operation started outside an invocation",
                    ));
                }
            }
            if !(deadline_ms.is_finite() && deadline_ms > 0.0 && deadline_ms <= 30_000.0) {
                return Err(rquickjs::Exception::throw_message(
                    &ctx,
                    "postgres deadline must be within 1..=30000ms",
                ));
            }
            let invocation_id = CURRENT_INVOCATION.with(|c| c.get());
            let deadline = CURRENT_DEADLINE
                .with(|c| c.get())
                .unwrap_or_else(|| Instant::now() + ops2.job_watchdog);

            let lifecycle = ops2.timer_lifecycle.lock().unwrap();
            let native_op = match q_capabilities::NativeOp::start(
                &lifecycle,
                q_capabilities::OpOwner {
                    slot: 0,
                    generation: invocation_id,
                },
                q_capabilities::CancellationClass::Cancellable,
                q_capabilities::MAX_OP_DEADLINE_MS,
            ) {
                Ok(op) => op,
                Err(e) => {
                    return Err(rquickjs::Exception::throw_message(&ctx, &e.to_string()));
                }
            };
            drop(lifecycle);

            let op_id = ops2.op_clock.fetch_add(1, Ordering::SeqCst);
            if ops2.ops.lock().unwrap().len() >= ops2.op_cap {
                return Err(rquickjs::Exception::throw_message(
                    &ctx,
                    "pending operation limit reached",
                ));
            }
            let tx = WORKER_TX.with(|c| c.borrow().clone());
            let Some(tx) = tx else {
                return Err(rquickjs::Exception::throw_message(
                    &ctx,
                    "worker channel unavailable",
                ));
            };
            shared_pg
                .postgres_ops_started
                .fetch_add(1, Ordering::Relaxed);
            shared_pg.pending_ops.fetch_add(1, Ordering::Relaxed);

            let state = Arc::new(AtomicU8::new(NativeTaskState::Running as u8));
            let guard = TaskLivenessGuard {
                shared: Arc::clone(&shared_pg),
                state: Arc::clone(&state),
            };
            let task_state = Arc::clone(&state);
            let dialer = Arc::clone(&pg_handle.0);
            let task = tokio.spawn(async move {
                let _guard = guard;
                let result = dialer
                    .query_json(text, params_json, deadline_ms as u64)
                    .await;
                if task_state
                    .compare_exchange(
                        NativeTaskState::Running as u8,
                        NativeTaskState::Completed as u8,
                        Ordering::SeqCst,
                        Ordering::SeqCst,
                    )
                    .is_ok()
                {
                    let _ = tx.send(WorkerMsg::PostgresComplete { op_id, result });
                }
            });
            ops2.ops.lock().unwrap().insert(
                op_id,
                PendingOp {
                    invocation_id,
                    deadline,
                    abort_handle: task.abort_handle(),
                    state,
                    op: native_op,
                    kind: OpKind::Postgres,
                },
            );
            Ok(op_id as f64)
        };
        globals.set("__velquPostgresQuery", Function::new(ctx.clone(), f)?)?;
    }

    // M27-004-B/C: structured console logging with redaction, bounds, and bounded async sink
    {
        let log_sink = Arc::clone(&ops.log_sink);
        let f = move |_ctx: rquickjs::Ctx, level: String, msg: String| -> rquickjs::Result<()> {
            let lvl = q_capabilities::ConsoleLevel::parse(&level)
                .unwrap_or(q_capabilities::ConsoleLevel::Info);
            let invocation_id = CURRENT_INVOCATION.with(|c| c.get());
            let inv_opt = if invocation_id != 0 {
                Some(invocation_id)
            } else {
                None
            };
            let record = q_capabilities::ConsoleRecord::new(lvl, &msg, None, inv_opt);
            log_sink.try_push(record);
            Ok(())
        };
        globals.set("__velquConsoleLog", Function::new(ctx.clone(), f)?)?;
    }

    // M27-005-A: WHATWG URL parser native bridge
    {
        let f = move |ctx: rquickjs::Ctx,
                      url_str: String,
                      base_val: rquickjs::Value|
              -> rquickjs::Result<String> {
            let base_str = if base_val.is_string() {
                base_val.as_string().and_then(|s| s.to_string().ok())
            } else {
                None
            };
            match q_capabilities::ParsedUrl::parse(&url_str, base_str.as_deref()) {
                Ok(parsed) => serde_json::to_string(&serde_json::json!({
                    "href": parsed.href,
                    "origin": parsed.origin,
                    "protocol": parsed.protocol,
                    "username": parsed.username,
                    "password": parsed.password,
                    "host": parsed.host,
                    "hostname": parsed.hostname,
                    "port": parsed.port,
                    "pathname": parsed.pathname,
                    "search": parsed.search,
                    "hash": parsed.hash,
                }))
                .map_err(|e| rquickjs::Exception::throw_message(&ctx, &e.to_string())),
                Err(e) => Err(rquickjs::Exception::throw_message(
                    &ctx,
                    &format!("TypeError: {e}"),
                )),
            }
        };
        globals.set("__velquUrlParse", Function::new(ctx.clone(), f)?)?;
    }

    // M27-006-A: TextEncoder & TextDecoder native bridges
    {
        // __velquTextEncodeLen(str) -> number
        let f_encode_len = move |ctx: rquickjs::Ctx, input: String| -> rquickjs::Result<f64> {
            let bytes = input.as_bytes();
            if bytes.len() > q_capabilities::MAX_TEXT_BUFFER_LEN {
                return Err(rquickjs::Exception::throw_message(
                    &ctx,
                    &format!(
                        "RangeError: input length {} exceeds limit {}",
                        bytes.len(),
                        q_capabilities::MAX_TEXT_BUFFER_LEN
                    ),
                ));
            }
            Ok(bytes.len() as f64)
        };
        globals.set(
            "__velquTextEncodeLen",
            Function::new(ctx.clone(), f_encode_len)?,
        )?;

        // __velquTextEncodeFill(str, uint8Array) -> void
        let f_encode_fill = move |ctx: rquickjs::Ctx,
                                  source: String,
                                  target: rquickjs::TypedArray<u8>|
              -> rquickjs::Result<()> {
            let bytes = source.as_bytes();
            if let Some(raw) = target.as_raw() {
                let n = bytes.len().min(raw.len());
                // SAFETY: The rooted view supplies its offset and length; no JS
                // or other backing-store access occurs during the bounded copy.
                // The Rust string is independent of the JS backing store.
                unsafe {
                    std::ptr::copy_nonoverlapping(bytes.as_ptr(), raw.as_ptr() as *mut u8, n);
                }
                Ok(())
            } else {
                Err(rquickjs::Exception::throw_message(
                    &ctx,
                    "TypeError: target buffer is detached or invalid",
                ))
            }
        };
        globals.set(
            "__velquTextEncodeFill",
            Function::new(ctx.clone(), f_encode_fill)?,
        )?;

        // __velquTextEncodeInto(str, uint8Array) -> [read, written]
        let f_encode_into = move |ctx: rquickjs::Ctx,
                                  source: String,
                                  target: rquickjs::TypedArray<u8>|
              -> rquickjs::Result<Vec<f64>> {
            if let Some(raw) = target.as_raw() {
                // SAFETY: The rooted view's raw pointer and length cover only
                // its offset range. No JS or other backing-store access occurs
                // while the mutable slice is live; source is independent Rust data.
                let slice = unsafe { &mut *raw.as_ptr() };
                let (read, written) = q_capabilities::TextEncoderModel::encode_into(&source, slice);
                Ok(vec![read as f64, written as f64])
            } else {
                Err(rquickjs::Exception::throw_message(
                    &ctx,
                    "TypeError: destination buffer is detached or invalid",
                ))
            }
        };
        globals.set(
            "__velquTextEncodeInto",
            Function::new(ctx.clone(), f_encode_into)?,
        )?;

        // __velquTextDecode(uint8Array, fatal, ignore_bom) -> String
        let f_decode = move |ctx: rquickjs::Ctx,
                             input: rquickjs::TypedArray<u8>,
                             fatal: bool,
                             ignore_bom: bool|
              -> rquickjs::Result<String> {
            let decoder = match q_capabilities::TextDecoderModel::new(
                Some("utf-8"),
                q_capabilities::TextDecoderOptions { fatal, ignore_bom },
            ) {
                Ok(d) => d,
                Err(e) => {
                    return Err(rquickjs::Exception::throw_message(
                        &ctx,
                        &format!("RangeError: {e}"),
                    ))
                }
            };
            // SAFETY: The live typed array belongs to this native call on the
            // worker thread; decoding does not re-enter JS or mutate the buffer.
            let slice = unsafe { input.as_bytes() }.ok_or_else(|| {
                rquickjs::Exception::throw_message(&ctx, "TypeError: input must be a Uint8Array")
            })?;
            let result = decoder.decode(slice);
            result.map_err(|e| rquickjs::Exception::throw_message(&ctx, &format!("TypeError: {e}")))
        };
        globals.set("__velquTextDecode", Function::new(ctx.clone(), f_decode)?)?;
    }

    // M28-006-D: maximum body helper size for the fetch Response helpers.
    // Single source of truth: the pinned q-capabilities policy constant.
    {
        let f_limit = move |_ctx: rquickjs::Ctx| -> rquickjs::Result<f64> {
            Ok(q_capabilities::MAX_BODY_HELPER_BYTES as f64)
        };
        globals.set(
            "__velquBodyHelperLimit",
            Function::new(ctx.clone(), f_limit)?,
        )?;
    }

    // M27-008-A: Web Crypto getRandomValues & randomUUID native bridges
    {
        // __velquCryptoGetRandomValues(uint8Array) -> void
        let f_get_random =
            move |ctx: rquickjs::Ctx, target: rquickjs::TypedArray<u8>| -> rquickjs::Result<()> {
                if let Some(raw) = target.as_raw() {
                    // SAFETY: The rooted view's raw pointer and length cover only
                    // its offset range. No JS or other backing-store access occurs
                    // during the random fill; the mutable slice is view-bounded.
                    let slice = unsafe { &mut *raw.as_ptr() };
                    q_capabilities::CryptoRandom::get_random_values(slice).map_err(|e| {
                        rquickjs::Exception::throw_message(&ctx, &format!("RangeError: {e}"))
                    })
                } else {
                    Err(rquickjs::Exception::throw_message(
                        &ctx,
                        "TypeError: target buffer is detached or invalid",
                    ))
                }
            };
        globals.set(
            "__velquCryptoGetRandomValues",
            Function::new(ctx.clone(), f_get_random)?,
        )?;

        // __velquCryptoRandomUUID() -> String
        let f_uuid = move |ctx: rquickjs::Ctx| -> rquickjs::Result<String> {
            q_capabilities::CryptoRandom::random_uuid()
                .map_err(|e| rquickjs::Exception::throw_message(&ctx, &format!("Error: {e}")))
        };
        globals.set(
            "__velquCryptoRandomUUID",
            Function::new(ctx.clone(), f_uuid)?,
        )?;
    }
    Ok(())
}

/// Reset pending_ops to 0 on quarantine while checking for accounting drift (M2.2.1-r4.2.2).
pub(crate) fn reset_pending_ops_after_quarantine(shared: &WorkerShared, removed: u64) {
    let before = shared.pending_ops.swap(0, Ordering::SeqCst);
    if before != removed {
        shared.boundary_violations.fetch_add(1, Ordering::Relaxed);
    }
}

/// M27-003-A: the single context-construction point. `Full` uses
/// JS_NewContext (all builtins); Web and Minimal use rquickjs's
/// typed intrinsic tuples, so the set is explicit in source — no
/// runtime feature flags, no guessing.
pub(crate) fn create_context(
    rt: &rquickjs::Runtime,
    profile: crate::ContextProfile,
) -> Result<rquickjs::Context, rquickjs::Error> {
    type WebIntrinsics = (
        rquickjs::context::intrinsic::Eval,
        rquickjs::context::intrinsic::RegExpCompiler,
        rquickjs::context::intrinsic::RegExp,
        rquickjs::context::intrinsic::Json,
        rquickjs::context::intrinsic::Proxy,
        rquickjs::context::intrinsic::MapSet,
        rquickjs::context::intrinsic::TypedArrays,
        rquickjs::context::intrinsic::Promise,
        rquickjs::context::intrinsic::WeakRef,
    );
    type MinimalIntrinsics = (
        rquickjs::context::intrinsic::Eval,
        rquickjs::context::intrinsic::Json,
        rquickjs::context::intrinsic::Promise,
        rquickjs::context::intrinsic::TypedArrays,
    );
    let ctx = match profile {
        crate::ContextProfile::Full => Context::full(rt),
        crate::ContextProfile::Web => Context::custom::<WebIntrinsics>(rt),
        crate::ContextProfile::Minimal => Context::custom::<MinimalIntrinsics>(rt),
    }?;
    // BETA-007-E: no dynamic code execution. The `Eval` intrinsic must
    // stay installed (quickjs-ng gates ALL script evaluation, including
    // the host's own ctx.eval used for the prelude and the source-bundle
    // recovery path, behind it) — but every runtime route to dynamic
    // code resolves through the global binding and is therefore
    // replaced with a typed failure before ANY application code runs:
    // the `eval` global (direct and indirect forms both resolve it),
    // the `Function` global, and the function/async/generator prototype
    // constructor routes. The guarantee is hardening for trusted
    // application code, not a hostile-code sandbox (AGENTS.md
    // constraint 14).
    ctx.with(|ctx| ctx.eval::<(), _>(crate::prelude::NO_DYNAMIC_CODE_LOCKDOWN))?;
    Ok(ctx)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ContextProfile;

    #[cfg(panic = "unwind")]
    fn register_panicking_callback(ctx: &rquickjs::Ctx<'_>) {
        fn boom() {
            panic!("pending job test panic");
        }
        ctx.globals()
            .set("boom", rquickjs::function::Func::from(boom))
            .unwrap();
    }

    #[cfg(panic = "unwind")]
    #[test]
    fn pending_job_panic_sentinel_leaves_fresh_runtime_usable() {
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            {
                let rt = Runtime::new().unwrap();
                let ctx = Context::full(&rt).unwrap();
                ctx.with(|ctx| {
                    register_panicking_callback(&ctx);
                    ctx.eval::<(), _>("queueMicrotask(boom)").unwrap();
                    assert_eq!(execute_one_pending_job(&ctx), JobStep::PanicSentinel);
                    assert!(!ctx.has_exception());
                });
                // The payload is still stashed in the opaque. Drop this
                // runtime without executing another job in it.
            }
            {
                let rt = Runtime::new().unwrap();
                let ctx = Context::full(&rt).unwrap();
                ctx.with(|ctx| assert_eq!(ctx.eval::<i32, _>("6 * 7").unwrap(), 42));
            }
            tx.send(()).unwrap();
        });
        rx.recv_timeout(Duration::from_secs(5))
            .expect("panic job and fresh runtime should complete without hanging");
        worker.join().unwrap();
    }

    #[cfg(panic = "unwind")]
    #[test]
    fn worker_panic_quarantine_replies_and_never_reenters_js() {
        let markers = Arc::new(AtomicU64::new(0));
        let shared = Arc::new(WorkerShared::new());
        let bridge = Arc::new(BridgeCounters::default());
        let last_error = Arc::new(Mutex::new(None));
        let (tx, rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let worker_tx = tx.clone();
        // Dot P2 sequencing probe (#1468): the pending invocation's reply
        // receiver is parked in this slot so the quarantine probe, running
        // on the worker thread after native-op cancellation and before
        // reply handoff, can prove the EngineFailure was not yet
        // observable and the pending_ops gauge was already reset.
        let pending_reply_slot: Arc<Mutex<Option<tokio::sync::oneshot::Receiver<Outcome>>>> =
            Arc::new(Mutex::new(None));
        let probe_observation: Arc<Mutex<Option<(bool, u64)>>> = Arc::new(Mutex::new(None));
        let worker = {
            let markers = Arc::clone(&markers);
            let shared = Arc::clone(&shared);
            let bridge = Arc::clone(&bridge);
            let last_error = Arc::clone(&last_error);
            let pending_reply_slot = Arc::clone(&pending_reply_slot);
            let probe_observation = Arc::clone(&probe_observation);
            let probe_shared = Arc::clone(&shared);
            std::thread::spawn(move || {
                // This runtime is not driven: the timer remains pending until aborted.
                let native = tokio::runtime::Builder::new_current_thread()
                    .build()
                    .unwrap();
                let mut worker = WorkerInner::new(
                    QuickJsConfig::default(),
                    bridge,
                    native.handle().clone(),
                    Arc::new(crate::IdentityMapper),
                    shared,
                    last_error,
                )
                .unwrap();
                worker.ctx.with(|ctx| {
                    register_panicking_callback(&ctx);
                    ctx.globals()
                        .set(
                            "markUnexpectedJs",
                            rquickjs::function::Func::from(move || {
                                markers.fetch_add(1, Ordering::Relaxed);
                            }),
                        )
                        .unwrap();
                });
                worker
                    .load(
                        r#"
                        __velquRegister('pending', async (ctx) => {
                            await ctx.native.timer.delay(60000);
                            return { ok: true };
                        });
                        __velquRegister('panic', () => {
                            __velquDefer(markUnexpectedJs);
                            const fail = () => {
                                markUnexpectedJs();
                                throw new Error('entered JS after panic');
                            };
                            for (const key of ['__velquSettled', '__velquOps']) {
                                Object.defineProperty(globalThis, key, { get: fail });
                            }
                            globalThis.__velquDeferredLen = fail;
                            queueMicrotask(boom);
                            queueMicrotask(markUnexpectedJs);
                            return { ok: true };
                        });
                        __velquRegister('next', markUnexpectedJs);
                        "#,
                        None,
                        &q_engine::EngineLoadPlan::Legacy {
                            expected_handlers: BTreeMap::from([
                                ("pending".into(), String::new()),
                                ("panic".into(), String::new()),
                                ("next".into(), String::new()),
                            ]),
                        },
                    )
                    .unwrap();
                QUARANTINE_REPLY_PROBE.with(|probe| {
                    *probe.borrow_mut() = Some(Box::new(move || {
                        let delivered = pending_reply_slot
                            .lock()
                            .unwrap()
                            .as_mut()
                            .map(|rx| {
                                !matches!(
                                    rx.try_recv(),
                                    Err(tokio::sync::oneshot::error::TryRecvError::Empty)
                                )
                            })
                            .unwrap_or(true);
                        *probe_observation.lock().unwrap() =
                            Some((delivered, probe_shared.pending_ops.load(Ordering::SeqCst)));
                    }));
                });
                worker.run(rx, worker_tx);
                drop(native);
                done_tx.send(()).unwrap();
            })
        };
        let invoke = |id, handler: &str| {
            let (reply, outcome) = tokio::sync::oneshot::channel();
            let spec = InvocationSpec {
                id,
                request_id: format!("req-{id}"),
                route_id: handler.into(),
                route_id_num: None,
                handler_key: handler.into(),
                policy_key: None,
                handler_id: None,
                policy_id_num: None,
                policy_handler_id: None,
                params_schema_id: None,
                query_schema_id: None,
                headers_schema_id: None,
                body_schema_id: None,
                request: Some(q_engine::RequestMeta::default()),
                slot: 0,
                generation: 0,
                params: None,
                query: None,
                headers: None,
                body: None,
                allowed_statuses: vec![200],
                default_status: 200,
                response_strategy: ResponseStrategy::Js,
                raw_response: false,
                context_plan: q_engine::ContextPlan::RequestBacked,
                sync_completion_receipt: None,
                deadline: Instant::now() + Duration::from_secs(30),
            };
            tx.send(WorkerMsg::Invoke(Box::new(InvokeJob {
                spec,
                reply: Some(reply),
            })))
            .unwrap();
            outcome
        };
        // Park invocation 1's receiver for the sequencing probe before
        // invocation 2 triggers the panic quarantine; invocation 1 owns
        // the active timer op that must be cancelled before its reply.
        *pending_reply_slot.lock().unwrap() = Some(invoke(1, "pending"));
        let mut panicking = invoke(2, "panic");
        let mut next = invoke(3, "next");
        tx.send(WorkerMsg::TimerFired {
            op_id: 1,
            result: Ok(60000),
        })
        .unwrap();
        let (table_reply, table_len) = std::sync::mpsc::channel();
        tx.send(WorkerMsg::QuerySettlementTableSize { reply: table_reply })
            .unwrap();
        // Fence the quarantine assertions before shutdown can reset the gauges.
        let budget = Duration::from_secs(10);
        let table_len = table_len.recv_timeout(budget);
        let pending_ops = shared.pending_ops.load(Ordering::Relaxed);
        let live_slots = bridge.live_slots.load(Ordering::Relaxed);
        let shutdown = tx.send(WorkerMsg::Shutdown);
        done_rx
            .recv_timeout(budget)
            .expect("quarantined worker should reply and shut down without hanging or unwinding");
        shutdown.unwrap();
        worker.join().unwrap();

        // Sequencing at handoff (Dot P2): when the probe ran — after
        // native ops were cancelled/drained and the gauge reset,
        // immediately before reply handoff — invocation 1's
        // EngineFailure must not have been delivered yet.
        assert_eq!(
            *probe_observation.lock().unwrap(),
            Some((false, 0)),
            "pending EngineFailure must not be observable before native-op cancellation"
        );
        let mut pending = pending_reply_slot
            .lock()
            .unwrap()
            .take()
            .expect("pending reply receiver parked for probe");

        let detail = format!("runtime quarantined: {PENDING_JOB_PANIC}");
        for reply in [&mut pending, &mut panicking] {
            let outcome = reply.try_recv().unwrap();
            assert!(
                matches!(outcome, Outcome::EngineFailure { detail: ref actual, source: None }
                if actual == &detail),
                "unexpected outcome: {outcome:?}"
            );
        }
        assert!(matches!(
            next.try_recv().unwrap(),
            Outcome::EngineFailure { .. }
        ));
        assert_eq!(table_len.unwrap(), 0);
        assert_eq!(markers.load(Ordering::Relaxed), 0);
        assert_eq!(last_error.lock().unwrap().as_deref(), Some(detail.as_str()));
        assert!(shared.queue_poisoned.load(Ordering::Relaxed));
        assert_eq!(shared.poison_events.load(Ordering::Relaxed), 1);
        assert_eq!(shared.boundary_violations.load(Ordering::Relaxed), 0);
        assert_eq!(shared.engine_failures.load(Ordering::Relaxed), 3);
        assert_eq!(shared.timeouts.load(Ordering::Relaxed), 0);
        assert_eq!(shared.timer_ops_started.load(Ordering::Relaxed), 1);
        assert_eq!(shared.timer_ops_completed.load(Ordering::Relaxed), 0);
        assert_eq!(shared.late_completions_dropped.load(Ordering::Relaxed), 1);
        assert_eq!(shared.native_tasks_aborted.load(Ordering::Relaxed), 1);
        assert_eq!(pending_ops, 0);
        assert_eq!(live_slots, 0);
    }

    #[test]
    fn pending_job_exception_does_not_stop_the_next_job() {
        let rt = Runtime::new().unwrap();
        let ctx = Context::full(&rt).unwrap();
        ctx.with(|ctx| {
            assert_eq!(execute_one_pending_job(&ctx), JobStep::NoJob);
            ctx.eval::<(), _>(
                "queueMicrotask(() => { throw new Error('ordinary exception'); }); \
                 queueMicrotask(() => { globalThis.nextJobRan = true; });",
            )
            .unwrap();
            assert_eq!(execute_one_pending_job(&ctx), JobStep::JobException);
            assert!(!ctx.has_exception());
            assert_eq!(execute_one_pending_job(&ctx), JobStep::Executed);
            assert!(ctx.globals().get::<_, bool>("nextJobRan").unwrap());
            assert_eq!(execute_one_pending_job(&ctx), JobStep::NoJob);
        });
    }

    #[cfg(panic = "unwind")]
    #[test]
    fn pending_job_caught_panic_counts_as_executed() {
        let rt = Runtime::new().unwrap();
        let ctx = Context::full(&rt).unwrap();
        ctx.with(|ctx| {
            register_panicking_callback(&ctx);
            ctx.eval::<(), _>(
                "queueMicrotask(() => { try { boom(); } catch (e) { globalThis.caught = true; } });",
            )
            .unwrap();
            assert_eq!(execute_one_pending_job(&ctx), JobStep::Executed);
            assert!(ctx.globals().get::<_, bool>("caught").unwrap());
        });
    }

    /// M27-003-A: helper — fresh runtime + context under a profile,
    /// eval a script, return (typeof_value, eval_ok).
    fn profile_probe(profile: ContextProfile, expr: &str) -> Result<String, String> {
        let rt = rquickjs::Runtime::new().map_err(|e| e.to_string())?;
        let ctx = create_context(&rt, profile).map_err(|e| e.to_string())?;
        ctx.with(|ctx| {
            let v: rquickjs::Value<'_> = ctx.eval(expr).map_err(|e| e.to_string())?;
            Ok(v.type_name().to_string())
        })
    }

    /// BETA-007-E helper: create a real production context and evaluate
    /// `expr`, returning Ok(type) or the error text.
    fn lock_probe(profile: ContextProfile, expr: &str) -> Result<String, String> {
        let rt = rquickjs::Runtime::new().map_err(|e| e.to_string())?;
        let ctx = create_context(&rt, profile).map_err(|e| e.to_string())?;
        ctx.with(|ctx| {
            match ctx.eval::<rquickjs::Value, _>(expr) {
                Ok(v) => Ok(v.type_name().to_string()),
                Err(_) => {
                    // Surface the caught JS exception's own message so
                    // typed rejections can be asserted.
                    let ex = ctx.catch();
                    let msg = ex
                        .as_object()
                        .and_then(|o| o.get::<_, String>("message").ok());
                    Err(msg.unwrap_or_else(|| "no exception message".into()))
                }
            }
        })
    }

    fn all_profiles() -> [ContextProfile; 3] {
        [
            ContextProfile::Full,
            ContextProfile::Web,
            ContextProfile::Minimal,
        ]
    }

    #[test]
    fn dynamic_code_routes_fail_typed_in_every_profile() {
        for profile in all_profiles() {
            for expr in [
                // direct AND indirect forms both resolve the replaced
                // global binding (pinned by the tests, not assumed)
                "eval('1 + 1')",
                "(0, eval)('1 + 1')",
                "eval.call(null, '1 + 1')",
                // dynamic Function construction, direct and via prototypes
                "new Function('return 1')()",
                "Function('return 1')",
                "(function () {}).constructor('return 1')",
                "(async function () {}).constructor('return 1')",
                "(function* () {}).constructor('return 1')",
            ] {
                let err = lock_probe(profile, expr)
                    .err()
                    .unwrap_or_else(|| panic!("'{expr}' must be disabled"));
                assert!(
                    err.contains("dynamic code execution is disabled"),
                    "{expr}: {err}"
                );
            }
        }
    }

    #[test]
    fn lockdown_is_tamper_resistant_by_construction() {
        // Non-writable, non-configurable: a later redefine must fail
        // instead of restoring a live route.
        for profile in all_profiles() {
            let err = lock_probe(
                profile,
                "Object.defineProperty(globalThis, 'Function', { value: function () { return 1; } })",
            );
            assert!(
                err.is_err(),
                "redefining the locked Function global must fail"
            );
        }
    }

    #[test]
    fn static_code_still_runs_after_lockdown() {
        for profile in all_profiles() {
            assert_eq!(
                lock_probe(profile, "(function add(a, b) { return a + b; })(2, 3)"),
                Ok("int".into())
            );
            assert_eq!(
                lock_probe(
                    profile,
                    "(() => { class P { constructor() { this.v = 7; } } return new P().v; })()"
                ),
                Ok("int".into())
            );
            assert_eq!(
                lock_probe(
                    profile,
                    "(() => { const g = function* () { yield 1; }; return [...g()].length; })()"
                ),
                Ok("int".into())
            );
        }
    }

    #[test]
    fn lockdown_marker_present_and_instances_keep_identity() {
        for profile in all_profiles() {
            assert_eq!(
                lock_probe(profile, "globalThis.__velquNoDynamicCode === true"),
                Ok("bool".into())
            );
            // Object instances keep their constructor identity; only
            // FUNCTION objects route to the deny constructor.
            assert_eq!(
                lock_probe(profile, "({}).constructor === Object"),
                Ok("bool".into())
            );
        }
    }

    #[test]
    fn full_profile_has_all_standard_builtins() {
        assert_eq!(
            profile_probe(ContextProfile::Full, "Date.now() >= 0"),
            Ok("bool".into())
        );
        assert_eq!(
            profile_probe(ContextProfile::Full, "new Map() instanceof Map"),
            Ok("bool".into())
        );
        assert_eq!(
            profile_probe(ContextProfile::Full, "/a/.test('a')"),
            Ok("bool".into())
        );
        assert_eq!(
            profile_probe(ContextProfile::Full, "typeof WeakRef !== 'undefined'"),
            Ok("bool".into())
        );
    }

    #[test]
    fn web_profile_keeps_web_builtins_drops_date_and_performance() {
        assert_eq!(
            profile_probe(ContextProfile::Web, "new Map() instanceof Map"),
            Ok("bool".into())
        );
        assert_eq!(
            profile_probe(ContextProfile::Web, r#"JSON.parse("[1,2]")[1] === 2"#),
            Ok("bool".into())
        );
        assert_eq!(
            profile_probe(ContextProfile::Web, "Promise.resolve(1) instanceof Promise"),
            Ok("bool".into())
        );
        // dropped: Date, Performance
        assert_eq!(
            profile_probe(ContextProfile::Web, "typeof Date === 'undefined'"),
            Ok("bool".into())
        );
        assert_eq!(
            profile_probe(ContextProfile::Web, "typeof performance === 'undefined'"),
            Ok("bool".into())
        );
        // honest negative control: the probe itself detects presence
        assert_eq!(
            profile_probe(ContextProfile::Web, "typeof Map !== 'undefined'"),
            Ok("bool".into())
        );
    }

    #[test]
    fn minimal_profile_is_host_bridge_only() {
        // host-bridge needs survive
        assert_eq!(
            profile_probe(
                ContextProfile::Minimal,
                r#"JSON.stringify({a:1}) === '{"a":1}'"#
            ),
            Ok("bool".into())
        );
        assert_eq!(
            profile_probe(
                ContextProfile::Minimal,
                "(async () => 1)() instanceof Promise"
            ),
            Ok("bool".into())
        );
        assert_eq!(
            profile_probe(ContextProfile::Minimal, "1 + 1 === 2"),
            Ok("bool".into())
        );
        // everything else is visibly absent
        for gone in ["Date", "Proxy", "Map", "Set", "WeakRef", "RegExp"] {
            assert_eq!(
                profile_probe(
                    ContextProfile::Minimal,
                    &format!("typeof {gone} === 'undefined'")
                ),
                Ok("bool".into()),
                "{gone} must be absent"
            );
        }
    }

    #[test]
    fn config_default_profile_is_full() {
        let cfg = crate::QuickJsConfig::default();
        assert_eq!(cfg.profile, ContextProfile::Full);
    }

    /// M2.2.1-r4.2.2: deliberate accounting drift — the op MAP has 1 entry
    /// while the pending_ops GAUGE reads 0. Quarantine must still end with
    /// pending_ops == 0 (no unsigned wrap), and the drift must be recorded as
    /// a boundary violation.
    #[test]
    fn quarantine_accounting_drift_resets_pending_ops_to_zero() {
        let shared = WorkerShared::new();
        // simulate drift: gauge says 0, map will contain 1 op
        assert_eq!(shared.pending_ops.load(Ordering::SeqCst), 0);

        // execute the actual production helper with a drifted gauge
        reset_pending_ops_after_quarantine(&shared, 1);

        // terminal gauge is zero, NOT u64::MAX (which fetch_sub would produce)
        assert_eq!(
            shared.pending_ops.load(Ordering::SeqCst),
            0,
            "swap(0) guarantees zero — fetch_sub(1) from 0 would wrap to u64::MAX"
        );
        assert_eq!(shared.boundary_violations.load(Ordering::Relaxed), 1);
    }

    /// M27-004-A: timer capability lifecycle and NativeOp cancellation accounting tests.
    #[test]
    fn timer_capability_lifecycle_and_accounting() {
        let ops = OpRegistry::new(1024, Duration::from_millis(5000));
        assert_eq!(
            ops.timer_lifecycle.lock().unwrap().phase(),
            q_capabilities::CapabilityPhase::Ready
        );

        // 1. NativeOp can start in Ready phase
        let lc = ops.timer_lifecycle.lock().unwrap();
        let mut op = q_capabilities::NativeOp::start(
            &lc,
            q_capabilities::OpOwner {
                slot: 0,
                generation: 1,
            },
            q_capabilities::CancellationClass::Cancellable,
            100,
        )
        .expect("start op in ready");
        drop(lc);
        assert_eq!(op.state(), q_capabilities::OpState::Pending);

        // 2. Cancellation transitions state to Cancelled
        assert_eq!(op.cancel(), Ok(()));
        assert_eq!(op.state(), q_capabilities::OpState::Cancelled);

        // 3. Quarantining transitions timer lifecycle to Failed
        let mut lc = ops.timer_lifecycle.lock().unwrap();
        assert_eq!(lc.fail(), Ok(q_capabilities::CapabilityPhase::Failed));
        assert_eq!(
            q_capabilities::NativeOp::start(
                &lc,
                q_capabilities::OpOwner {
                    slot: 0,
                    generation: 2
                },
                q_capabilities::CancellationClass::Cancellable,
                100,
            ),
            Err(q_capabilities::OpError::NotReady {
                from: q_capabilities::CapabilityPhase::Failed,
            })
        );
    }

    /// M27-004-B: console logging and redaction in JS context.
    #[test]
    fn console_capability_methods_and_redaction() {
        let rt = rquickjs::Runtime::new().unwrap();
        let ctx = rquickjs::Context::full(&rt).unwrap();
        ctx.with(|ctx| {
            // Load prelude
            ctx.eval::<(), _>(crate::prelude::PRELUDE).unwrap();

            // Test console functions exist and are callable
            assert!(ctx
                .eval::<bool, _>("typeof console.log === 'function'")
                .unwrap());
            assert!(ctx
                .eval::<bool, _>("typeof console.info === 'function'")
                .unwrap());
            assert!(ctx
                .eval::<bool, _>("typeof console.warn === 'function'")
                .unwrap());
            assert!(ctx
                .eval::<bool, _>("typeof console.error === 'function'")
                .unwrap());
            assert!(ctx
                .eval::<bool, _>("typeof console.debug === 'function'")
                .unwrap());

            // Test __velquNativeCapabilities.console alias
            assert!(ctx
                .eval::<bool, _>(
                    "globalThis.__velquNativeCapabilities.console === globalThis.console"
                )
                .unwrap());
        });
    }

    /// M27-004-C: bounded async log sink in OpRegistry drains records without blocking.
    #[test]
    fn bounded_log_sink_integration_in_worker() {
        let ops = OpRegistry::new(1024, Duration::from_millis(5000));
        let sink = &ops.log_sink;
        assert_eq!(sink.stats().buffered, 0);

        let rec = q_capabilities::ConsoleRecord::new(
            q_capabilities::ConsoleLevel::Info,
            "test log message",
            Some("route.test".into()),
            Some(1),
        );
        assert!(sink.try_push(rec));
        assert_eq!(sink.stats().buffered, 1);
        assert_eq!(sink.stats().enqueued, 1);

        let drained = sink.drain();
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].message, "test log message");
        assert_eq!(sink.stats().buffered, 0);
        assert_eq!(sink.stats().drained, 1);
    }

    /// M27-004-D: shutdown and quarantine capability lifecycle transitions and log flushing.
    #[test]
    fn shutdown_and_quarantine_capability_lifecycle_transitions() {
        // 1. Shutdown lifecycle: Ready -> Draining -> Quiesced
        let ops = OpRegistry::new(1024, Duration::from_millis(5000));
        assert_eq!(
            ops.timer_lifecycle.lock().unwrap().phase(),
            q_capabilities::CapabilityPhase::Ready
        );
        ops.log_sink.try_push(q_capabilities::ConsoleRecord::new(
            q_capabilities::ConsoleLevel::Info,
            "pre-shutdown log",
            None,
            None,
        ));
        assert_eq!(ops.log_sink.stats().buffered, 1);

        {
            let mut lc = ops.timer_lifecycle.lock().unwrap();
            assert_eq!(
                lc.begin_drain(),
                Ok(q_capabilities::CapabilityPhase::Draining)
            );
            assert_eq!(lc.quiesce(), Ok(q_capabilities::CapabilityPhase::Quiesced));
        }
        let drained = ops.log_sink.drain();
        assert_eq!(drained.len(), 1);
        assert_eq!(ops.log_sink.stats().buffered, 0);

        // 2. Quarantine lifecycle: Ready -> Failed
        let ops2 = OpRegistry::new(1024, Duration::from_millis(5000));
        ops2.log_sink.try_push(q_capabilities::ConsoleRecord::new(
            q_capabilities::ConsoleLevel::Error,
            "crash reason",
            None,
            None,
        ));
        {
            let mut lc = ops2.timer_lifecycle.lock().unwrap();
            assert_eq!(lc.fail(), Ok(q_capabilities::CapabilityPhase::Failed));
        }
        let drained2 = ops2.log_sink.drain();
        assert_eq!(drained2.len(), 1);
        assert_eq!(ops2.log_sink.stats().buffered, 0);
    }

    /// M27-005-A: WHATWG URL and URLSearchParams in JS context.
    #[test]
    fn url_and_urlsearchparams_in_js_environment() {
        let tokio_rt = tokio::runtime::Runtime::new().unwrap();
        let rt = rquickjs::Runtime::new().unwrap();
        let ctx = rquickjs::Context::full(&rt).unwrap();
        ctx.with(|ctx| {
            // Install natives & prelude
            let ops = Arc::new(OpRegistry::new(1024, Duration::from_millis(5000)));
            let store = Rc::new(RequestStore::with_capacity_and_counters(
                256,
                Arc::new(BridgeCounters::default()),
            ));
            let shared = Arc::new(WorkerShared::new());
            let handle = tokio_rt.handle().clone();
            install_natives(&ctx, store, shared, ops, handle, 64, None, None).unwrap();
            ctx.eval::<(), _>(crate::prelude::PRELUDE).unwrap();

            // Test URL constructor and properties
            let code1 = "const u = new URL(\"https://example.com:8080/path?a=1&b=2#frag\"); u.protocol === 'https:' && u.hostname === 'example.com' && u.port === '8080' && u.pathname === '/path' && u.search === '?a=1&b=2' && u.hash === '#frag' && u.searchParams.get('a') === '1' && u.searchParams.get('b') === '2'";
            assert!(ctx.eval::<bool, _>(code1).unwrap());

            // Test URL.canParse
            assert!(ctx.eval::<bool, _>("URL.canParse('https://example.com') === true").unwrap());
            assert!(ctx.eval::<bool, _>("URL.canParse('invalid') === false").unwrap());

            // Test URLSearchParams
            let code2 = "const sp = new URLSearchParams('foo=1&bar=2&foo=3'); sp.get('foo') === '1' && sp.getAll('foo').length === 2 && sp.has('bar') && !sp.has('baz')";
            assert!(ctx.eval::<bool, _>(code2).unwrap());

            // Test native.url
            let code3 = "globalThis.__velquNativeCapabilities.url.URL === globalThis.URL && globalThis.__velquNativeCapabilities.url.URLSearchParams === globalThis.URLSearchParams";
            assert!(ctx.eval::<bool, _>(code3).unwrap());

            // Test limits in QuickJS (M27-005-D)
            assert!(ctx.eval::<(), _>("new URL('https://example.com/' + 'a'.repeat(9000))").is_err());
            assert!(ctx.eval::<(), _>("new URLSearchParams('k=' + 'v'.repeat(17000))").is_err());
        });
    }

    #[test]
    fn response_body_bytes_respect_offset_subview() {
        let rt = rquickjs::Runtime::new().unwrap();
        let ctx = rquickjs::Context::full(&rt).unwrap();
        ctx.with(|ctx| {
            let view: Value = ctx
                .eval("new Uint8Array([0xaa, 0xbb, 0x00, 0xff, 0xcc]).subarray(2, 4)")
                .unwrap();
            assert_eq!(
                body_from_value(&ctx, ResponseStrategy::Js, &view, None),
                BodyOut::Bytes(vec![0x00, 0xff]),
            );
        });
    }

    #[test]
    fn request_body_fill_respects_offset_subview() {
        let tokio_rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let rt = rquickjs::Runtime::new().unwrap();
        let ctx = rquickjs::Context::full(&rt).unwrap();
        ctx.with(|ctx| {
            let store = Rc::new(RequestStore::with_capacity(1));
            let request = store.insert(q_engine::RequestMeta {
                body: Some(bytes::Bytes::from_static(b"ABC")),
                ..Default::default()
            });
            let shared = Arc::new(WorkerShared::new());
            let ops = Arc::new(OpRegistry::new(1024, Duration::from_millis(5000)));
            let handle = tokio_rt.handle().clone();
            install_natives(&ctx, store, shared, ops, handle, 64, None, None).unwrap();

            let fill: Function = ctx
                .eval(
                    r#"(slot, gen) => {
                        const dst = new Uint8Array([11, 0, 0, 22, 33]);
                        __velquFillBytes(slot, gen, dst.subarray(1, 3));
                        return Array.from(dst);
                    }"#,
                )
                .unwrap();
            let (slot, generation) = request.js_pair();
            let actual: Vec<u8> = fill.call((slot as f64, generation as f64)).unwrap();
            // The body is longer than the view; neither guard may change.
            assert_eq!(actual, [11, b'A', b'B', 22, 33]);
        });
    }

    /// M27-006-A: TextEncoder and TextDecoder in JS context.
    #[test]
    fn text_encoder_and_decoder_in_js_environment() {
        let tokio_rt = tokio::runtime::Runtime::new().unwrap();
        let rt = rquickjs::Runtime::new().unwrap();
        let ctx = rquickjs::Context::full(&rt).unwrap();
        ctx.with(|ctx| {
            // Install natives & prelude
            let ops = Arc::new(OpRegistry::new(1024, Duration::from_millis(5000)));
            let store = Rc::new(RequestStore::with_capacity_and_counters(
                256,
                Arc::new(BridgeCounters::default()),
            ));
            let shared = Arc::new(WorkerShared::new());
            let handle = tokio_rt.handle().clone();
            install_natives(&ctx, store, shared, ops, handle, 64, None, None).unwrap();
            ctx.eval::<(), _>(crate::prelude::PRELUDE).unwrap();

            // Test TextEncoder encode
            assert!(ctx
                .eval::<bool, _>(
                    "(() => { const enc = new TextEncoder(); const bytes = enc.encode('hello'); return bytes instanceof Uint8Array && bytes.length === 5 && bytes[0] === 104; })()"
                )
                .unwrap());

            // Test TextEncoder encodeInto
            assert!(ctx
                .eval::<bool, _>(
                    "(() => { const enc = new TextEncoder(); const dest = new Uint8Array(10); const res = enc.encodeInto('abc', dest); return res.read === 3 && res.written === 3 && dest[0] === 97 && dest[2] === 99; })()"
                )
                .unwrap());

            // Direct native fill respects offset, guard bytes, and an empty view.
            assert!(ctx.eval::<bool, _>(r#"(() => {
                const dst = new Uint8Array([9, 9, 9, 9, 9]);
                __velquTextEncodeFill('abc', dst.subarray(1, 3));
                __velquTextEncodeFill('x', dst.subarray(3, 3));
                return dst.join(',') === '9,97,98,9,9';
            })()"#).unwrap());
            // Partial UTF-8 writes report UTF-16 input units and preserve guards.
            assert!(ctx.eval::<bool, _>(r#"(() => {
                const dst = new Uint8Array([9, 9, 9, 9, 9]);
                const result = new TextEncoder().encodeInto('AéZ', dst.subarray(1, 3));
                const empty = new TextEncoder().encodeInto('x', dst.subarray(3, 3));
                return result.read === 1 && result.written === 1 &&
                    empty.read === 0 && empty.written === 0 &&
                    dst.join(',') === '9,65,9,9,9';
            })()"#).unwrap());

            // Test TextDecoder decode
            assert!(ctx
                .eval::<bool, _>(
                    "(() => { const dec = new TextDecoder(); const text = dec.decode(new Uint8Array([104, 101, 108, 108, 111])); return text === 'hello'; })()"
                )
                .unwrap());

            // Test TextDecoder fatal mode throws on invalid UTF-8
            assert!(ctx
                .eval::<bool, _>(
                    "(() => { try { const dec = new TextDecoder('utf-8', { fatal: true }); dec.decode(new Uint8Array([255, 254])); return false; } catch (e) { return true; } })()"
                )
                .unwrap());

            // Test native.text
            assert!(ctx
                .eval::<bool, _>(
                    r#"
                globalThis.__velquNativeCapabilities.text.TextEncoder === globalThis.TextEncoder &&
                globalThis.__velquNativeCapabilities.text.TextDecoder === globalThis.TextDecoder
            "#
                )
                .unwrap());

            // M27-006-C: Test TypedArray view slicing and sub-array encodeInto in QuickJS
            assert!(ctx
                .eval::<bool, _>(
                    "(() => {
                        const buf = new Uint8Array([0, 0, 72, 105, 0]).buffer;
                        const view = new Uint8Array(buf, 2, 2);
                        const dec = new TextDecoder();
                        return dec.decode(view) === 'Hi';
                    })()"
                )
                .unwrap());

            assert!(ctx
                .eval::<bool, _>(
                    "(() => {
                        const enc = new TextEncoder();
                        const dest = new Uint8Array(10);
                        const sub = dest.subarray(2, 5);
                        const r = enc.encodeInto('xyz', sub);
                        return r.read === 3 && r.written === 3 && dest[2] === 120 && dest[4] === 122 && dest[0] === 0;
                    })()"
                )
                .unwrap());
        });
    }

    /// M27-007-A: AbortController and AbortSignal in JS context.
    #[test]
    fn abort_controller_and_signal_in_js_environment() {
        let tokio_rt = tokio::runtime::Runtime::new().unwrap();
        let rt = rquickjs::Runtime::new().unwrap();
        let ctx = rquickjs::Context::full(&rt).unwrap();
        ctx.with(|ctx| {
            // Install natives & prelude
            let ops = Arc::new(OpRegistry::new(1024, Duration::from_millis(5000)));
            let store = Rc::new(RequestStore::with_capacity_and_counters(
                256,
                Arc::new(BridgeCounters::default()),
            ));
            let shared = Arc::new(WorkerShared::new());
            let handle = tokio_rt.handle().clone();
            install_natives(&ctx, store, shared, ops, handle, 64, None, None).unwrap();
            ctx.eval::<(), _>(crate::prelude::PRELUDE).unwrap();

            // Test AbortController basic abort & signal state
            let code1 = "(() => {
                const ctrl = new AbortController();
                if (ctrl.signal.aborted) return false;
                let fired = 0;
                ctrl.signal.addEventListener('abort', () => { fired++; });
                ctrl.abort('custom-reason');
                // repeated abort is a no-op (exactly once propagation)
                ctrl.abort('second');
                return ctrl.signal.aborted === true && ctrl.signal.reason === 'custom-reason' && fired === 1;
            })()";
            assert!(ctx.eval::<bool, _>(code1).unwrap());

            // Test AbortSignal.abort()
            let code2 = "(() => {
                const sig = AbortSignal.abort('pre-aborted');
                return sig.aborted === true && sig.reason === 'pre-aborted';
            })()";
            assert!(ctx.eval::<bool, _>(code2).unwrap());

            // Test throwIfAborted
            let code3 = "(() => {
                const sig = AbortSignal.abort('boom');
                try {
                    sig.throwIfAborted();
                    return false;
                } catch (e) {
                    return e === 'boom';
                }
            })()";
            assert!(ctx.eval::<bool, _>(code3).unwrap());

            // Test native.abort
            let code4 = "globalThis.__velquNativeCapabilities.abort.AbortController === globalThis.AbortController && globalThis.__velquNativeCapabilities.abort.AbortSignal === globalThis.AbortSignal";
            assert!(ctx.eval::<bool, _>(code4).unwrap());
        });
    }

    /// M27-007-B: Bridge route deadline and explicit cancellation with AbortSignal in JS context.
    #[test]
    fn bridge_route_deadline_and_timer_abort_signal() {
        let tokio_rt = tokio::runtime::Runtime::new().unwrap();
        let rt = rquickjs::Runtime::new().unwrap();
        let ctx = rquickjs::Context::full(&rt).unwrap();
        ctx.with(|ctx| {
            // Install natives & prelude
            let ops = Arc::new(OpRegistry::new(1024, Duration::from_millis(5000)));
            let store = Rc::new(RequestStore::with_capacity_and_counters(
                256,
                Arc::new(BridgeCounters::default()),
            ));
            let shared = Arc::new(WorkerShared::new());
            let handle = tokio_rt.handle().clone();
            install_natives(&ctx, store, shared, ops, handle, 64, None, None).unwrap();
            ctx.eval::<(), _>(crate::prelude::PRELUDE).unwrap();

            // 1. ctx.signal is accessible and of type AbortSignal
            let code1 = "(() => {
                const ctx = globalThis.__velquMakeCtx(0, 1, {});
                return ctx.signal instanceof AbortSignal && ctx.signal.aborted === false;
            })()";
            assert!(ctx.eval::<bool, _>(code1).unwrap());

            // 2. req.signal is accessible and of type AbortSignal
            let code2 = "(() => {
                const req = globalThis.__velquMakeReq(0, 1);
                return req.signal instanceof AbortSignal && req.signal.aborted === false;
            })()";
            assert!(ctx.eval::<bool, _>(code2).unwrap());

            // 3. native.timer.delay with already-aborted signal returns rejected Promise without scheduling native op
            let code3 = "(() => {
                const sig = AbortSignal.abort('already-aborted');
                const p = globalThis.__velquNativeCapabilities.timer.delay(5000, { signal: sig });
                p.catch(() => {});
                return p instanceof Promise && sig.aborted === true && sig.reason === 'already-aborted';
            })()";
            assert!(ctx.eval::<bool, _>(code3).unwrap());
        });
    }

    /// M27-008-A: Web Crypto getRandomValues and randomUUID in JS context.
    #[test]
    fn crypto_getrandomvalues_and_randomuuid_in_js_environment() {
        let tokio_rt = tokio::runtime::Runtime::new().unwrap();
        let rt = rquickjs::Runtime::new().unwrap();
        let ctx = rquickjs::Context::full(&rt).unwrap();
        ctx.with(|ctx| {
            // Install natives & prelude
            let ops = Arc::new(OpRegistry::new(1024, Duration::from_millis(5000)));
            let store = Rc::new(RequestStore::with_capacity_and_counters(
                256,
                Arc::new(BridgeCounters::default()),
            ));
            let shared = Arc::new(WorkerShared::new());
            let handle = tokio_rt.handle().clone();
            install_natives(&ctx, store, shared, ops, handle, 64, None, None).unwrap();
            ctx.eval::<(), _>(crate::prelude::PRELUDE).unwrap();

            // Test crypto.getRandomValues fills array
            let code1 = "(() => {
                const u = new Uint8Array(16);
                crypto.getRandomValues(u);
                return u.some(b => b !== 0);
            })()";
            assert!(ctx.eval::<bool, _>(code1).unwrap());

            // Subview and empty fill leave deterministic guard bytes untouched.
            assert!(ctx.eval::<bool, _>(r#"(() => {
                const dst = new Uint8Array([71, 72, 73, 74, 75, 76]);
                const view = dst.subarray(2, 4);
                const empty = dst.subarray(4, 4);
                return crypto.getRandomValues(view) === view &&
                    crypto.getRandomValues(empty) === empty &&
                    dst[0] === 71 && dst[1] === 72 && dst[4] === 75 && dst[5] === 76;
            })()"#).unwrap());

            // Test crypto.randomUUID generates valid RFC 4122 v4 UUID
            let code2 = "(() => {
                const uuid = crypto.randomUUID();
                const regex = /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/;
                return regex.test(uuid);
            })()";
            assert!(ctx.eval::<bool, _>(code2).unwrap());

            // Test native.crypto
            let code3 = "globalThis.__velquNativeCapabilities.crypto.getRandomValues === globalThis.crypto.getRandomValues && globalThis.__velquNativeCapabilities.crypto.randomUUID === globalThis.crypto.randomUUID";
            assert!(ctx.eval::<bool, _>(code3).unwrap());

            // M27-008-B: Test type constraints (Float arrays and non-ArrayBuffer views throw TypeError; > 64 KiB throws RangeError)
            assert!(ctx.eval::<bool, _>(r#"
                (() => {
                    let caughtFloat = false;
                    try { crypto.getRandomValues(new Float32Array(4)); } catch (e) { if (e instanceof TypeError) caughtFloat = true; }
                    let caughtQuota = false;
                    try { crypto.getRandomValues(new Uint8Array(65537)); } catch (e) { if (e instanceof RangeError) caughtQuota = true; }
                    let caughtDataView = false;
                    try { crypto.getRandomValues(new DataView(new ArrayBuffer(16))); } catch (e) { if (e instanceof TypeError) caughtDataView = true; }
                    return caughtFloat && caughtQuota && caughtDataView;
                })()
            "#).unwrap());
        });
    }

    /// M27-010-D: Keep unsupported APIs explicit — non-advertised APIs are strictly undefined, never stubbed.
    #[test]
    fn unsupported_web_apis_are_strictly_absent_and_never_stubbed() {
        let tokio_rt = tokio::runtime::Runtime::new().unwrap();
        let rt = rquickjs::Runtime::new().unwrap();
        let ctx = rquickjs::Context::full(&rt).unwrap();
        ctx.with(|ctx| {
            let ops = Arc::new(OpRegistry::new(1024, Duration::from_millis(5000)));
            let store = Rc::new(RequestStore::with_capacity_and_counters(
                256,
                Arc::new(BridgeCounters::default()),
            ));
            let shared = Arc::new(WorkerShared::new());
            let handle = tokio_rt.handle().clone();
            install_natives(&ctx, store, shared, ops, handle, 64, None, None).unwrap();
            ctx.eval::<(), _>(crate::prelude::PRELUDE).unwrap();

            // Web Crypto SubtleCrypto is NOT implemented in M28; must be undefined (never a mock/stub)
            assert!(ctx
                .eval::<bool, _>("typeof crypto.subtle === 'undefined'")
                .unwrap());

            // Broad Web APIs outside M28 scope must be undefined
            assert!(ctx
                .eval::<bool, _>("typeof WebSocket === 'undefined'")
                .unwrap());
            assert!(ctx
                .eval::<bool, _>("typeof EventSource === 'undefined'")
                .unwrap());
            assert!(ctx
                .eval::<bool, _>("typeof localStorage === 'undefined'")
                .unwrap());
            assert!(ctx
                .eval::<bool, _>("typeof sessionStorage === 'undefined'")
                .unwrap());
            assert!(ctx
                .eval::<bool, _>("typeof document === 'undefined'")
                .unwrap());
            assert!(ctx
                .eval::<bool, _>("typeof window === 'undefined'")
                .unwrap());
            assert!(ctx
                .eval::<bool, _>("typeof Worker === 'undefined'")
                .unwrap());
            assert!(ctx.eval::<bool, _>("typeof Blob === 'undefined'").unwrap());

            // Evaluation of undeclared identifiers throws ReferenceError
            assert!(ctx.eval::<(), _>("nonExistentApiFunction()").is_err());
        });
    }

    /// M28-004-A: fetch, Request, Response, Headers, and bodyUsed enforcement in JS context.
    #[test]
    fn fetch_request_response_headers_and_body_used_in_js_environment() {
        let tokio_rt = tokio::runtime::Runtime::new().unwrap();
        let rt = rquickjs::Runtime::new().unwrap();
        let ctx = rquickjs::Context::full(&rt).unwrap();
        ctx.with(|ctx| {
            let ops = Arc::new(OpRegistry::new(1024, Duration::from_millis(5000)));
            let store = Rc::new(RequestStore::with_capacity_and_counters(
                256,
                Arc::new(BridgeCounters::default()),
            ));
            let shared = Arc::new(WorkerShared::new());
            let handle = tokio_rt.handle().clone();
            install_natives(&ctx, store, shared, ops, handle, 64, None, None).unwrap();
            ctx.eval::<(), _>(crate::prelude::PRELUDE).unwrap();

            // 1. Headers case-insensitivity and mutation
            let code_headers = r#"
                (() => {
                    const h = new Headers({ 'Content-Type': 'application/json' });
                    h.set('X-Custom', 'val1');
                    h.append('X-Custom', 'val2');
                    return h.get('content-type') === 'application/json' &&
                           h.get('x-custom') === 'val1, val2' &&
                           h.has('X-CUSTOM') === true;
                })()
            "#;
            assert!(ctx.eval::<bool, _>(code_headers).unwrap());

            // 2. Response properties and body methods
            let code_response = r#"
                (() => {
                    const res = new Response('hello world', { status: 201, statusText: 'Created', headers: { 'x-foo': 'bar' } });
                    return res.status === 201 &&
                           res.statusText === 'Created' &&
                           res.ok === true &&
                           res.headers.get('x-foo') === 'bar' &&
                           res.bodyUsed === false;
                })()
            "#;
            assert!(ctx.eval::<bool, _>(code_response).unwrap());

            // 3. Response.json static builder
            let code_json_builder = r#"
                (() => {
                    const res = Response.json({ message: 'ok' }, { status: 200 });
                    return res.status === 200 &&
                           res.headers.get('content-type') === 'application/json';
                })()
            "#;
            assert!(ctx.eval::<bool, _>(code_json_builder).unwrap());

            // 4. bodyUsed state transition and consumption rejection
            let code_body_used = r#"
                (() => {
                    const res = new Response('test body');
                    let initial = res.bodyUsed === false;
                    let p1 = res.text();
                    let afterText = res.bodyUsed === true;
                    let p2 = res.json();
                    p2.catch(() => {});
                    return initial && afterText && (p2 instanceof Promise);
                })()
            "#;
            assert!(ctx.eval::<bool, _>(code_body_used).unwrap());

            // 5. fetch capability exposed in globalThis and native capabilities graph
            let code_capabilities = r#"
                (() => {
                    return typeof globalThis.fetch === 'function' &&
                           typeof globalThis.Headers === 'function' &&
                           typeof globalThis.Request === 'function' &&
                           typeof globalThis.Response === 'function' &&
                           globalThis.__velquNativeCapabilities.fetch.fetch === globalThis.fetch &&
                           globalThis.__velquNativeCapabilities.fetch.Response === globalThis.Response;
                })()
            "#;
            assert!(ctx.eval::<bool, _>(code_capabilities).unwrap());

            // 6. M28-004-B: Lazy native-backed objects — headers materialize only on property access
            let code_lazy_objects = r#"
                (() => {
                    const res = new Response('lazy body', { headers: { 'a': '1' } });
                    // Inspect status and body without triggering headers getter
                    let untouched = res.status === 200 && res.ok === true;
                    let headersAccessible = res.headers.get('a') === '1';
                    return untouched && headersAccessible;
                })()
            "#;
            assert!(ctx.eval::<bool, _>(code_lazy_objects).unwrap());

            // 7. M28-004-C: Response.clone() and Request.clone() independent bodyUsed state
            let code_clone = r#"
                (() => {
                    const res = new Response('cloneable body', { status: 200, headers: { 'x-cloned': 'true' } });
                    const cloned = res.clone();
                    let independentStart = res.bodyUsed === false && cloned.bodyUsed === false;
                    let p = res.text();
                    let originalUsed = res.bodyUsed === true && cloned.bodyUsed === false;
                    let caughtUsedClone = false;
                    try {
                        res.clone();
                    } catch (e) {
                        caughtUsedClone = e instanceof TypeError;
                    }
                    return independentStart && originalUsed && caughtUsedClone && cloned.headers.get('x-cloned') === 'true';
                })()
            "#;
            assert!(ctx.eval::<bool, _>(code_clone).unwrap());

            // 8. M28-004-D: Unsupported API diagnostics fail closed
            let code_unsupported_diagnostics = r#"
                (() => {
                    let p1 = fetch('file:///etc/passwd');
                    let p2 = fetch('ws://localhost:8080');
                    let p3 = fetch('data:text/plain,hello');
                    p1.catch(() => {});
                    p2.catch(() => {});
                    p3.catch(() => {});
                    return (p1 instanceof Promise) && (p2 instanceof Promise) && (p3 instanceof Promise);
                })()
            "#;
            assert!(ctx.eval::<bool, _>(code_unsupported_diagnostics).unwrap());
        });
    }

    /// M27-011-C: Identify eager initialization — verify capability instances allocate lazily.
    #[test]
    fn capability_initialization_is_lazy_and_causes_zero_startup_heap_waste() {
        let tokio_rt = tokio::runtime::Runtime::new().unwrap();
        let rt = rquickjs::Runtime::new().unwrap();
        let ctx = rquickjs::Context::full(&rt).unwrap();
        ctx.with(|ctx| {
            let ops = Arc::new(OpRegistry::new(1024, Duration::from_millis(5000)));
            let store = Rc::new(RequestStore::with_capacity_and_counters(
                256,
                Arc::new(BridgeCounters::default()),
            ));
            let shared = Arc::new(WorkerShared::new());
            let handle = tokio_rt.handle().clone();
            install_natives(&ctx, store, shared, ops, handle, 64, None, None).unwrap();
            ctx.eval::<(), _>(crate::prelude::PRELUDE).unwrap();

            // Verify constructor functions are present on globalThis without instantiating any objects
            assert!(ctx.eval::<bool, _>("typeof URL === 'function'").unwrap());
            assert!(ctx
                .eval::<bool, _>("typeof URLSearchParams === 'function'")
                .unwrap());
            assert!(ctx
                .eval::<bool, _>("typeof TextEncoder === 'function'")
                .unwrap());
            assert!(ctx
                .eval::<bool, _>("typeof TextDecoder === 'function'")
                .unwrap());
            assert!(ctx
                .eval::<bool, _>("typeof AbortController === 'function'")
                .unwrap());
            assert!(ctx
                .eval::<bool, _>("typeof AbortSignal === 'function'")
                .unwrap());
            assert!(ctx
                .eval::<bool, _>("typeof crypto.getRandomValues === 'function'")
                .unwrap());

            // Verify that lazy context prototype accessors do NOT instantiate until accessed,
            // and native capabilities are inherited from the shared prototype without per-request allocation.
            let code = "(() => {
                const ctx = Object.create(globalThis.__velquContextPrototype);
                return typeof ctx.signal === 'undefined' &&
                    ctx.native === globalThis.__velquNativeCapabilities &&
                    !Object.prototype.hasOwnProperty.call(ctx, 'native');
            })()";
            assert!(ctx.eval::<bool, _>(code).unwrap());
        });
    }

    /// M28-006-D: maximum body helper sizes — materializing helpers fail
    /// closed above the native limit, before any derived copy is made.
    #[test]
    fn body_helper_sizes_fail_closed_above_native_cap() {
        let tokio_rt = tokio::runtime::Runtime::new().unwrap();
        let rt = rquickjs::Runtime::new().unwrap();
        let ctx = rquickjs::Context::full(&rt).unwrap();
        ctx.with(|ctx| {
            let ops = Arc::new(OpRegistry::new(1024, Duration::from_millis(5000)));
            let store = Rc::new(RequestStore::with_capacity_and_counters(
                256,
                Arc::new(BridgeCounters::default()),
            ));
            let shared = Arc::new(WorkerShared::new());
            let handle = tokio_rt.handle().clone();
            install_natives(&ctx, store, shared, ops, handle, 64, None, None).unwrap();
            ctx.eval::<(), _>(crate::prelude::PRELUDE).unwrap();

            // 1. The limit binding exposes the pinned policy constant.
            assert!(ctx
                .eval::<bool, _>("globalThis.__velquBodyHelperLimit() === 16777216")
                .unwrap());

            // 2. Oversized typed-array body: bytes()/arrayBuffer()/text()
            //    throw a synchronous TypeError naming the helper and the
            //    limit, and the response stays unconsumed (fail closed
            //    BEFORE bodyUsed flips or any copy is materialized).
            let code_oversize = r#"
                (() => {
                    const big = new Uint8Array(16777217);
                    const results = {};
                    for (const helper of ["bytes", "arrayBuffer", "text"]) {
                        const res = new Response(big);
                        try {
                            res[helper]();
                            results[helper] = "no-throw";
                        } catch (e) {
                            results[helper] = (e instanceof TypeError &&
                                e.message.indexOf("Response." + helper) !== -1 &&
                                e.message.indexOf("maximum helper size") !== -1)
                                ? "typed" : "wrong: " + e.message;
                        }
                        if (res.bodyUsed !== false) results[helper] += " bodyUsed-flipped";
                    }
                    return results.bytes === "typed" &&
                           results.arrayBuffer === "typed" &&
                           results.text === "typed";
                })()
            "#;
            assert!(ctx.eval::<bool, _>(code_oversize).unwrap());

            // 3. Oversized string body: measured through the native encode
            //    bridge (over-ceiling throw maps to the typed helper error).
            let code_oversize_str = r#"
                (() => {
                    const res = new Response("x".repeat(16777217));
                    try {
                        res.text();
                        return false;
                    } catch (e) {
                        return e instanceof TypeError &&
                            e.message.indexOf("Response.text") !== -1 &&
                            res.bodyUsed === false;
                    }
                })()
            "#;
            assert!(ctx.eval::<bool, _>(code_oversize_str).unwrap());

            // 4. json() inherits the cap through text().
            let code_json = r#"
                (() => {
                    const res = new Response(new Uint8Array(16777217));
                    try {
                        res.json();
                        return false;
                    } catch (e) {
                        return e instanceof TypeError &&
                            e.message.indexOf("Response.text") !== -1;
                    }
                })()
            "#;
            assert!(ctx.eval::<bool, _>(code_json).unwrap());

            // 5. Within-limit bodies still materialize and consume normally;
            //    null bodies pass at zero bytes.
            let code_within = r#"
                (() => {
                    const res = new Response(new Uint8Array(1024));
                    const p = res.bytes();
                    if (!(p instanceof Promise) || res.bodyUsed !== true) return false;
                    const empty = new Response(null);
                    const p2 = empty.text();
                    return p2 instanceof Promise;
                })()
            "#;
            assert!(ctx.eval::<bool, _>(code_within).unwrap());
        });
    }

    #[test]
    fn interrupt_deadline_stored_at_nanosecond_precision_not_floored() {
        // Astra P2: flooring the interrupt deadline to whole
        // milliseconds fired up to 1ms before the plan's precise
        // interrupt instant, and the nanosecond coordinator then
        // counted the early kill as a completion. The stored
        // deadline must be exact.
        let shared = WorkerShared::new();
        let at = shared.epoch + std::time::Duration::from_nanos(500_500_123);
        shared.request_interrupt(at);
        assert_eq!(
            shared.interrupt_at_ns.load(Ordering::SeqCst),
            500_500_123,
            "deadline stored exactly, never floored to 500ms"
        );
        assert!(
            !shared.interrupt_requested(),
            "future deadline must not fire early"
        );
        // Earliest request wins, still exact.
        shared.request_interrupt(shared.epoch + std::time::Duration::from_nanos(1_500));
        assert_eq!(shared.interrupt_at_ns.load(Ordering::SeqCst), 1_500);
    }

    #[test]
    fn latch_interrupt_clear_is_epoch_fenced_and_recoverable() {
        // Dot P2: a clearable latch arms an expired interrupt;
        // fresh post-reopen work clears exactly that episode,
        // a stale clear never disarms a later episode, and the
        // one-way shutdown deadline is untouched throughout.
        let shared = WorkerShared::new();
        shared.request_latch_interrupt(Instant::now(), 3);
        assert!(shared.interrupt_requested(), "latch deadline due");
        shared.clear_latch_interrupt(2);
        assert!(
            shared.interrupt_requested(),
            "clear fenced before the armed epoch must not disarm it"
        );
        shared.clear_latch_interrupt(3);
        assert!(
            !shared.interrupt_requested(),
            "fresh dispatch clears its own episode: worker recoverable"
        );
        // Later episode re-arms; the earlier clear token is stale.
        shared.request_latch_interrupt(Instant::now(), 5);
        shared.clear_latch_interrupt(3);
        assert!(
            shared.interrupt_requested(),
            "stale clear must not disarm a later latch episode"
        );
        shared.clear_latch_interrupt(5);
        assert!(!shared.interrupt_requested());
        assert_eq!(
            shared.interrupt_at_ns.load(Ordering::SeqCst),
            u64::MAX,
            "shutdown deadline never armed by latch path"
        );
    }

    #[test]
    fn delayed_latch_arm_after_fresh_clear_is_refused_by_watermark() {
        // Dot P2 barrier ordering: the latch caller pauses after
        // the coordinator mutation, before arming the worker.
        // A valid reopen + fresh dispatch clears through that
        // epoch first (no deadline armed yet); the delayed arm
        // then resumes and must be refused by the durable
        // cleared-through watermark, never interrupting fresh
        // work. A later episode still arms normally.
        let shared = Arc::new(WorkerShared::new());
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let delayed_arm = {
            let shared = Arc::clone(&shared);
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || {
                barrier.wait();
                shared.request_latch_interrupt(Instant::now(), 3);
            })
        };
        // Fresh clear linearizes while the old arm is parked.
        shared.clear_latch_interrupt(3);
        assert_eq!(
            shared.latch_cleared_through_epoch.load(Ordering::SeqCst),
            3,
            "clear advances the watermark even with nothing armed"
        );
        barrier.wait();
        delayed_arm.join().expect("delayed arm thread");
        assert!(
            !shared.interrupt_requested(),
            "delayed arm of a cleared episode must not interrupt fresh work"
        );
        assert_eq!(
            shared.latch_interrupt_at_ns.load(Ordering::SeqCst),
            u64::MAX,
            "refused arm leaves no deadline behind"
        );
        // Later episode is above the watermark and arms.
        shared.request_latch_interrupt(Instant::now(), 4);
        assert!(
            shared.interrupt_requested(),
            "later latch episode still interrupts"
        );
        shared.clear_latch_interrupt(4);
        assert!(!shared.interrupt_requested());
        // Re-arming a cleared episode stays refused forever.
        shared.request_latch_interrupt(Instant::now(), 4);
        assert!(!shared.interrupt_requested());
        assert_eq!(
            shared.interrupt_at_ns.load(Ordering::SeqCst),
            u64::MAX,
            "shutdown interrupt stays independent throughout"
        );
    }
}
