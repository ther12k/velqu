//! q-engine-quickjs — quickjs-ng worker behind the q-engine boundary.
//!
//! One OS thread owns exactly one Runtime+Context (ADR-0008). All JS execution
//! happens there; the host side communicates via a channel. Native operations
//! (timer capability) run on tokio and complete back onto the worker loop as
//! messages, carrying no JS values across threads. Late completions for
//! settled/cancelled invocations are dropped (RUN-006, SEC-003).
//!
//! # State ownership (ADR-0036, M3-001-C)
//!
//! JavaScript values NEVER cross workers — and the type system enforces it:
//! [`rquickjs::Value`] holds reference-counted pointers into one runtime's
//! heap, so it is neither [`Send`] nor [`Sync`]. Moving one into another
//! thread is a compile error, demonstrated below. The only things that cross
//! worker boundaries are plain data: bytes, numbers, and channel senders.
//!
//! ```compile_fail
//! // Moving a JS value into another thread must not compile (ADR-0036 §5).
//! use rquickjs::{Context, Runtime};
//!
//! let rt = Runtime::new().unwrap();
//! let ctx = Context::full(&rt).unwrap();
//! let value = ctx.with(|ctx| ctx.eval("({ a: 1 })").unwrap());
//! std::thread::spawn(move || {
//!     // ERROR: `Value` contains `Rc` pointers and cannot be sent.
//!     let _stolen = value;
//! });
//! ```
//!
//! The dispatcher message contract is the positive half of the same rule:
//! only plain-data messages may cross worker boundaries.

mod convert;
pub mod prelude;

/// Diagnostic-only (feature `bench-direct`): construct the worker engine
/// on the CALLING thread and invoke without the host-worker channel.
/// Not compiled in default or production feature sets.
#[cfg(feature = "bench-direct")]
pub mod bench_direct;
mod worker;

use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use q_bridge::{BridgeCounters, CountersSnapshot};
use q_engine::{Engine, EngineStats, InvocationSpec, LoadStats, Outcome};
pub use worker::{artifact_fingerprint, SelfCheckReport};
use worker::{WorkerMsg, WorkerShared};

/// Narrow read-only handle for lock-free readiness checks (M2.2.1-r4.2.1).
/// Exposes only the health queries needed by the HTTP host, keeping mutable
/// scheduler internals encapsulated.
#[derive(Clone)]
pub struct EngineHealth {
    shared: Arc<WorkerShared>,
    bridge: Arc<BridgeCounters>,
    /// Lock-free cancel channel (clone of the engine's worker
    /// sender): cancellation from a Drop guard must never wait on
    /// the engine mutex, which a contended holder could delay past
    /// the bounded-shutdown force deadline. std mpsc send is
    /// non-blocking (unbounded).
    tx: std::sync::mpsc::Sender<WorkerMsg>,
}

impl EngineHealth {
    #[inline]
    pub fn is_quarantined(&self) -> bool {
        self.shared
            .queue_poisoned
            .load(std::sync::atomic::Ordering::Acquire)
    }

    #[inline]
    pub fn is_ready(&self) -> bool {
        !self.is_quarantined()
    }

    /// Fingerprint of the artifact this generation actually
    /// loaded (`None` before load completes). The host
    /// integrity detector compares it against the frozen
    /// artifact fingerprint (spec B5).
    pub fn loaded_fingerprint(&self) -> Option<String> {
        self.shared
            .loaded_fingerprint
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// True once the worker loop has terminated, including
    /// panic unwind (Dot P3). Loop termination is not join
    /// proof: TLS destructors may still be running.
    #[inline]
    pub fn is_exited(&self) -> bool {
        self.shared
            .exited
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// True only after `JoinHandle::join` returned for this
    /// worker's OS thread (Dot P2): retired generations stay
    /// tracked as unreaped until this proof exists.
    #[inline]
    pub fn is_joined(&self) -> bool {
        self.shared
            .joined
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// Bounded shutdown (spec B3): request interruption of
    /// synchronous JS on this worker at/after `at`, regardless of
    /// the running invocation's own deadline. Lock-free (atomic);
    /// the QuickJS interrupt handler observes it without taking any
    /// lock, so it reaches a handler stuck in a synchronous loop
    /// that the worker message queue cannot. One-way for this
    /// worker generation (cleared by worker shutdown cleanup).
    /// Async-pending work is interrupted via `Engine::cancel`.
    pub fn request_interrupt(&self, at: std::time::Instant) {
        self.shared.request_interrupt(at);
    }

    /// Arm the recoverable shared-integrity latch interrupt
    /// (spec B5) for coordinator latch `epoch`: synchronous JS
    /// in-flight at the latch is interrupted at `at`, but —
    /// unlike the one-way shutdown deadline — a valid reopen
    /// lets fresh work clear exactly this episode (Dot P2).
    pub fn request_latch_interrupt(&self, at: std::time::Instant, epoch: u64) {
        self.shared.request_latch_interrupt(at, epoch);
    }

    /// Enqueue the epoch-fenced latch-interrupt clear on the
    /// worker FIFO. The host sends this immediately before a
    /// fresh dispatch on the same channel, so it applies only
    /// after older queued cancels/invokes and only to episodes
    /// at or before `through_epoch`.
    pub fn clear_latch_interrupt(&self, through_epoch: u64) {
        let _ = self
            .tx
            .send(WorkerMsg::ClearLatchInterrupt { through_epoch });
    }

    /// Deliver cancellation for one invocation without taking the
    /// engine mutex (see `tx`): safe on connection-drop / force-
    /// abort cleanup paths where synchronous lock waits would break
    /// the hard shutdown bound. Exactly-once is the caller's
    /// ownership-settlement gate, as with `Engine::cancel`.
    pub fn cancel(&self, invocation_id: u64) {
        let _ = self.tx.send(WorkerMsg::Cancel { id: invocation_id });
    }

    /// M8-002: cumulative worker quarantine/poison events. Lock-free atomic
    /// on the worker-shared block — a metrics scrape must never contend
    /// with the engine mutex.
    #[inline]
    pub fn poison_events(&self) -> u64 {
        self.shared
            .poison_events
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// M8-002: native op lifecycle counters (lock-free atomics).
    #[inline]
    pub fn native_tasks_started(&self) -> u64 {
        self.shared
            .native_tasks_started
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    #[inline]
    pub fn native_tasks_completed(&self) -> u64 {
        self.shared
            .native_tasks_completed
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    #[inline]
    pub fn native_tasks_aborted(&self) -> u64 {
        self.shared
            .native_tasks_aborted
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// M8-002: live request slots (lock-free bridge counter).
    #[inline]
    pub fn live_slots(&self) -> u64 {
        self.bridge
            .live_slots
            .load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// M27-003-A: closed vocabulary of QuickJS intrinsic profiles. The
/// profile is selected at engine construction and can never change at
/// runtime; `Full` (JS_NewContext, every standard builtin) is the
/// default and matches all pre-M27 behavior exactly.
///
/// Profile contents (base objects are always present — rquickjs adds
/// them for every context):
/// - `Full` — JS_NewContext: Date, Eval, RegExp(+compiler), JSON,
///   Proxy, Map/Set, TypedArrays, Promise, Performance, WeakRef.
/// - `Web` — the Web-runtime reductions: everything except Date and
///   Performance (measured candidate; selected only if meaningful).
/// - `Minimal` — Eval + JSON + Promise + TypedArrays only: what the
///   Velqu host bridge itself needs (request/response JSON, bytes,
///   async ops). Apps touching Date/RegExp/Proxy/Map/Set see
///   undefined and fail loudly — that visibility is the point of
///   the later measurement packets (M27-011).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ContextProfile {
    #[default]
    Full,
    Web,
    Minimal,
}

impl ContextProfile {
    /// Closed-vocabulary parser. Fail-closed: no guessing, no aliasing.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "full" => Some(ContextProfile::Full),
            "web" => Some(ContextProfile::Web),
            "minimal" => Some(ContextProfile::Minimal),
            _ => None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            ContextProfile::Full => "full",
            ContextProfile::Web => "web",
            ContextProfile::Minimal => "minimal",
        }
    }
}

/// M4A-009-C: host-provided outbound HTTP dialer. The engine itself links no
/// HTTP client — the runtime injects a pool-backed, policy-gated
/// implementation. The bridge native (`__velquFetchStart`) is installed ONLY
/// when a dialer is present; without one, handler `fetch()` rejects and
/// there is no mock fallback (fail closed).
pub trait FetchDialer: Send + Sync {
    /// Dial one HTTP request. Returns the wire JSON object
    /// `{"status":u16,"statusText":String,"headers":{String:String},"body":String,"url":String}`
    /// (body is text: the reference bridge surfaces textual payloads) or an
    /// `Err(message)` for policy, DNS, connect, timeout, or cap failures.
    fn dial(
        &self,
        method: String,
        url: String,
        headers_json: String,
        body_json: Option<String>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<String, String>> + Send>>;
}

/// Debug/Clone-able wrapper so `QuickJsConfig` keeps its derives.
pub struct FetchDialerHandle(pub Arc<dyn FetchDialer>);

impl std::fmt::Debug for FetchDialerHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FetchDialer(...)")
    }
}

impl Clone for FetchDialerHandle {
    fn clone(&self) -> Self {
        FetchDialerHandle(Arc::clone(&self.0))
    }
}

/// Engine configuration (limits are robustness controls, not a sandbox).
#[derive(Debug, Clone)]
pub struct QuickJsConfig {
    pub heap_limit_bytes: usize,
    pub stack_limit_bytes: usize,
    pub pending_op_cap: usize,
    /// Watchdog for promise-continuation jobs when no invocation is pending
    /// (drain-time interrupt arming). Resource robustness control, not a sandbox.
    pub job_deadline_ms: u64,
    /// Per-drain microtask job cap (M2.2.1-r4.1). A live invocation whose
    /// queued microtasks exceed this count without quiescing quarantines the
    /// runtime through the unified terminal path.
    pub max_invocation_jobs: usize,
    /// Maximum number of live request slots owned by this worker. Runtime
    /// admission supplies the HTTP queue bound so the slab cannot outgrow it.
    pub request_slot_capacity: usize,
    /// M26-004-D: the pack's compiled module bytecode already contains the
    /// prelude and handler manifest, so startup performs zero prelude
    /// source evaluation — handles are collected after module eval.
    pub embedded_prelude: bool,
    /// M27-003-A: intrinsic set for the worker's QuickJS context.
    /// Default `Full` preserves all prior behavior byte-for-byte.
    pub profile: ContextProfile,
    /// M4A-007-A: maximum deferred callbacks retained per worker. Deferred
    /// work is best-effort and bounded; it is not a durable job queue.
    pub defer_queue_capacity: usize,
    /// M4A-007-A: deadline for one deferred callback during shutdown/drain.
    pub defer_deadline_ms: u64,
    /// M4A-009-C: outbound fetch dialer; `None` leaves `fetch()` unwired
    /// (rejects — never a mock).
    pub fetch_dialer: Option<FetchDialerHandle>,
    /// BETA-004-D: `runtime:postgres` query dialer; `None` leaves
    /// `native.postgres.sql` unwired (rejects — never a mock, never a
    /// silent JS reimplementation).
    pub postgres_handle: Option<q_capability_postgres::PostgresQueryHandle>,
}

impl Default for QuickJsConfig {
    fn default() -> Self {
        QuickJsConfig {
            heap_limit_bytes: 32 << 20,
            stack_limit_bytes: 512 << 10,
            pending_op_cap: 1024,
            job_deadline_ms: 5_000,
            max_invocation_jobs: 100_000,
            request_slot_capacity: 256,
            embedded_prelude: false,
            profile: ContextProfile::Full,
            defer_queue_capacity: 64,
            defer_deadline_ms: 100,
            fetch_dialer: None,
            postgres_handle: None,
        }
    }
}

/// Maps a generated bundle location to its original source position.
/// Supplied by the runtime from the pack's embedded source map.
pub trait SourceMapper: Send + Sync {
    fn map(&self, line: u32, col: u32) -> Option<q_engine::OriginalLocation>;
}

pub struct IdentityMapper;
impl SourceMapper for IdentityMapper {
    fn map(&self, _line: u32, _col: u32) -> Option<q_engine::OriginalLocation> {
        None
    }
}

pub struct QuickJsEngine {
    tx: std::sync::mpsc::Sender<WorkerMsg>,
    shared: Arc<WorkerShared>,
    handle: Option<JoinHandle<()>>,
    last_error: Arc<Mutex<Option<String>>>,
    bridge_counters: Arc<BridgeCounters>,
    /// M3-004-B: owner-thread label for diagnostics (e.g. "svc-0").
    worker_label: Option<String>,
    /// Set when a bounded teardown detached a still-running worker:
    /// later bounded calls keep reporting incomplete, never success.
    teardown_detached: bool,
}

impl QuickJsEngine {
    /// Spawn a worker thread with an explicit thread name. `tokio_handle` drives native ops.
    /// Panics on thread-spawn failure (startup path); the
    /// replacement driver uses `try_spawn_named` so a transient
    /// spawn error resolves its ticket instead of killing fleet
    /// recovery (Dot P2).
    pub fn spawn_named(
        thread_name: String,
        config: QuickJsConfig,
        tokio_handle: tokio::runtime::Handle,
        mapper: Arc<dyn SourceMapper>,
    ) -> QuickJsEngine {
        Self::try_spawn_named(thread_name, config, tokio_handle, mapper)
            .expect("spawn quickjs worker thread")
    }

    /// Fallible `spawn_named` (Dot P2).
    pub fn try_spawn_named(
        thread_name: String,
        config: QuickJsConfig,
        tokio_handle: tokio::runtime::Handle,
        mapper: Arc<dyn SourceMapper>,
    ) -> std::io::Result<QuickJsEngine> {
        Self::try_spawn_named_inner(thread_name, config, tokio_handle, mapper, None)
    }

    fn try_spawn_named_inner(
        thread_name: String,
        config: QuickJsConfig,
        tokio_handle: tokio::runtime::Handle,
        mapper: Arc<dyn SourceMapper>,
        stack_size: Option<usize>,
    ) -> std::io::Result<QuickJsEngine> {
        let (tx, rx) = std::sync::mpsc::channel::<WorkerMsg>();
        let worker_tx = tx.clone();
        let shared = Arc::new(WorkerShared::new());
        let last_error = Arc::new(Mutex::new(None));
        let bridge_counters = Arc::new(BridgeCounters::default());
        #[cfg(feature = "bench-instrumentation")]
        q_bridge::stage_timing::start_dumper("qengine");
        let mut builder = std::thread::Builder::new().name(thread_name.clone());
        if let Some(stack_size) = stack_size {
            builder = builder.stack_size(stack_size);
        }
        let handle = builder.spawn({
            let tx = worker_tx;
            let shared = Arc::clone(&shared);
            let last_error = Arc::clone(&last_error);
            let bridge_counters = Arc::clone(&bridge_counters);
            move || {
                // Unwind-safe termination proof (Dot P3): the
                // guard stores `exited` on EVERY exit path,
                // including a panic unwinding initialization
                // or the run loop. `joined` is separate and
                // only the joiner sets it, after join returns.
                struct ExitedGuard(Arc<worker::WorkerShared>);
                impl Drop for ExitedGuard {
                    fn drop(&mut self) {
                        self.0
                            .exited
                            .store(true, std::sync::atomic::Ordering::Release);
                    }
                }
                let _exited_guard = ExitedGuard(Arc::clone(&shared));
                let inner = worker::WorkerInner::new(
                    config,
                    bridge_counters,
                    tokio_handle,
                    mapper,
                    shared.clone(),
                    last_error.clone(),
                );
                match inner {
                    Ok(w) => w.run(rx, tx),
                    Err(e) => {
                        *last_error.lock().unwrap() = Some(format!("engine init failed: {e}"));
                        // drain until shutdown so senders do not block
                        for msg in rx.iter() {
                            if let WorkerMsg::Shutdown = msg {
                                break;
                            }
                        }
                    }
                }
            }
        })?;
        Ok(QuickJsEngine {
            tx,
            shared,
            handle: Some(handle),
            last_error,
            bridge_counters,
            worker_label: Some(thread_name),
            teardown_detached: false,
        })
    }

    /// Spawn the single worker thread. `tokio_handle` drives native ops.
    pub fn spawn(
        config: QuickJsConfig,
        tokio_handle: tokio::runtime::Handle,
        mapper: Arc<dyn SourceMapper>,
    ) -> QuickJsEngine {
        Self::spawn_named("velqu-quickjs".into(), config, tokio_handle, mapper)
    }

    /// Snapshot of worker-local request bridge counters. Only atomics cross
    /// the engine handle; request metadata and slab state remain worker-owned.
    pub fn bridge_snapshot(&self) -> CountersSnapshot {
        self.bridge_counters.snapshot()
    }

    /// M3-004-B: spawn N fully independent runtimes — each with its own
    /// thread, context, heap, and module state (ADR-0036 §1/§2). The
    /// `worker_name` labels the owner thread for diagnostics. No state is
    /// shared between the spawned engines beyond the caller's own handles.
    pub fn spawn_independent(
        count: usize,
        config: QuickJsConfig,
        tokio_handle: tokio::runtime::Handle,
        mapper: Arc<dyn SourceMapper>,
        worker_name: &str,
    ) -> Vec<QuickJsEngine> {
        (0..count)
            .map(|i| {
                let name = if count == 1 {
                    worker_name.to_string()
                } else {
                    format!("{worker_name}-{i}")
                };
                Self::spawn_named(
                    name,
                    config.clone(),
                    tokio_handle.clone(),
                    Arc::clone(&mapper),
                )
            })
            .collect()
    }

    /// M3-004-B: this engine's worker label (owner-thread diagnostics).
    pub fn worker_label(&self) -> Option<&str> {
        self.worker_label.as_deref()
    }

    /// Test/benchmark admission helper. Production request admission moves the
    /// metadata in `InvocationSpec`; this method exists only for suites that
    /// need to arrange a handle before constructing a legacy fixture spec.
    /// The returned typed handle is minted by the worker's own slab.
    #[doc(hidden)]
    pub fn insert_request(
        &self,
        meta: q_engine::RequestMeta,
    ) -> Result<q_bridge::RequestHandle, String> {
        let (tx, rx) = std::sync::mpsc::channel();
        self.tx
            .send(WorkerMsg::InsertRequest { meta, reply: tx })
            .map_err(|_| "engine worker gone".to_string())?;
        rx.recv().map_err(|_| "engine worker died".to_string())?
    }

    #[doc(hidden)]
    pub fn settle_request(&self, handle: q_bridge::RequestHandle) {
        let _ = self.tx.send(WorkerMsg::SettleRequest { handle });
    }

    /// Phase 4 replacement self-check (spec P1.3, Dot P2):
    /// the worker reports artifact identity of what it
    /// actually loaded (vs `expected_fingerprint`), a trivial
    /// handler exercised through the real registration table,
    /// and pending/poison accounting at zero. Bounded so a
    /// stuck fresh worker fails the check instead of hanging
    /// recovery; on timeout the interrupt is requested so the
    /// caller can reap or detach-account the worker.
    pub fn self_check(&self, expected_fingerprint: &str) -> SelfCheckReport {
        let failed = SelfCheckReport {
            artifact_identity_verified: false,
            trivial_handler_ok: false,
            accounting_zero: false,
        };
        let (tx, rx) = std::sync::mpsc::channel();
        if self
            .tx
            .send(WorkerMsg::SelfCheck {
                expected_fingerprint: expected_fingerprint.to_string(),
                reply: tx,
            })
            .is_err()
        {
            return failed;
        }
        match rx.recv_timeout(std::time::Duration::from_secs(5)) {
            Ok(report) => report,
            Err(_) => {
                self.health().request_interrupt(std::time::Instant::now());
                failed
            }
        }
    }

    /// Bounded bundle load for replacement builds (Dot P2):
    /// the trait `load` waits unbounded, so one hung loader
    /// held the single recovery thread and its reservation,
    /// stalling every subsequent slot. This variant fails at
    /// `timeout`, requests interruption of synchronous JS so
    /// the worker can be reaped, and leaves teardown/accounting
    /// to the caller (detached charge if unreaped).
    pub fn load_bounded(
        &mut self,
        bundle: &str,
        bytecode: Option<&[u8]>,
        plan: q_engine::EngineLoadPlan,
        timeout: std::time::Duration,
    ) -> Result<LoadStats, String> {
        let (reply_tx, reply_rx) = std::sync::mpsc::channel();
        self.tx
            .send(WorkerMsg::Load {
                bundle: bundle.to_string(),
                bytecode: bytecode.map(Vec::from),
                plan,
                reply: reply_tx,
            })
            .map_err(|_| "engine worker gone".to_string())?;
        match reply_rx.recv_timeout(timeout) {
            Ok(result) => result,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                self.health().request_interrupt(std::time::Instant::now());
                Err(format!(
                    "replacement load exceeded {}ms bound",
                    timeout.as_millis()
                ))
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                Err("engine worker died during load".to_string())
            }
        }
    }

    /// M2.2.1-r4.2.1: narrow lock-free health handle for per-request readiness check
    pub fn health(&self) -> EngineHealth {
        EngineHealth {
            shared: Arc::clone(&self.shared),
            bridge: Arc::clone(&self.bridge_counters),
            tx: self.tx.clone(),
        }
    }

    /// Test-support helper to query the current number of entries in `__velquSettled`
    #[doc(hidden)]
    pub fn settlement_table_len(&self) -> usize {
        let (tx, rx) = std::sync::mpsc::channel();
        if self
            .tx
            .send(WorkerMsg::QuerySettlementTableSize { reply: tx })
            .is_ok()
        {
            rx.recv().unwrap_or(0)
        } else {
            0
        }
    }
}

impl Engine for QuickJsEngine {
    fn load(
        &mut self,
        bundle: &str,
        bytecode: Option<&[u8]>,
        plan: q_engine::EngineLoadPlan,
    ) -> Result<LoadStats, String> {
        let (reply_tx, reply_rx) = std::sync::mpsc::channel();
        self.tx
            .send(WorkerMsg::Load {
                bundle: bundle.to_string(),
                bytecode: bytecode.map(Vec::from),
                plan,
                reply: reply_tx,
            })
            .map_err(|_| "engine worker gone".to_string())?;
        reply_rx
            .recv()
            .map_err(|_| "engine worker died during load".to_string())?
    }

    fn invoke(&mut self, spec: InvocationSpec, reply: tokio::sync::oneshot::Sender<Outcome>) {
        if self
            .tx
            .send(WorkerMsg::Invoke(Box::new(worker::InvokeJob {
                spec,
                reply: Some(reply),
            })))
            .is_err()
        {
            // worker gone: nothing sensible to reply; record and move on
            *self.last_error.lock().unwrap() = Some("engine worker gone during invoke".into());
        }
    }

    fn cancel(&mut self, invocation_id: u64) {
        let _ = self.tx.send(WorkerMsg::Cancel { id: invocation_id });
    }

    fn last_error(&self) -> Option<String> {
        self.last_error.lock().unwrap().clone()
    }

    fn stats(&self) -> EngineStats {
        self.shared.stats()
    }

    fn shutdown(&mut self) {
        let _ = self.tx.send(WorkerMsg::Shutdown);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
            // Join proof (Dot P1): the blocking path reaps the
            // OS thread itself, so it must publish `joined`
            // exactly like the bounded joiner — retired/discarded
            // accounting keys reaping on this flag, and a worker
            // shut down here would otherwise count unreaped
            // forever. A panicked worker is still reaped by
            // `join`, so publish regardless of its result.
            self.shared
                .joined
                .store(true, std::sync::atomic::Ordering::Release);
        }
    }

    fn shutdown_bounded(&mut self, deadline: std::time::Instant) -> bool {
        let _ = self.tx.send(WorkerMsg::Shutdown);
        let Some(handle) = self.handle.take() else {
            // Already joined, or already detached by an earlier
            // bounded attempt — a detach stays incomplete forever;
            // it never upgrades to success on a later call.
            return !self.teardown_detached;
        };
        // The join itself runs on a SEPARATE thread: `is_finished()`
        // can report true while thread-local destructors still run,
        // and a `join()` on this caller could then block past the
        // teardown deadline if a destructor is held. The caller
        // only waits on a channel until `deadline`; on expiry the
        // joiner (and worker) detach and teardown reports
        // incomplete — `Drop` cannot re-join (handle is gone), so
        // process teardown stays bounded and physical accounting
        // must not be released early.
        if join_bounded(handle, deadline, Some(Arc::clone(&self.shared))) {
            true
        } else {
            self.teardown_detached = true;
            false
        }
    }
}

/// Join `handle` on a dedicated joiner thread, waiting on the
/// caller only until `deadline`. Returns `true` iff the join
/// provably completed by the deadline: the joiner carries the
/// completion timestamp taken immediately after `join()` returns,
/// and a timestamp after `deadline` fails closed — including the
/// already-expired-deadline case, where a ready channel alone
/// proves nothing about when the join finished. On expiry (or
/// joiner spawn failure) the worker detaches and `false` is
/// returned at/before the deadline — the caller never blocks in
/// `join()` itself, so a held thread-local destructor cannot
/// stretch teardown.
fn join_bounded(
    handle: JoinHandle<()>,
    deadline: std::time::Instant,
    shared: Option<Arc<worker::WorkerShared>>,
) -> bool {
    let (tx, rx) = std::sync::mpsc::channel::<std::time::Instant>();
    let spawned = std::thread::Builder::new()
        .name("velqu-engine-joiner".into())
        .spawn(move || {
            let _ = handle.join();
            // Join proof (Dot P2): set only now, after the OS
            // thread (incl. TLS destructors) is fully reaped —
            // even if that lands after the caller's deadline,
            // a later final snapshot may then count it reaped.
            if let Some(shared) = shared {
                shared
                    .joined
                    .store(true, std::sync::atomic::Ordering::Release);
            }
            let _ = tx.send(std::time::Instant::now());
        });
    if spawned.is_err() {
        // Fail closed: without a joiner we cannot prove exit by
        // the deadline. The failed spawn drops the closure and
        // its handle, detaching the worker; report incomplete.
        return false;
    }
    let completed_at =
        match rx.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now())) {
            Ok(at) => at,
            Err(_) => return false,
        };
    completed_at <= deadline
}

impl Drop for QuickJsEngine {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// M3-001-C: type-level enforcement of the ADR-0036 sharing rules. The
/// negative half (JS values are not Send/Sync) is pinned by the crate-level
/// `compile_fail` doc test; this module pins the positive half — the only
/// types allowed to cross worker boundaries are plain data.
#[cfg(test)]
mod state_ownership_tests {
    use super::*;

    #[test]
    fn worker_messages_are_plain_data_send_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        // Every worker-boundary message is plain data: bytes, numbers,
        // senders. No JS value can hide inside a type that passes this.
        assert_send_sync::<WorkerMsg>();
    }

    #[test]
    fn engine_boundary_types_are_send_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<q_engine::InvocationSpec>();
        assert_send_sync::<q_engine::Outcome>();
        assert_send_sync::<EngineHealth>();
        // The concrete engine is the Send front door: it talks to the
        // owner thread through channels, never through runtime pointers.
        // (WorkerMsg must be Send for it to be Send at all.)
        assert_send_sync::<QuickJsEngine>();
    }

    #[test]
    fn try_spawn_named_reports_spawn_failure_instead_of_panicking() {
        // Dot P2: an impossible stack size forces the OS spawn
        // error the replacement driver must survive by resolving
        // its ticket, not by panicking the recovery thread.
        let rt = tokio::runtime::Runtime::new().unwrap();
        let result = QuickJsEngine::try_spawn_named_inner(
            "velqu-qjs-spawn-fail".into(),
            QuickJsConfig::default(),
            rt.handle().clone(),
            Arc::new(IdentityMapper),
            Some(usize::MAX),
        );
        assert!(result.is_err(), "spawn failure is a typed Err");
    }

    #[test]
    fn worker_exited_flag_set_after_shutdown() {
        // Dot P3: retired handles prune on is_exited; the flag
        // must actually become true when the worker loop exits.
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut engine = QuickJsEngine::try_spawn_named(
            "velqu-qjs-exited".into(),
            QuickJsConfig::default(),
            rt.handle().clone(),
            Arc::new(IdentityMapper),
        )
        .unwrap();
        let health = engine.health();
        assert!(!health.is_exited());
        assert!(
            engine.shutdown_bounded(std::time::Instant::now() + std::time::Duration::from_secs(5))
        );
        assert!(health.is_exited(), "exited flag set on worker exit");
    }

    #[test]
    fn join_bounded_returns_at_deadline_for_held_thread() {
        // Simulates a worker whose exit is held (e.g. a blocked
        // thread-local destructor after the closure returned):
        // the caller must return false at the deadline, never
        // block inside join() itself.
        let handle = std::thread::spawn(|| {
            std::thread::sleep(std::time::Duration::from_secs(5));
        });
        let started = std::time::Instant::now();
        let joined = join_bounded(
            handle,
            started + std::time::Duration::from_millis(300),
            None,
        );
        assert!(!joined, "held thread is not joined by the deadline");
        assert!(
            started.elapsed() >= std::time::Duration::from_millis(290)
                && started.elapsed() < std::time::Duration::from_secs(2),
            "caller returns at the deadline: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn join_bounded_reports_true_for_exited_thread() {
        let handle = std::thread::spawn(|| {});
        assert!(join_bounded(
            handle,
            std::time::Instant::now() + std::time::Duration::from_secs(5),
            None
        ));
    }

    #[test]
    fn join_bounded_expired_deadline_fails_closed() {
        // Already-expired deadline: even a thread that exits
        // immediately cannot prove its join completed BY the
        // deadline (completion timestamp is after it), so the
        // result is incomplete — never upgraded by a ready
        // channel. A held thread likewise returns false at once.
        let past = std::time::Instant::now() - std::time::Duration::from_secs(1);
        let exited = std::thread::spawn(|| {});
        assert!(
            !join_bounded(exited, past, None),
            "expired deadline fails closed for an exited thread"
        );
        let started = std::time::Instant::now();
        let held = std::thread::spawn(|| {
            std::thread::sleep(std::time::Duration::from_secs(5));
        });
        assert!(!join_bounded(held, past, None));
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "expired deadline returns immediately: {:?}",
            started.elapsed()
        );
    }
}
