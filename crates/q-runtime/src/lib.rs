//! velqu-runtime library surface — shared startup pipeline for both
//! deployment modes (M26-009):
//!
//! - **shared**: `velqu-runtime --pack app.qpack` (small app updates)
//! - **standalone** (`velqu-standalone`, feature `standalone`): one
//!   executable with the verified pack embedded at compile time.
//!
//! Both modes run the IDENTICAL load-verify-serve pipeline below; they
//! differ only in where the pack bytes come from.

/// M4A-009-C: policy-gated outbound fetch dialer bridging the engine to the
/// shared outbound pool.
pub mod config;
pub mod fetch_bridge;
pub mod fetch_stack;
pub mod metrics_export;
pub mod problems;
pub mod serve;
pub mod service_profile;
pub use service_profile::{
    aggregate_readiness, startup_batches, startup_parallelism, AdaptiveWorkers, FleetReadiness,
    Readiness, ScaleThresholds, ScaleTick, ServiceProfile, WorkerBounds, MAX_STARTUP_PARALLELISM,
    MAX_WORKERS, MIN_WORKERS, WORKER_INIT_DEADLINE_MS,
};
pub mod source_map;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use q_engine::Engine as _;
use q_engine_quickjs::{QuickJsConfig, QuickJsEngine};
use q_http::{HttpHost, Limits};
use q_pack::QPack;

/// Where the application pack comes from. Mode dispatch is explicit:
/// no hidden fallback between sources (ADR-0024 policy).
pub enum PackSource {
    /// Shared mode: read + verify from disk.
    Path(PathBuf),
    /// Standalone mode: pack embedded in the executable at compile time
    /// (already the exact artifact; still fully re-verified at startup).
    Embedded(&'static [u8]),
}

/// Runtime configuration shared by both binaries (CLI flags map 1:1).
/// Fields that are `None` were not given on the CLI and resolve through
/// the BETA-007-A configuration layers: environment, then the versioned
/// config file, then built-in defaults (`config::resolve`).
#[derive(Debug, Clone)]
pub struct RunConfig {
    pub port: Option<u16>,
    pub host: Option<String>,
    pub config: Option<PathBuf>,
    pub log: Option<String>,
    pub log_sample: Option<u64>,
    /// M8-002: native /metrics exposition posture (on | off).
    pub metrics: Option<String>,
    /// #1424: outbound fetch egress trust (`deny` or `test-loopback`).
    pub fetch_egress: Option<String>,
    /// BETA-008-A: deployment boundary (`reverse-proxy` or explicit `direct`).
    pub proxy_mode: Option<String>,
    /// M26-002-C: explicit source-rebuild recovery path.
    pub no_bytecode: bool,
    /// M27-003-D: explicit context-profile override for compatibility
    /// testing. `None` keeps the engine default (full) — the full
    /// profile is always available and is the default; a value here
    /// forces that exact profile. Unknown names fail closed at
    /// startup (before serving), never fall back silently.
    pub context_profile: Option<String>,
    /// M3-003-A/D: worker startup posture — `serverless` (default, one
    /// worker, ready immediately) or `service:N` (N workers, ready when
    /// all N are initialized). Unknown names fail closed at startup.
    pub service_profile: Option<String>,
}

/// M26-009-C: print the runtime's exact fingerprint; when a pack is
/// available, run the FULL verification (every fingerprint dimension,
/// integrity, bytecode target) WITHOUT serving, and print the verdict.
/// Exit 0 = compatible/verified; exit 2 = rejected. Identical behavior
/// for both deployment modes (the pack source differs, nothing else).
pub fn print_fingerprint(source: &PackSource) -> i32 {
    let fp = q_pack::RuntimeFingerprint::current();
    let mut out = serde_json::json!({
        "event": "runtime.fingerprint",
        "runtime": fp,
    });
    // Read the pack bytes ONCE per mode (shared: from disk; standalone:
    // the embedded artifact) so the printed binding hash is exactly the
    // hash of the bytes that were verified — no TOCTOU between verify
    // and hash.
    let (bytes, sidecar_for): (Vec<u8>, &str) = match source {
        PackSource::Path(path) => (
            std::fs::read(path).unwrap_or_else(|e| {
                eprintln!(
                    "{}",
                    serde_json::json!({"level":"error","event":"fingerprint.read","error":e.to_string()})
                );
                std::process::exit(2);
            }),
            "<pack>.sources.json",
        ),
        PackSource::Embedded(bytes) => (bytes.to_vec(), "<executable>.sources.json"),
    };
    match QPack::verify_from_slice(&bytes, q_pack::BytecodePolicy::Enforce) {
        Ok(pack) => {
            out["pack"] = serde_json::json!({
                "appId": pack.app_id,
                "engine": pack.engine,
                "verdict": "compatible",
                // M26-009-D: binding key for this mode's debug sidecar
                "packSha256": q_pack::sources_sidecar::SourcesSidecar::pack_sha256_of(&bytes),
                "sidecar": sidecar_for,
            });
            println!("{out}");
            0
        }
        Err(e) => {
            out["verdict"] = serde_json::json!("rejected");
            out["error"] = serde_json::json!(e.to_string());
            eprintln!("{out}");
            2
        }
    }
}

/// Operator-facing process exit contract (spec B3):
///
/// - `0` — graceful shutdown complete: logical settlement
///   (`logical_pending == 0`), engine worker exit, AND connection
///   cleanup all finished. Code `0` attests the shutdown facts
///   only; it does NOT guarantee the `shutdown.complete` report
///   reached stdout — reporting is best-effort within
///   [`SHUTDOWN_REPORT_GRACE`] (see [`emit_shutdown_report`]), so
///   with a blocked stdout the report may be truncated or absent
///   while the exit code still truthfully reports a complete
///   shutdown.
/// - `2` — startup rejected before serving (pack/config/profile).
/// - `3` — bundle load failed at startup.
/// - `4` ([`EXIT_SHUTDOWN_INCOMPLETE`]) — shutdown was bounded but
///   INCOMPLETE: logical settlement, an engine worker exit, and/or
///   connection cleanup did not finish by its deadline. The
///   process exits forcibly instead of unwinding into unbounded
///   joins (engine Drop, Tokio runtime drop waiting on a blocked
///   connection-cleanup worker). A supervisor must not read `4` as
///   graceful success.
pub const EXIT_SHUTDOWN_INCOMPLETE: i32 = 4;

/// Shutdown completeness across the separate facts of spec B3.
/// Every fact is part of the exit-0 predicate directly — none is
/// inferred from another, and an inconsistent snapshot (e.g.
/// cleanup claimed complete with unfinished tasks) fails closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShutdownOutcome {
    /// Invocations not yet terminally settled logically. Exit `0`
    /// requires this to be exactly zero; a nonzero value is
    /// incomplete shutdown even if every engine exited and every
    /// connection task was joined.
    pub logical_pending: u64,
    /// Every engine worker thread actually exited by the teardown
    /// deadline (not merely logically settled).
    pub engine_complete: bool,
    /// Every aborted connection task was joined — its cleanup drops
    /// ran to completion — before the HTTP reap cap.
    pub connection_cleanup_complete: bool,
    /// Connection tasks still unjoined at the reap cap (snapshot).
    pub connection_cleanup_unfinished: usize,
    /// Connection tasks whose cleanup failed abnormally (panicked)
    /// instead of completing; surfaced separately from unfinished.
    pub connection_cleanup_failed: usize,
    /// Replacement builds still physically unresolved at the
    /// report boundary (Dot P2): a drain-abandoned build whose
    /// teardown was never proven joined/detached keeps shutdown
    /// incomplete, never silently dropped from accounting.
    pub replacement_builds_unresolved: u64,
    /// Replacement builds resolved detached (worker never
    /// reaped, no join proof) at the same final snapshot
    /// (Dot P2): detaching before the report must not turn
    /// an unreaped build into graceful exit 0.
    pub detached_replacement_builds: u64,
    /// Retired predecessor generations without join proof at
    /// the final snapshot (Dot P2): current-engine teardown
    /// does not cover a detached retiree.
    pub retired_workers_unreaped: u64,
}

impl ShutdownOutcome {
    pub fn complete(&self) -> bool {
        self.logical_pending == 0
            && self.engine_complete
            && self.connection_cleanup_complete
            && self.connection_cleanup_unfinished == 0
            && self.connection_cleanup_failed == 0
            && self.replacement_builds_unresolved == 0
            && self.detached_replacement_builds == 0
            && self.retired_workers_unreaped == 0
    }

    /// Exit code per the contract above: `0` only when complete.
    pub fn exit_code(&self) -> i32 {
        if self.complete() {
            0
        } else {
            EXIT_SHUTDOWN_INCOMPLETE
        }
    }
}

/// Build the exit outcome from the ONE final replacement-
/// teardown snapshot (Dot P2/P3): the same snapshot value
/// feeds `replacement_builds_report`, so count, report, and
/// exit code cannot diverge between separate reads.
pub struct ShutdownFinalFacts {
    pub logical_pending: u64,
    pub engine_complete: bool,
    pub connection_cleanup_complete: bool,
    pub connection_cleanup_unfinished: usize,
    pub connection_cleanup_failed: usize,
    pub replacement_teardown: q_capabilities::ReplacementTeardownSnapshot,
    pub retired_workers_unreaped: u64,
}

pub fn shutdown_outcome_from_final_snapshot(facts: ShutdownFinalFacts) -> ShutdownOutcome {
    ShutdownOutcome {
        logical_pending: facts.logical_pending,
        engine_complete: facts.engine_complete,
        connection_cleanup_complete: facts.connection_cleanup_complete,
        connection_cleanup_unfinished: facts.connection_cleanup_unfinished,
        connection_cleanup_failed: facts.connection_cleanup_failed,
        replacement_builds_unresolved: facts.replacement_teardown.unresolved_builds,
        detached_replacement_builds: facts.replacement_teardown.detached_builds,
        retired_workers_unreaped: facts.retired_workers_unreaped,
    }
}

/// `shutdown.complete` replacement-builds fragment from the
/// same final snapshot that built the exit outcome (Dot P3).
pub fn replacement_builds_report(
    replacement_teardown: q_capabilities::ReplacementTeardownSnapshot,
    retired_workers_unreaped: u64,
) -> serde_json::Value {
    serde_json::json!({
        "unresolved": replacement_teardown.unresolved_builds,
        "detachedBuilds": replacement_teardown.detached_builds,
        "detachedFootprintUnits": replacement_teardown.detached_footprint_units,
        "retiredWorkersUnreaped": retired_workers_unreaped,
    })
}

/// Independent deadline for the `shutdown.complete` report to
/// reach stdout, for BOTH complete and incomplete outcomes.
/// Bounded shutdown must not depend on a supervisor reading
/// stdout: a full pipe (or a supervisor that stopped reading)
/// would otherwise block the report write before the process can
/// exit — on the complete path just as much as the forced path.
pub const SHUTDOWN_REPORT_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

/// Arm the single forced-exit watchdog: one timer from one
/// absolute `deadline`, exiting with the outcome's code
/// independent of stdout. Returns `false` if the watchdog could
/// not be spawned — callers then exit immediately without
/// attempting blocking output (fail closed, still bounded).
pub fn arm_forced_exit_watchdog_at(outcome: ShutdownOutcome, deadline: Instant) -> bool {
    std::thread::Builder::new()
        .name("velqu-forced-exit-watchdog".into())
        .spawn(move || {
            std::thread::sleep(deadline.saturating_duration_since(Instant::now()));
            std::process::exit(outcome.exit_code());
        })
        .is_ok()
}

/// Total cleanup budget AFTER the plan force instant, covering
/// every bounded stage that follows it: HTTP reap cap (1s,
/// `q_http::FORCE_REAP_BUDGET`) + fetch-pool drain (5s) + engine
/// teardown (2s) + shutdown report grace (2s) + bounded runtime
/// shutdown (2s) + 1s scheduling slack. The pre-armed watchdog
/// below fires at `force_at + SHUTDOWN_CLEANUP_BUDGET_AFTER_FORCE`
/// only if the process has not already exited through the normal
/// bounded path — by then shutdown is definitionally incomplete.
pub const SHUTDOWN_CLEANUP_BUDGET_AFTER_FORCE: std::time::Duration =
    std::time::Duration::from_secs(13);

/// Absolute deadline of the pre-armed shutdown watchdog for
/// `plan`: one instant derived from the plan's single start.
pub fn shutdown_watchdog_deadline(plan: q_capabilities::ShutdownPlan) -> Instant {
    plan.force_at() + SHUTDOWN_CLEANUP_BUDGET_AFTER_FORCE
}

/// Pre-arm the process watchdog at SIGNAL time (Astra P2): an OS
/// thread, independent of the Tokio runtime, that exits with
/// [`EXIT_SHUTDOWN_INCOMPLETE`] if shutdown has not completed by
/// [`shutdown_watchdog_deadline`]. Without it, every Tokio
/// worker stuck before the force boundary (synchronous cleanup
/// drops occupying the runtime) means the host abort timer is
/// never processed, the reap cap thread is never created (it is
/// spawned after the abort), and no watchdog exists yet — the
/// process hangs past every stated bound. Arming here, before
/// the plan is published to the host, makes the bound hold under
/// runtime starvation. A shutdown completing normally exits the
/// process before the deadline and the watchdog never fires.
/// Returns `false` if the thread could not spawn; the caller
/// must then fail closed (see [`enforce_shutdown_watchdog`]) —
/// proceeding best-effort would silently drop the only bound
/// that holds under runtime starvation / coordinator-lock
/// contention, exactly when thread quota exhaustion makes
/// spawn failure plausible.
pub fn arm_shutdown_watchdog(plan: q_capabilities::ShutdownPlan) -> bool {
    arm_forced_exit_watchdog_at(
        ShutdownOutcome {
            logical_pending: 1,
            engine_complete: false,
            connection_cleanup_complete: false,
            connection_cleanup_unfinished: 0,
            connection_cleanup_failed: 0,
            replacement_builds_unresolved: 0,
            detached_replacement_builds: 0,
            retired_workers_unreaped: 0,
        },
        shutdown_watchdog_deadline(plan),
    )
}

/// Fail closed when the signal-time watchdog could not arm
/// (Astra P2): without it there is no shutdown bound under
/// Tokio starvation or a contended coordinator mutex, so the
/// process exits [`EXIT_SHUTDOWN_INCOMPLETE`] immediately
/// rather than hang unbounded. `exit` is injected for tests;
/// production passes `std::process::exit`.
pub fn enforce_shutdown_watchdog(armed: bool, exit: impl FnOnce(i32)) {
    if !armed {
        exit(EXIT_SHUTDOWN_INCOMPLETE);
    }
}

/// Write `report` to stdout on a dedicated writer thread, waiting
/// on the caller only until `deadline`. Returns `true` iff the
/// write+flush completed by the deadline. On expiry (blocked
/// stdout) or spawn failure the report is best-effort/truncated
/// and `false` is returned at the deadline — the caller never
/// blocks inside the write itself. A writer left blocked holds
/// the stdout lock; callers must not print again afterwards
/// (the shutdown path exits the process next).
fn write_shutdown_report_bounded(report: &str, deadline: Instant) -> bool {
    let report = report.to_owned();
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    let spawned = std::thread::Builder::new()
        .name("velqu-shutdown-report-writer".into())
        .spawn(move || {
            use std::io::Write as _;
            let stdout = std::io::stdout();
            let mut lock = stdout.lock();
            let _ = writeln!(lock, "{report}");
            let _ = lock.flush();
            let _ = tx.send(());
        });
    if spawned.is_err() {
        return false;
    }
    rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .is_ok()
}

/// Emit the `shutdown.complete` report boundedly for every
/// outcome, from one absolute report deadline
/// (`now + SHUTDOWN_REPORT_GRACE`):
///
/// - Complete: the write runs on a writer thread with that
///   deadline; on expiry this returns anyway (report truncated /
///   best-effort — exit `0` attests shutdown completeness, not
///   report delivery) and the caller proceeds to its bounded
///   runtime shutdown.
/// - Incomplete: the single forced-exit watchdog is armed for
///   the same absolute deadline BEFORE the write starts, the
///   write is bounded by it, and the process then exits with
///   [`EXIT_SHUTDOWN_INCOMPLETE`] without unwinding and without
///   arming a second watchdog. Blocked stdout cannot delay the
///   exit past the deadline.
pub fn emit_shutdown_report(report: &str, outcome: ShutdownOutcome) {
    let deadline = Instant::now() + SHUTDOWN_REPORT_GRACE;
    if outcome.complete() {
        let _ = write_shutdown_report_bounded(report, deadline);
        return;
    }
    if !arm_forced_exit_watchdog_at(outcome, deadline) {
        // No watchdog: do not risk blocking on stdout at all.
        std::process::exit(outcome.exit_code());
    }
    let _ = write_shutdown_report_bounded(report, deadline);
    std::process::exit(outcome.exit_code());
}

/// Forced exit for an incomplete outcome when no report emit
/// precedes it: arm the single watchdog for one absolute
/// deadline, best-effort flush stdout within it, and exit with
/// the outcome's code WITHOUT unwinding — unwinding would drop
/// the Tokio runtime and engine handles, either of which can
/// wait without bound on the very cleanup/worker that already
/// missed its deadline. Callers invoke this only for an
/// incomplete outcome; after [`emit_shutdown_report`] it is
/// unreachable (that path already exited under its watchdog).
pub fn exit_for_incomplete_shutdown(outcome: ShutdownOutcome) -> ! {
    debug_assert!(!outcome.complete());
    let deadline = Instant::now() + SHUTDOWN_REPORT_GRACE;
    if arm_forced_exit_watchdog_at(outcome, deadline) {
        use std::io::Write as _;
        let _ = std::io::stdout().flush();
    }
    std::process::exit(outcome.exit_code());
}

/// Best-effort structured log on a detached writer thread. The
/// shutdown driver must never block inside `println!` — a full
/// stdout pipe would otherwise stall it before the interrupt
/// boundary and async cancellation would never be requested
/// (pre-armed interrupt reaches only synchronous JS). The same
/// applies to the startup `ready` line, which is emitted after
/// the signal thread is registered: a blocking write there would
/// stall the main future before it ever reaches `serve`, so the
/// published shutdown plan would never be acted on and no
/// watchdog would exist yet. Spawn failure drops the line;
/// logging never gates startup or shutdown.
pub fn log_json_detached(value: serde_json::Value) {
    spawn_detached(move || println!("{value}"));
}

/// Run `f` on a detached thread; returns immediately whether or
/// not the spawn succeeded. A blocked `f` (e.g. stdout write to
/// an undrained pipe) cannot stall the caller.
fn spawn_detached<F>(f: F) -> bool
where
    F: FnOnce() + Send + 'static,
{
    std::thread::Builder::new()
        .name("velqu-detached-log".into())
        .spawn(f)
        .is_ok()
}

/// Block SIGTERM/SIGINT in the calling thread. `run` calls this
/// before creating the Tokio runtime or any worker, so every
/// thread spawned afterwards inherits the blocked mask and the
/// signals can only be consumed by the dedicated `sigwait`
/// thread below — never by a Tokio task (a starved pool would
/// never schedule it, and the watchdog would never arm) and
/// never by the default disposition (undrained kill). A signal
/// arriving during startup stays pending and is consumed as
/// soon as the signal thread waits.
#[cfg(unix)]
pub fn block_shutdown_signals() {
    // SAFETY: sigset_t is plain data; pthread_sigmask with a
    // valid set and null oldset is thread-safe.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGTERM);
        libc::sigaddset(&mut set, libc::SIGINT);
        let rc = libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
        assert_eq!(rc, 0, "pthread_sigmask(SIG_BLOCK) failed: {rc}");
    }
}

/// Spawn the dedicated OS signal thread: `sigwait` for
/// SIGTERM/SIGINT (blocked everywhere by
/// [`block_shutdown_signals`]), then run `on_signal` on that
/// thread. Independent of the Tokio pool by construction — a
/// fully starved runtime cannot delay signal handling or the
/// watchdog arming `on_signal` performs first. Returns `false`
/// if the thread could not spawn; the caller must fail startup
/// rather than serve with no bounded-shutdown path.
#[cfg(unix)]
pub fn spawn_shutdown_signal_thread<F>(on_signal: F) -> bool
where
    F: FnOnce() + Send + 'static,
{
    std::thread::Builder::new()
        .name("velqu-signal".into())
        .spawn(move || {
            // SAFETY: same sigset construction as
            // block_shutdown_signals; sigwait on blocked signals
            // is the documented synchronous consumption path.
            let mut set: libc::sigset_t = unsafe { std::mem::zeroed() };
            unsafe {
                libc::sigemptyset(&mut set);
                libc::sigaddset(&mut set, libc::SIGTERM);
                libc::sigaddset(&mut set, libc::SIGINT);
            }
            let mut sig: libc::c_int = 0;
            let rc = unsafe { libc::sigwait(&set, &mut sig) };
            if rc == 0 {
                on_signal();
            }
        })
        .is_ok()
}

/// Startup rejection when the signal thread could not spawn
/// (Astra/Dot P2): SIGTERM/SIGINT are already blocked and no
/// consumer or watchdog exists, so this path must reach exit
/// `2` without ever blocking. It therefore performs NO stderr
/// I/O at all: a synchronous write can stall permanently on a
/// full undrained pipe, and `O_NONBLOCK` does not make writes
/// to a regular file (e.g. a log on stalled network-backed
/// storage) nonblocking — nor is mutating fd 2's flags safe,
/// since they live on the shared open-file description. No
/// detached writer either: thread spawn is exactly what just
/// failed. Exit `2` is the only signal; the supervisor logs
/// the rejection.
#[cfg(unix)]
pub fn reject_startup_without_signal_thread() -> i32 {
    2
}

/// Run the server to completion; returns the process exit code.
#[allow(clippy::needless_return)]
pub fn run(source: PackSource, cfg: RunConfig) -> i32 {
    // Block shutdown signals before ANY thread (Tokio workers,
    // engine workers) exists, so they all inherit the mask and
    // only the dedicated sigwait thread consumes SIGTERM/SIGINT.
    #[cfg(unix)]
    block_shutdown_signals();
    // Spawn that sigwait thread NOW, before pack load / bundle
    // load / listen (Astra P2): blocking the signals first but
    // only creating the consumer after startup stages meant a
    // startup that hung in those stages neither responded to
    // SIGTERM nor had a watchdog — the signal stayed pending
    // forever. The handler therefore runs against shared slots
    // filled in as startup progresses: it always arms the
    // watchdog first, flips the lock-free drain gate, and
    // publishes the plan + host force deadline; the health
    // slot (coordinator fence/interrupt/begin_drain) is applied
    // by whichever side observes the other — the handler if
    // health already exists, startup itself when it creates
    // health after an early signal. Both paths are idempotent
    // for the same plan, so a race applying it twice is safe.
    // A signal during startup thus bounds the process at
    // force + cleanup budget even if startup never completes;
    // if startup does complete, serve starts already draining
    // under the published plan.
    let drain_config = q_capabilities::DrainConfig::default();
    let (plan_tx, plan_rx) = tokio::sync::watch::channel(None::<q_capabilities::ShutdownPlan>);
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(None::<Instant>);
    let drain_gate = Arc::new(q_capabilities::DrainGate::new());
    let early_plan: Arc<std::sync::OnceLock<q_capabilities::ShutdownPlan>> =
        Arc::new(std::sync::OnceLock::new());
    let health_slot: Arc<std::sync::Mutex<Option<Arc<serve::MultiEngineHealth>>>> =
        Arc::new(std::sync::Mutex::new(None));
    let on_signal = {
        let sig_plan_tx = plan_tx.clone();
        let sig_tx = shutdown_tx.clone();
        let sig_drain_gate = Arc::clone(&drain_gate);
        let sig_early_plan = Arc::clone(&early_plan);
        let sig_health_slot = Arc::clone(&health_slot);
        move || {
            let plan = q_capabilities::ShutdownPlan::start_now(drain_config);
            // Arm the process watchdog FIRST, before any lock:
            // begin_drain takes the coordinator mutex, which a
            // stuck cleanup path may hold — the watchdog must
            // already exist before this thread can block on it.
            // If every Tokio worker then sticks before the force
            // boundary, the host abort timer and reap cap never
            // run, but this OS thread still exits the process
            // incomplete at the total cleanup bound. Normal
            // completion exits first. Fail closed if the
            // watchdog could not spawn: no watchdog, no bounded
            // shutdown — exit incomplete now instead of hanging
            // past every stated bound.
            enforce_shutdown_watchdog(arm_shutdown_watchdog(plan), |code| std::process::exit(code));
            // Record the plan before reading the health slot:
            // startup stores health first and only then checks
            // this slot, so one of the two sides always applies
            // the plan to health (both applying is idempotent).
            let _ = sig_early_plan.set(plan);
            let health = sig_health_slot.lock().unwrap().clone();
            if let Some(health) = &health {
                // Publish the plan into the coordinator fence
                // (lock-free) BEFORE the gate flip and host
                // publication: a latch/settle winning the
                // coordinator mutex after the force deadline,
                // before begin_drain below linearizes, must
                // still force-settle at this plan's deadlines.
                health.publish_shutdown_plan(plan);
            }
            // Flip the lock-free drain gate: admission refuses
            // new work from this instant without taking any
            // mutex. Then publish the plan + host force
            // deadline BEFORE `begin_drain` takes the
            // coordinator mutex: a contended coordinator lock
            // must not delay the host cutoff.
            sig_drain_gate.begin();
            if let Some(health) = &health {
                // Pre-arm the worker interrupt deadline NOW:
                // synchronous JS is interrupted at T+drain even
                // if the shutdown driver task is not scheduled
                // until after the force boundary.
                health.request_worker_interrupt(plan.interrupt_at());
            }
            let _ = sig_plan_tx.send(Some(plan));
            let _ = sig_tx.send(Some(plan.force_at()));
            if let Some(health) = &health {
                // Linearize coordinator drain from the same plan
                // instant. This may wait on the coordinator
                // mutex; the watchdog, gate, interrupt, and
                // host deadline above already bound the process
                // meanwhile.
                health.begin_drain(plan);
            }
            // Health absent (signal during startup): startup
            // applies fence/interrupt/begin_drain from
            // `early_plan` when it creates health, and serve
            // starts under the already-published plan; the
            // watchdog bounds the process if startup hangs.
        }
    };
    #[cfg(unix)]
    if !spawn_shutdown_signal_thread(on_signal) {
        // Exit 2 with no stderr I/O (Astra/Dot P2): signals
        // are blocked with no consumer/watchdog, so any write
        // here could stall startup forever.
        return reject_startup_without_signal_thread();
    }
    let t0 = Instant::now();
    let mut stages: Vec<(String, f64)> = Vec::new();

    // ---- stage: pack.load (verify integrity/versions before ANYTHING else)
    let t = Instant::now();
    let policy = if cfg.no_bytecode {
        q_pack::BytecodePolicy::Skip
    } else {
        q_pack::BytecodePolicy::Enforce
    };
    let mut pack = match &source {
        PackSource::Path(path) => QPack::load_and_verify_with(path, policy),
        PackSource::Embedded(bytes) => QPack::verify_from_slice(bytes, policy),
    }
    .unwrap_or_else(|e| {
        eprintln!(
            "{}",
            serde_json::json!({
                "level": "error", "event": "startup.rejected",
                "stage": "pack.load", "error": e.to_string(),
            })
        );
        std::process::exit(2);
    });
    stages.push(("pack.load".into(), t.elapsed().as_secs_f64() * 1000.0));

    // ---- stage: router.build (consume pre-compiled automaton or segments; no runtime path parsing)
    let t = Instant::now();
    let router = match q_router::Router::from_pack(&pack) {
        Ok(r) => r,
        Err(e) => {
            eprintln!(
                "{}",
                serde_json::json!({"level":"error","event":"startup.rejected","stage":"router.build","error":e.to_string()})
            );
            return 2;
        }
    };
    stages.push(("router.build".into(), t.elapsed().as_secs_f64() * 1000.0));

    // ---- stage: config.resolve (BETA-007-A/B: typed environment/file
    // configuration, validated at startup. Invalid values and unknown
    // VELQU_* names fail closed BEFORE the engine or listener exist;
    // values are never clamped into range.)
    let t = Instant::now();
    // BETA-007-B: the VELQU_* namespace is closed — a typo'd knob
    // rejects startup instead of being silently ignored. Values of
    // unknown names are never read or echoed.
    let env_names: Vec<String> = std::env::vars().map(|(k, _)| k).collect();
    let resolved = match config::validate_env_namespace(&env_names).and_then(|()| {
        config::resolve(config::Sources {
            cli: config::CliConfig {
                host: cfg.host.clone(),
                port: cfg.port,
                config: cfg.config.clone(),
                log: cfg.log.clone(),
                log_sample: cfg.log_sample,
                metrics: cfg.metrics.clone(),
                fetch_egress: cfg.fetch_egress.clone(),
                proxy_mode: cfg.proxy_mode.clone(),
            },
            env: &|k| std::env::var(k).ok(),
            read_file: &|p| std::fs::read_to_string(p),
        })
    }) {
        Ok(r) => r,
        Err(e) => {
            eprintln!(
                "{}",
                serde_json::json!({
                    "level": "error", "event": "startup.rejected",
                    "stage": "config.resolve", "error": e.to_string(),
                })
            );
            return 2;
        }
    };
    // Operator token: environment-only secret, read here and
    // nowhere else; a weak token rejects startup (never
    // echoed). Unset = no operator surface.
    let operator_token =
        match config::operator_token_from_os(std::env::var_os(config::ENV_OPERATOR_TOKEN)) {
            Ok(token) => token,
            Err(e) => {
                eprintln!(
                    "{}",
                    serde_json::json!({
                        "level": "error", "event": "startup.rejected",
                        "stage": "config.resolve", "error": e,
                    })
                );
                return 2;
            }
        };
    if let Err(e) = config::validate_operator_token(operator_token.as_deref()) {
        eprintln!(
            "{}",
            serde_json::json!({
                "level": "error", "event": "startup.rejected",
                "stage": "config.resolve", "error": e,
            })
        );
        return 2;
    }
    if let Err(e) = config::validate_proxy_bind(resolved.proxy_mode, &resolved.host) {
        eprintln!(
            "{}",
            serde_json::json!({
                "level": "error", "event": "startup.rejected",
                "stage": "config.resolve", "error": e.to_string(),
            })
        );
        return 2;
    }
    let limits = Limits {
        max_body_bytes: resolved.max_body_bytes,
        max_queue: resolved.max_queue,
        ..Default::default()
    };
    stages.push(("config.resolve".into(), t.elapsed().as_secs_f64() * 1000.0));

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .worker_threads(2)
        .build()
        .expect("tokio runtime");

    let code = rt.block_on(async move {
        // ---- stage: engine.spawn + bundle.load (one QuickJS worker)
        let t = Instant::now();
        let mapper = source_map::mapper_for(&pack);
        // M27-003-D: --context-profile overrides the engine default
        // (full). Unknown values fail closed before the engine spawns.
        let profile_override = cfg
            .context_profile
            .as_deref()
            .map(|s| {
                q_engine_quickjs::ContextProfile::parse(s).ok_or_else(|| {
                    format!(
                        "unknown context profile '{s}' (known: full, web, minimal)"
                    )
                })
            })
            .transpose();
        let profile = match profile_override {
            Ok(p) => p.unwrap_or_default(),
            Err(msg) => {
                let ready = serde_json::json!({
                    "event": "ready",
                    "ok": false,
                    "error": msg,
                });
                eprintln!("{ready}");
                return 2;
            }
        };
        // M3-003-A/D: resolve the service profile BEFORE any worker
        // spawns. Unknown names fail closed here (exit 2), never fall
        // back; serverless stays at exactly one worker.
        let service_profile =
            match cfg.service_profile.as_deref().map(service_profile::ServiceProfile::parse) {
                Some(Err(e)) => {
                    let ready = serde_json::json!({
                        "event": "ready",
                        "ok": false,
                        "error": e,
                    });
                    eprintln!("{ready}");
                    return 2;
                }
                Some(Ok(p)) => p,
                None => service_profile::ServiceProfile::default(),
            };
        let startup_workers = service_profile.initial_workers();
        // #1424: outbound fetch egress trust is an explicit, auditable
        // configuration choice. The serving default is the ADR-0033
        // default policy — deny (private/loopback/link-local/metadata
        // denied). `test-loopback` opts into the documented
        // integration-test loopback trust (FetchPolicy::
        // trusted_loopback_explicit); anything else already failed closed
        // in config resolution, and this match has no fallback.
        let fetch_policy = match resolved.fetch_egress {
            "test-loopback" => q_capabilities::FetchPolicy::trusted_loopback_explicit(),
            _ => q_capabilities::FetchPolicy::default(),
        };
        let fetch_dialer = Some(q_engine_quickjs::FetchDialerHandle(Arc::new(
            fetch_bridge::PoolFetchDialer::new(fetch_policy),
        )));
        // BETA-004-D: link runtime:postgres only when the pack requires it.
        // A required-but-unconfigured capability fails closed at startup
        // (typed readiness error); a pack without the requirement never
        // constructs a pool — zero dependency/init cost (BETA-004-A).
        let postgres_required = pack
            .capability_inventory
            .as_ref()
            .map(|inv| inv.iter().any(|e| e.id == "runtime:postgres"))
            .unwrap_or(false);
        // BETA-007-C: the database URL is a secret. It is wrapped at the
        // env boundary (Debug/Display render "[redacted]") and only
        // exposed to the pool constructor — no log, error, or inspect
        // path ever sees it unwrapped.
        let postgres_url = config::SecretString::from_env(
            "VELQU_DATABASE_URL",
            &|k| std::env::var(k).ok(),
        );
        let postgres_handle =
            match (postgres_required, postgres_url) {
                (false, _) => None,
                (true, None) => {
                    let ready = serde_json::json!({
                        "event": "ready",
                        "ok": false,
                        "error": "pack requires runtime:postgres but VELQU_DATABASE_URL is not configured",
                    });
                    eprintln!("{ready}");
                    return 2;
                }
                (true, Some(url)) => {
                    // BETA-004-E: pool limits configurable via
                    // VELQU_PG_POOL_MAX / _CONNECT_TIMEOUT_MS / _IDLE_TIMEOUT_MS;
                    // invalid values reject startup (fail closed, never clamped).
                    match q_capability_postgres::pool_from_url_and_env(url.expose(), |k| {
                        std::env::var(k).ok()
                    }) {
                        Ok(handle) => Some(handle),
                        Err(e) => {
                            let ready = serde_json::json!({
                                "event": "ready",
                                "ok": false,
                                "error": format!("pack requires runtime:postgres but pool limits are invalid: {e}"),
                            });
                            eprintln!("{ready}");
                            return 2;
                        }
                    }
                }
            };
        let config = QuickJsConfig {
            request_slot_capacity: limits.max_queue.max(1),
            // M26-004-D: embedded-prelude bytecode skips host prelude eval;
            // the explicit source path always evaluates it.
            embedded_prelude: pack.bundle_prelude.as_deref() == Some("embedded")
                && !cfg.no_bytecode,
            profile,
            fetch_dialer,
            postgres_handle: postgres_handle.clone(),
            ..Default::default()
        };
        // Phase 4: replacement builds need the same engine config,
        // mapper, bundle, bytecode, and load plan as startup —
        // a fresh generation is built from the identical frozen
        // artifact, never a re-read or re-resolved variant.
        let replacement_config = config.clone();
        let replacement_mapper = Arc::clone(&mapper);
        // #1423: spawn the configured worker fleet (ADR-0036 §1/§6).
        // Serverless spawns exactly 1 worker; service:N spawns all N
        // independent runtimes before readiness.
        let mut engines = if startup_workers == 1 {
            vec![QuickJsEngine::spawn(
                config,
                tokio::runtime::Handle::current(),
                mapper,
            )]
        } else {
            QuickJsEngine::spawn_independent(
                startup_workers,
                config,
                tokio::runtime::Handle::current(),
                mapper,
                "velqu-qjs",
            )
        };
        stages.push(("engine.spawn".into(), t.elapsed().as_secs_f64() * 1000.0));

        let t = Instant::now();
        // ADR-0017: if the pack carries verified bytecode, skip source eval.
        // M26-004-B: the single base64 decode already happened inside
        // verify (hash + handoff share one buffer); take it, no re-decode.
        let bytecode_decoded: Option<Vec<u8>> = if cfg.no_bytecode {
            None
        } else {
            pack.decoded_bytecode.take()
        };
        let load_plan = if !pack.functions.is_empty() {
            q_engine::EngineLoadPlan::Numeric {
                functions: pack.functions.clone(),
            }
        } else {
            q_engine::EngineLoadPlan::Legacy {
                expected_handlers: pack.handler_table.clone(),
            }
        };
        let mut first_load_stats = None;
        for engine in &mut engines {
            let load_stats = match engine.load(&pack.bundle, bytecode_decoded.as_deref(), load_plan.clone()) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!(
                        "{}",
                        serde_json::json!({"level":"error","event":"startup.rejected","stage":"bundle.load","error":e})
                    );
                    return 3;
                }
            };
            if first_load_stats.is_none() {
                first_load_stats = Some(load_stats);
            }
        }
        let load_stats = first_load_stats.unwrap();
        stages.push(("bundle.load".into(), t.elapsed().as_secs_f64() * 1000.0));

        // ---- stage: listen
        let t = Instant::now();
        let addr = format!("{}:{}", resolved.host, resolved.port);
        let listener = match tokio::net::TcpListener::bind(&addr).await {
            Ok(l) => l,
            Err(e) => {
                eprintln!(
                    "{}",
                    serde_json::json!({"level":"error","event":"startup.rejected","stage":"listen","error":e.to_string()})
                );
                return 2;
            }
        };
        stages.push(("listen".into(), t.elapsed().as_secs_f64() * 1000.0));

        let host = HttpHost::new(limits);
        // Spec B3: ONE trusted shutdown plan, captured by the
        // signal thread spawned at the top of `run()` (before
        // pack/bundle load) and published through the shared
        // slots above; coordinator deadlines, the T+drain
        // interrupt, the host hard abort deadline, and the
        // final drain poll all derive from that one instant.
        // Aggregate physical bound (spec round-3 R2): nominal
        // fleet slot capacity + detached allowance of one
        // worker's slot capacity. The allowance is what lets a
        // replacement generation build beside a stuck predecessor
        // (Phase 4 footprint = one worker's slot capacity)
        // without ever exceeding the bound.
        let slot_capacity = limits.max_queue.max(1) as u64;
        let health = Arc::new(serve::MultiEngineHealth::with_capacities(
            engines.iter().map(|e| e.health()).collect(),
            slot_capacity
                .saturating_mul(startup_workers.max(1) as u64)
                .saturating_add(slot_capacity),
            drain_config,
            q_capabilities::RestartConfig {
                replacement_footprint_units: slot_capacity,
                ..q_capabilities::RestartConfig::default()
            },
            // Phase 5: per-slot admission capacity drives
            // saturation hysteresis + same-population metrics.
            vec![slot_capacity; engines.len()],
        ));
        // Publish health to the signal handler, THEN check for
        // a plan captured during startup (the handler records
        // the plan before reading the slot, so one side always
        // applies it; both applying is idempotent). An early
        // signal means serve starts already draining: fence +
        // interrupt + coordinator drain linearize here, before
        // the ready line and before any admission.
        *health_slot.lock().unwrap() = Some(Arc::clone(&health));
        if let Some(plan) = early_plan.get() {
            health.publish_shutdown_plan(*plan);
            health.request_worker_interrupt(plan.interrupt_at());
            health.begin_drain(*plan);
        }
        #[cfg(not(unix))]
        tokio::spawn(async move { on_signal() });

        let mode = match source {
            PackSource::Path(_) => "shared",
            PackSource::Embedded(_) => "standalone",
        };
        let startup_line = serde_json::json!({
            "level": "info",
            "event": "ready",
            "appId": pack.app_id,
            "routes": pack.routes.len(),
            "handlers": load_stats.handlers_registered,
            "addr": addr,
            "mode": mode,
            "engine": format!("{}/{}", q_pack::ENGINE_NAME, q_pack::ENGINE_VERSION),
            "runtimeAbi": q_pack::RUNTIME_ABI,
            // M27-003-V: the serving context's profile identity is part
            // of the startup identity block — every ready line self-
            // describes which intrinsic set produced the measurements.
            "contextProfile": profile.as_str(),
            "serviceProfile": service_profile.as_str(),
            "startupWorkers": startup_workers,
            // BETA-007-B: the validated, non-secret resolved
            // configuration with per-field provenance.
            "config": config::startup_config_json(&resolved),
            "contractHash": pack.contract_hash,
            // Stable verified artifact identity: integrity digests are
            // required pack fields and verify() has already checked
            // them against the bundle/routes bytes. Legacy/nonnumeric
            // packs may carry an empty contractHash, so consumers
            // proving ready-line ownership compare these instead of
            // requiring a contract hash the pack family never had.
            "bundleSha256": pack.integrity.bundle_sha256,
            "routesSha256": pack.integrity.routes_sha256,
            "startupMs": t0.elapsed().as_secs_f64() * 1000.0,
            "stages": stages.iter()
                .map(|(k, v)| serde_json::json!({"stage": k, "ms": v}))
                .collect::<Vec<_>>(),
            "bundleEvalMs": load_stats.eval_ms,
        });
        // Detached, never a blocking println!: the signal thread is
        // already registered above, so an undrained stdout pipe
        // must not stall this future before it reaches serve() —
        // the shutdown plan would be published but never acted
        // on, with no watchdog armed yet.
        log_json_detached(startup_line);

        // Dense schema vector indexed by SchemaId (verification guarantees the
        // manifest is dense and complete whenever the pack carries schemas)
        let schema_vector: Vec<q_schema_runtime::SchemaIr> =
            pack.schema_manifest.iter().map(|s| s.ir.clone()).collect();
        let decoder_table = q_schema_runtime::DecoderTable::from_schemas(&schema_vector);
        // M25-005-A: direct response encoders from the same dense schema
        // vector, plus each route's declared response statuses resolved to
        // SchemaIds once at startup. #1428 (honest reconciliation): these
        // from_schemas calls COMPILE decoder/encoder programs from the
        // pack's SchemaIr at startup — the request path then uses them as
        // precompiled, id-keyed tables. Constraint 5's zero-schema-
        // compilation invariant is therefore NOT met by the default
        // legacy-v1 load path; the measured cost (linear in schema count,
        // ~1.8ms at 10k routes) and the forward options — precompiled
        // tables carried in the pack — are recorded in
        // docs/reports/codec-table-startup-cost.md. Note the tables are
        // built AFTER the ready line prints: this cost sits between
        // startupMs and the first accepted request and is invisible in the
        // recorded startup stages.
        let encoder_table = q_schema_runtime::EncoderTable::from_schemas(&schema_vector);
        #[cfg(feature = "bench-instrumentation")]
        q_bridge::stage_timing::start_dumper("serve");
        let schema_id_by_key: std::collections::BTreeMap<&str, u32> = pack
            .schema_manifest
            .iter()
            .map(|s| (s.key.as_str(), s.id))
            .collect();
        // ADR-0045: per-route context plans, derived ONCE at load from the
        // same route-static inputs the request path uses (FieldNeeds from
        // the verified RoutePlan, schema ids, body binding + strategy,
        // policy, capabilities). The request path never re-derives them.
        let context_plans: Vec<q_engine::ContextPlan> = pack
            .routes
            .iter()
            .enumerate()
            .map(|(index, route)| {
                let compiled = router
                    .compiled_route(index)
                    .expect("router built from the same pack");
                context_plan_for(route, compiled)
            })
            .collect();
        let response_schema_ids: Vec<std::collections::BTreeMap<u16, u32>> = pack
            .routes
            .iter()
            .map(|route| {
                route
                    .responses
                    .iter()
                    .filter_map(|(status, decl)| {
                        let sid = decl.schema.as_ref().and_then(|k| schema_id_by_key.get(k.as_str()))?;
                        let status: u16 = status.parse().ok()?;
                        Some((status, *sid))
                    })
                    .collect()
            })
            .collect();
        // BETA-006-A: fixed-size per-route metric table from the static
        // pack route list (cardinality bounded at startup).
        let route_metric_ids: Vec<String> =
            pack.routes.iter().map(|r| r.id.clone()).collect();
        let state = Arc::new(serve::ServeState {
            pack: Arc::new(pack),
            router,
            schema_vector,
            decoder_table,
            encoder_table,
            response_schema_ids,
            context_plans,
            engines: engines.into_iter().map(std::sync::Mutex::new).collect(),
            health,
            invocation_clock: std::sync::atomic::AtomicU64::new(1),
            // M3-007-A + #1423: fleet size passed to invocation ownership
            // so each invocation binds to its owning worker index.
            ownership: q_capabilities::InvocationOwnership::with_workers(startup_workers, 65_536),
            // M3-007-B: starts Serving; flipped once by the signal thread below.
            drain_gate,
            // M3-008-C: per-reason load-shed counters, rendered in the
            // shutdown report.
            load_shed: q_capabilities::LoadShedCounters::new(),
            log_mode: serve::LogMode::parse_mode(resolved.log),
            log_sample: resolved.log_sample,
            log_sequence: std::sync::atomic::AtomicU64::new(0),
            metrics: std::sync::Arc::new(serve::StageMetrics::default()),
            route_metrics: serve::RouteStatusMetrics::from_route_ids(route_metric_ids),
            postgres_dialer: postgres_handle,
            request_slot_capacity: limits.max_queue.max(1) as u64,
            dispatcher_queue_capacity: limits.max_queue.max(1) as u64,
            metrics_mode: serve::MetricsMode::parse_checked(resolved.metrics)
                .unwrap_or(serve::MetricsMode::Off),
            operator_token,
        });
        // Phase 4 replacement driver: a dedicated OS thread (build
        // is blocking: spawn + load + self-check) polling for
        // quarantined slots. Budget/backoff/footprint decisions
        // linearize in the coordinator; this thread only builds
        // what the coordinator authorized and resolves the ticket.
        // Shutdown dominates: the loop exits on the drain gate and
        // a build racing drain is abandoned (ticket stale,
        // footprint released by begin_drain), never installed
        // over a draining slot's teardown path... except the
        // engine swap below is skipped once draining is observed.
        {
            let driver_state = Arc::clone(&state);
            let bundle = state.pack.bundle.clone();
            let bytecode = bytecode_decoded.clone();
            let load_plan = load_plan.clone();
            // Expected artifact identity: fingerprint of the
            // exact frozen bundle/bytecode every generation
            // loads; the worker reports what it actually loaded
            // and self-check compares the two (Dot P2).
            let expected_fingerprint =
                q_engine_quickjs::artifact_fingerprint(&bundle, bytecode.as_deref());
            // Publish before the driver (and any operator
            // revalidation) can run: artifact-scope reopen
            // verifies current generations against this frozen
            // identity and fails closed while it is unset
            // (Dot P1).
            state
                .health
                .set_expected_artifact_fingerprint(&expected_fingerprint);
            let tokio_handle = tokio::runtime::Handle::current();
            let _ = std::thread::Builder::new()
                .name("velqu-replacement-driver".into())
                .spawn(move || loop {
                    if driver_state.drain_gate.is_draining() {
                        break;
                    }
                    // Shared-integrity detector (spec B5): a
                    // current generation reporting a loaded
                    // fingerprint other than the frozen
                    // artifact latches the fleet. Poll cadence
                    // is this loop's (250ms idle); the check
                    // is O(workers) atomic/mutex reads.
                    if let Some(latch) = driver_state.health.detect_artifact_identity_mismatch(
                        &expected_fingerprint,
                        &driver_state.ownership,
                    ) {
                        log_json_detached(serde_json::json!({
                            "level": "error",
                            "event": "worker.integrity_latched",
                            "scope": "artifact-identity",
                            "epoch": latch.epoch,
                            "evidence": latch.evidence,
                        }));
                    }
                    let mut built_any = false;
                    for idx in 0..driver_state.health.worker_count() {
                        if driver_state.drain_gate.is_draining() {
                            break;
                        }
                        let Ok(ticket) = driver_state.health.begin_replacement(idx) else {
                            continue;
                        };
                        built_any = true;
                        let new_generation = ticket.predecessor.generation + 1;
                        // Fallible spawn (Dot P2): a transient
                        // thread/resource error resolves THIS
                        // ticket (backoff) and the driver moves
                        // to the next slot — it must never panic
                        // and leave the slot Recovering forever.
                        let mut engine = match QuickJsEngine::try_spawn_named(
                            format!("velqu-qjs-{idx}-r{new_generation}"),
                            replacement_config.clone(),
                            tokio_handle.clone(),
                            Arc::clone(&replacement_mapper),
                        ) {
                            Ok(engine) => engine,
                            Err(e) => {
                                log_json_detached(serde_json::json!({
                                    "level": "warn",
                                    "event": "worker.replacement_spawn_failed",
                                    "worker": idx,
                                    "error": e.to_string(),
                                }));
                                let _ = driver_state.health.fail_replacement(ticket);
                                continue;
                            }
                        };
                        // Bounded build (Dot P2): a hung loader
                        // must not hold this single recovery
                        // thread (and its reservation) forever,
                        // stalling every other slot.
                        let load_ok = engine
                            .load_bounded(
                                &bundle,
                                bytecode.as_deref(),
                                load_plan.clone(),
                                std::time::Duration::from_secs(10),
                            )
                            .is_ok();
                        let report = if load_ok {
                            engine.self_check(&expected_fingerprint)
                        } else {
                            q_engine_quickjs::SelfCheckReport {
                                artifact_identity_verified: false,
                                trivial_handler_ok: false,
                                accounting_zero: false,
                            }
                        };
                        let proof = q_capabilities::SelfCheckProof {
                            pack_loaded: load_ok,
                            artifact_identity_verified: report.artifact_identity_verified,
                            trivial_handler_ok: report.trivial_handler_ok,
                            accounting_zero: report.accounting_zero
                                && engine.bridge_snapshot().live_slots == 0
                                && !engine.health().is_quarantined(),
                        };
                        // Detector (spec B5): a replacement that
                        // loaded a DIFFERENT artifact than the
                        // frozen pack is canonical artifact
                        // corruption — fleet latch, not just a
                        // failed replacement. The fresh engine
                        // is still reaped below and never
                        // installed.
                        if load_ok && !report.artifact_identity_verified {
                            let latch = driver_state.health.latch_shared_integrity(
                                q_capabilities::IntegrityCauseScope::ArtifactIdentity,
                                format!(
                                    "replacement worker slot {idx} loaded an artifact \
                                     whose fingerprint does not match the frozen pack"
                                ),
                                &driver_state.ownership,
                            );
                            log_json_detached(serde_json::json!({
                                "level": "error",
                                "event": "worker.integrity_latched",
                                "scope": "artifact-identity",
                                "epoch": latch.epoch,
                                "worker": idx,
                            }));
                        }
                        if !proof.is_complete() || driver_state.drain_gate.is_draining() {
                            // Reap first, then resolve: if the
                            // failed worker cannot be reaped its
                            // footprint stays charged live
                            // (detached), never reclaimed on hope.
                            let reaped = engine.shutdown_bounded(
                                Instant::now() + std::time::Duration::from_secs(2),
                            );
                            if reaped {
                                let _ = driver_state.health.fail_replacement(ticket);
                            } else {
                                let _ =
                                    driver_state.health.fail_replacement_detached(ticket);
                            }
                            continue;
                        }
                        // Publish the generation bundle atomically
                        // wrt dispatch (Dot P2): health install +
                        // engine swap + coordinator Ready flip
                        // all under the slot engine mutex — the
                        // same lock dispatch holds across its
                        // gate check + enqueue (lock order
                        // engine > coordinator). Started
                        // predecessor work waiting on this mutex
                        // then observes Recovering/new generation
                        // at the gate and refuses typed, never
                        // enqueuing onto the fresh engine. If
                        // drain linearized first and resolution
                        // fails, engine + health roll back under
                        // the same mutex: no half-published
                        // bundle is ever observable.
                        let resolution = {
                            let mut slot = driver_state.engines[idx]
                                .lock()
                                .unwrap_or_else(|e| e.into_inner());
                            driver_state.health.install_replacement_health(
                                idx,
                                new_generation,
                                engine.health(),
                            );
                            let old = std::mem::replace(&mut *slot, engine);
                            match driver_state.health.complete_replacement(ticket, proof) {
                                Ok(identity) => Ok((identity, old)),
                                Err(e) => {
                                    let fresh = std::mem::replace(&mut *slot, old);
                                    driver_state
                                        .health
                                        .rollback_replacement_health(idx, new_generation);
                                    Err((e, fresh))
                                }
                            }
                        };
                        match resolution {
                            Ok((identity, mut old)) => {
                                let predecessor = q_capabilities::WorkerIdentity {
                                    worker_index: idx,
                                    generation: identity.generation - 1,
                                };
                                log_json_detached(serde_json::json!({
                                    "level": "info",
                                    "event": "worker.replaced",
                                    "worker": idx,
                                    "generation": identity.generation,
                                }));
                                // Predecessor teardown bounded; if
                                // it does not exit, it detaches and
                                // its base footprint stays charged
                                // until ack-zero AND join proof
                                // (Dot P2), never reclaimed on
                                // ack alone. Its
                                // health handle stays retired and
                                // cancel/interrupt-reachable until
                                // observed exit.
                                // Result is not discarded into
                                // accounting hope (Dot P2): if
                                // this detaches, the predecessor
                                // stays in the retired set and
                                // `retired_workers_unreaped`
                                // keeps shutdown incomplete until
                                // its joiner proves reaping.
                                let predecessor_reaped = old.shutdown_bounded(
                                    Instant::now() + std::time::Duration::from_secs(2),
                                );
                                if predecessor_reaped {
                                    // Join proof releases the
                                    // predecessor base footprint
                                    // (Dot P2); a detached retiree
                                    // reconciles on later
                                    // admission/replacement reads.
                                    driver_state
                                        .health
                                        .report_generation_joined(predecessor);
                                }
                            }
                            Err((e, mut fresh)) => {
                                log_json_detached(serde_json::json!({
                                    "level": "warn",
                                    "event": "worker.replacement_resolution_failed",
                                    "worker": idx,
                                    "error": e.to_string(),
                                }));
                                // Drain revoked publish eligibility
                                // but physical ownership stayed with
                                // the ticket (Dot P2): resolve it by
                                // proven teardown — joined releases
                                // the charge, unreaped converts it
                                // to a detached live charge visible
                                // in shutdown accounting.
                                let reaped = fresh.shutdown_bounded(
                                    Instant::now() + std::time::Duration::from_secs(2),
                                );
                                if reaped {
                                    let _ = driver_state.health.fail_replacement(ticket);
                                } else {
                                    let _ = driver_state
                                        .health
                                        .fail_replacement_detached(ticket);
                                }
                            }
                        }
                    }
                    if !built_any {
                        std::thread::sleep(std::time::Duration::from_millis(250));
                    }
                });
        }
        let handler = serve::make_handler(Arc::clone(&state));
        // Spec B3 shutdown driver: the single task that walks the
        // trusted plan's boundaries. At T (signal) the signal
        // thread flips the DrainGate and publishes the plan/host
        // deadline before taking the coordinator mutex, then
        // latches coordinator drain from the plan instant; a
        // request sampling `draining` in between refuses via the
        // drain-signalled flag and cannot start the coordinator
        // clock itself. New admissions are refused from the gate
        // flip (the accept loop also stops, but
        // established keep-alive connections keep being served, and
        // every request they carry re-checks the gate). At
        // T+drain (default T+10s) it arms the coordinator interrupt
        // phase under the coordinator mutex, requests worker
        // interruption lock-free (synchronous JS), and cancels
        // async-pending invocations through ownership. At
        // T+drain+interrupt (default T+12s) it force-settles
        // logically under the coordinator mutex; the host hard-
        // aborts straggler connections at the same instant.
        // Physical units stay charged until worker terminal ack —
        // the driver never acknowledges on a worker's behalf.
        let mut drain_plan_rx = plan_rx.clone();
        let drain_state = Arc::clone(&state);
        tokio::spawn(async move {
            let plan = loop {
                if let Some(plan) = *drain_plan_rx.borrow() {
                    break plan;
                }
                if drain_plan_rx.changed().await.is_err() {
                    return;
                }
            };
            // Idempotent: the signal thread already linearized
            // drain before notifying the host; this driver only
            // walks the plan boundaries and logs drain.begin once.
            drain_state.health.begin_drain(plan);
            {
                drain_state.drain_gate.begin();
                let ownership = drain_state.ownership.stats();
                log_json_detached(serde_json::json!({
                    "level": "info",
                    "event": "drain.begin",
                    "pending": ownership.pending,
                }));
                // BETA-006-B: bounded worker operations status at drain
                log_json_detached(serde_json::json!({
                    "level": "info",
                    "event": "ops.worker.status",
                    "status": serve::worker_ops_status(&drain_state),
                }));
            }
            // Interrupt boundary (default T+10s).
            tokio::time::sleep_until(tokio::time::Instant::from_std(plan.interrupt_at())).await;
            // Arm + mark under the coordinator mutex first, so a
            // settlement racing the interrupt request counts
            // aborted, never completed.
            let armed = drain_state.health.poll_drain();
            if armed.logical_pending == 0 && drain_state.ownership.snapshot().is_empty() {
                // Everything settled inside the drain window and no
                // ownership binding is still live: no interruption
                // to request, nothing to force. Logical settlement
                // alone is not enough to skip: a driver scheduled
                // late (past the force boundary) can observe
                // logical_pending == 0 from force-settlement while
                // physical work is still stuck under a live
                // ownership binding — that work still gets its
                // interrupt/cancel below. (Completed work merely
                // awaiting its physical ack has no live binding and
                // is not interrupted.)
                return;
            }
            // Synchronous JS: lock-free atomic interrupt deadline,
            // reaches a stuck handler the message queue cannot.
            drain_state
                .health
                .request_worker_interrupt(plan.interrupt_at());
            // Async-pending work: cancel through ownership,
            // generation-keyed (Phase 4 Dot P2): delivery goes
            // to the owning generation's queue (current or
            // retired) via the lock-free health channel, never
            // the slot's current engine after a replacement and
            // never blocking on an engine mutex. Delivery is
            // claimed exactly once per invocation (ownership
            // claim gate shared with the connection-drop guard
            // and the outer-timeout notify); claim+publish is
            // indivisible, so no claimed-but-unpublished window.
            let mut cancel_requested: u64 = 0;
            for owner in drain_state.ownership.snapshot_owners() {
                if drain_state
                    .ownership
                    .claim_cancel_as_and_publish(owner, || {
                        drain_state.health.cancel_owner(owner)
                    })
                {
                    cancel_requested += 1;
                }
            }
            let missed: Vec<()> = Vec::new();
            log_json_detached(serde_json::json!({
                "level": "info",
                "event": "drain.interrupt",
                "phase": armed.phase.as_str(),
                "logicalPending": armed.logical_pending,
                "stuckGenerations": armed.stuck_generations,
                "cancelRequested": cancel_requested,
                "cancelMissed": missed.len(),
            }));
            // Force boundary (default T+12s): expiry under the
            // coordinator mutex; host aborts connections at the
            // same instant from the same plan.
            tokio::time::sleep_until(tokio::time::Instant::from_std(plan.force_at())).await;
            let forced = drain_state.health.poll_drain();
            log_json_detached(serde_json::json!({
                "level": "info",
                "event": "drain.force",
                "phase": forced.phase.as_str(),
                "logicalPending": forced.logical_pending,
                "physicalLive": forced.physical_live,
                "aborted": forced.aborted,
            }));
        });
        // M3-007-C + Packet 2 Phase 3 (spec B3): in-flight
        // connections are ALLOWED to complete within the bounded
        // drain window (default 10s) + interrupt budget
        // (default 2s); stragglers are then hard-aborted at the
        // plan's force instant and force-settled logically in the
        // coordinator. Operators must keep drain + interrupt +
        // cleanup inside the external supervisor's termination
        // grace. The fetch-pool quiescence below keeps its own
        // 5s bound.
        let serve_drain = host
            .serve(
                listener,
                handler,
                shutdown_rx,
                std::time::Duration::from_millis(drain_config.total_ms()),
            )
            .await;
        // Connection cleanup is its own fact: a reap-cap timeout
        // leaves detached cleanup on this Tokio runtime even when
        // every engine exits cleanly, so it must reach the shutdown
        // outcome below. A serve error means cleanup state is
        // unknown — fail closed as incomplete, never as complete.
        let (
            drain_completed,
            drain_reaped,
            drain_aborted,
            connection_cleanup_complete,
            connection_cleanup_unfinished,
            connection_cleanup_failed,
        ) = match serve_drain {
            Ok(d) => (
                d.completed,
                d.reaped_while_serving,
                d.aborted,
                d.reap_complete,
                d.reap_unfinished,
                d.reap_failed,
            ),
            Err(_) => (0, 0, 0, false, 0, 0),
        };
        // M3-007-D: defensive ownership sweep. Every aborted connection's
        // CancelOnDrop guard already settled its binding during the
        // abort; anything still live here would be a leaked cancel path.
        // Settle it and count it SEPARATELY as swept invocations:
        // `drain.aborted` counts aborted CONNECTIONS, and adding
        // invocation bindings into it mixes units and can
        // double-count one straggler (connection + its invocation).
        // The report never hides an invocation and never shows a
        // phantom orphan.
        let mut swept_invocations: u64 = 0;
        for (id, _worker) in state.ownership.snapshot() {
            state.ownership.settle(id);
            swept_invocations += 1;
        }
        // Phase 3: final coordinator poll. If work is still
        // logically pending (stuck handler whose connection is
        // gone but whose worker has not acked), wait until the
        // plan's force instant before polling — the final poll
        // can never run before the coordinator deadline, because
        // both derive from the one trusted plan instant. Settled
        // drains do not wait. Physical units stay charged until
        // their worker ack.
        if state.health.drain_snapshot().logical_pending > 0 {
            if let Some(plan) = *plan_rx.borrow() {
                tokio::time::sleep_until(tokio::time::Instant::from_std(plan.force_at())).await;
            }
        }
        // Force-settle at the plan boundary before teardown; the
        // REPORTED drain facts are re-polled after teardown (see
        // snapshotBoundary), so this snapshot is not emitted.
        let _pre_teardown_drain = state.health.poll_drain();

        // M28-009-C: quiescence includes the outbound pool. Drain the
        // shared fetch pool within the shutdown budget (ADR-0031
        // 5s budget, q_capabilities::SHUTDOWN_BUDGET_MS); an app that
        // never fetched drains as an immediate no-op.
        let fetch_pool = fetch_stack::shared_pool();
        let fetch_pool_drained = fetch_pool
            .drain_shutdown(std::time::Duration::from_millis(5_000))
            .await
            .is_ok();

        // Engine teardown after connections drain — BOUNDED
        // independently of logical settlement (spec B3): taking
        // each engine mutex and joining its worker used to wait
        // without any deadline, so a worker stuck in
        // non-cooperative host work kept the process and the
        // shutdown report waiting indefinitely even though serve()
        // returned and logical settlement finished. Now the whole
        // teardown (mutex acquisition + worker join, fleet-wide)
        // shares one deadline; a worker not exited by then is
        // reported explicitly as incomplete teardown below, its
        // thread is detached (never re-joined by Drop), and its
        // physical charge is NOT released early. Logical timeout
        // is never equated with worker exit.
        {
            const ENGINE_TEARDOWN_BUDGET: std::time::Duration =
                std::time::Duration::from_secs(2);
            let teardown_deadline = Instant::now() + ENGINE_TEARDOWN_BUDGET;
            let mut incomplete_workers: Vec<usize> = Vec::new();
            let mut combined_stats = q_engine::EngineStats::default();
            for (worker_idx, eng) in state.engines.iter().enumerate() {
                // Bounded mutex acquisition: try_lock until the
                // shared teardown deadline, never lock() unbounded.
                let mut guard = None;
                loop {
                    match eng.try_lock() {
                        Ok(g) => {
                            guard = Some(g);
                            break;
                        }
                        Err(std::sync::TryLockError::Poisoned(p)) => {
                            guard = Some(p.into_inner());
                            break;
                        }
                        Err(std::sync::TryLockError::WouldBlock) => {
                            if Instant::now() >= teardown_deadline {
                                break;
                            }
                            std::thread::sleep(std::time::Duration::from_millis(2));
                        }
                    }
                }
                let Some(mut e) = guard else {
                    // Mutex still contended at the deadline: this
                    // worker's teardown is incomplete. Its stats
                    // are not snapshotted (no happens-before edge);
                    // the report says so via incompleteWorkers.
                    incomplete_workers.push(worker_idx);
                    continue;
                };
                if !e.shutdown_bounded(teardown_deadline) {
                    incomplete_workers.push(worker_idx);
                }
                // #1423 review hardening: stats are snapshotted AFTER
                // shutdown — WorkerShared counters are plain atomics
                // (readable without the worker thread), and the join
                // gives the happens-before edge, so the report
                // includes the shutdown-induced updates (cancellations,
                // task aborts, defers dropped at shutdown) that a
                // pre-shutdown snapshot would miss. For an incomplete
                // (detached) worker there is no join edge: its
                // snapshot is best-effort atomics at the deadline,
                // and engineTeardown.incompleteWorkers says so.
                let s = e.stats();
                combined_stats.invocations += s.invocations;
                combined_stats.policy_calls += s.policy_calls;
                combined_stats.handler_calls += s.handler_calls;
                combined_stats.immediate_results += s.immediate_results;
                combined_stats.promise_results += s.promise_results;
                combined_stats.promise_watches += s.promise_watches;
                combined_stats.job_queue_drains += s.job_queue_drains;
                combined_stats.settlement_scans += s.settlement_scans;
                combined_stats.timer_ops_started += s.timer_ops_started;
                combined_stats.timer_ops_completed += s.timer_ops_completed;
                combined_stats.postgres_ops_started += s.postgres_ops_started;
                combined_stats.postgres_ops_completed += s.postgres_ops_completed;
                combined_stats.pending_ops += s.pending_ops;
                combined_stats.native_tasks_started += s.native_tasks_started;
                combined_stats.native_tasks_alive += s.native_tasks_alive;
                combined_stats.native_tasks_completed += s.native_tasks_completed;
                combined_stats.native_tasks_aborted += s.native_tasks_aborted;
                combined_stats.scheduler_boundary_violations += s.scheduler_boundary_violations;
                combined_stats.queue_poisoned |= s.queue_poisoned;
                combined_stats.poison_events += s.poison_events;
                combined_stats.late_completions_dropped += s.late_completions_dropped;
                combined_stats.cancelled_invocations += s.cancelled_invocations;
                combined_stats.timeouts += s.timeouts;
                combined_stats.engine_failures += s.engine_failures;
                combined_stats.contract_violations += s.contract_violations;
                combined_stats.numeric_dispatches += s.numeric_dispatches;
                combined_stats.legacy_map_dispatches += s.legacy_map_dispatches;
                combined_stats.heap_used += s.heap_used;
                combined_stats.defers_admitted += s.defers_admitted;
                combined_stats.defers_rejected += s.defers_rejected;
                combined_stats.defer_drains += s.defer_drains;
                combined_stats.defers_drained += s.defers_drained;
                combined_stats.defer_drains_interrupted += s.defer_drains_interrupted;
                combined_stats.defers_dropped_at_shutdown += s.defers_dropped_at_shutdown;
            }
            // M3-007-A: the shutdown report carries the ownership
            // invariant — a graceful drain leaves ZERO live bindings
            // (no orphan invocation); registered/settled expose whether
            // every admission reached a terminal transition.
            let ownership = state.ownership.stats();
            let teardown_complete = incomplete_workers.is_empty();
            // Sampling boundary for the coordinator drain facts in
            // the report below: re-poll AFTER engine teardown, so
            // physicalLive / stuckGenerations / logicalPending
            // reflect worker acks that landed during teardown
            // instead of the pre-teardown snapshot. The report
            // names this boundary explicitly
            // (`drain.snapshotBoundary`); `shutdown.complete`
            // never presents pre-teardown numbers as final.
            let report_drain = state.health.poll_drain();
            let integrity_latch = state.health.integrity_latch();
            // Bounded shutdown covers EVERY incomplete kind:
            // logical settlement, engine teardown, and connection
            // cleanup are separate facts, and any one unfinished
            // forces the bounded exit below (runtime drop could
            // otherwise wait on a blocked cleanup worker even with
            // every engine exited). Logical pending is part of the
            // exit-0 predicate directly, not inferred from the
            // other facts.
            // ONE final replacement-teardown snapshot feeds
            // both the exit predicate and the report (Dot
            // P2): a build detaching between separate reads
            // cannot vanish from the predicate.
            state.health.reconcile_retired_joins();
            let replacement_teardown = state.health.replacement_teardown_snapshot();
            let retired_workers_unreaped = state.health.retired_workers_unreaped();
            let outcome = shutdown_outcome_from_final_snapshot(ShutdownFinalFacts {
                logical_pending: report_drain.logical_pending,
                engine_complete: teardown_complete,
                connection_cleanup_complete,
                connection_cleanup_unfinished,
                connection_cleanup_failed,
                replacement_teardown,
                retired_workers_unreaped,
            });
            let done = serde_json::json!({
                "level": if outcome.complete() { "info" } else { "warn" },
                "event": "shutdown.complete",
                "stats": combined_stats,
                "stageMetrics": state.metrics.snapshot(),
                "invocations": {
                    "pending": ownership.pending,
                    "registered": ownership.registered,
                    "settled": ownership.settled,
                },
                // M3-007-B/C/D + #1422: admissions refused after the drain
                // flip; in-flight connections completed within the
                // budget; stragglers force-aborted at expiry (their
                // invocations cancelled through ownership exactly once —
                // no orphan, by construction and by sweep); and
                // connection tasks reaped while still serving — every
                // admitted connection is accounted exactly once across
                // completed + aborted + reapedWhileServing.
                "drain": {
                    "refused": state.drain_gate.refused(),
                    "completed": drain_completed,
                    "aborted": drain_aborted,
                    "reapedWhileServing": drain_reaped,
                    // Invocation bindings settled by the defensive
                    // sweep — a different unit from aborted
                    // connections above, never added into it.
                    "sweptInvocations": swept_invocations,
                    // Packet 2 Phase 3 coordinator accounting:
                    // logical settlement vs physical charge are
                    // separate facts (spec B3).
                    "snapshotBoundary": "after-engine-teardown",
                    "coordinatorPhase": report_drain.phase.as_str(),
                    "logicalPending": report_drain.logical_pending,
                    "physicalLive": report_drain.physical_live,
                    "coordinatorCompleted": report_drain.completed,
                    "coordinatorAborted": report_drain.aborted,
                    "stuckGenerations": report_drain.stuck_generations,
                },
                "sharedIntegrity": integrity_latch.as_ref().map(|latch| serde_json::json!({
                    "epoch": latch.epoch,
                    "causes": latch.causes.iter().map(|c| c.as_str()).collect::<Vec<_>>(),
                    "causeGenerations": latch.cause_generations.iter().map(|c| serde_json::json!({
                        "scope": c.scope.as_str(),
                        "generation": c.generation,
                    })).collect::<Vec<_>>(),
                    "evidence": latch.evidence,
                    "affectedUnpublished": latch.affected_unpublished,
                    "queuedSettled": latch.queued_settled,
                })),
                // M3-008-C: refusals by their closed-set load-shed kind.
                "loadShed": state.load_shed.snapshot(),
                "fetchPool": {
                    "initialized": fetch_pool.is_initialized(),
                    "drained": fetch_pool_drained,
                },
                // Spec B3 bounded teardown: complete only if every
                // worker thread actually exited by the teardown
                // deadline. incompleteWorkers lists workers still
                // running (detached) or whose engine mutex stayed
                // contended — explicit incomplete state, never
                // silently equated with logical settlement, and
                // their physical charge stays on the books above.
                "engineTeardown": {
                    "complete": teardown_complete,
                    "incompleteWorkers": incomplete_workers,
                },
                // Replacement-build physical accounting (Dot P2):
                // unresolved builds keep shutdown incomplete;
                // detached units are unreaped builds still charged.
                "replacementBuilds": replacement_builds_report(
                    replacement_teardown,
                    retired_workers_unreaped,
                ),
                // Connection cleanup, separate from logical
                // settlement and engine exit: complete only when
                // every aborted connection task was joined before
                // the HTTP reap cap.
                "connectionCleanup": {
                    "complete": connection_cleanup_complete,
                    "unfinished": connection_cleanup_unfinished,
                    "failed": connection_cleanup_failed,
                },
                // Operator exit contract: exitCode 0 only when
                // shutdown is complete; EXIT_SHUTDOWN_INCOMPLETE
                // (4) when bounded-but-incomplete, so a supervisor
                // never reads a forced exit as graceful success.
                "shutdownOutcome": {
                    "complete": outcome.complete(),
                    "logicalPending": outcome.logical_pending,
                    "exitCode": outcome.exit_code(),
                },
            });
            // Bounded emit for every outcome from one absolute
            // report deadline: blocked stdout cannot delay exit.
            // For ANY incomplete kind (logical pending, detached
            // engine worker / contended engine mutex whose Drop
            // would join unbounded, connection cleanup blocked on
            // a Tokio worker) emit arms the single forced-exit
            // watchdog before writing and exits with
            // EXIT_SHUTDOWN_INCOMPLETE instead of unwinding into
            // runtime/engine Drop — it never returns here. Only a
            // complete outcome returns, to the bounded runtime
            // shutdown below.
            emit_shutdown_report(&done.to_string(), outcome);
        }
        0
    });
    // Bounded runtime shutdown even on the complete path: leftover
    // spawned tasks (signal/drain drivers) get a short grace, then
    // the runtime is dropped forcibly — process exit never waits
    // without bound on runtime teardown. (The incomplete path
    // never reaches here; it exits forcibly after its report.)
    rt.shutdown_timeout(std::time::Duration::from_secs(2));
    code
}

/// ADR-0045: derive a route's context construction plan from compiled
/// metadata. This is the STATIC mirror of the request-path
/// `needs_request_store` predicate in `serve` — every input is
/// route-static (schema-id presence ⇔ validated value presence, since a
/// validation failure rejects before invocation; policy/capabilities are
/// declarations). The worker additionally fails closed: a non-sentinel
/// slot always selects the generic constructor regardless of plan.
fn context_plan_for(
    route: &q_pack::RouteEntry,
    compiled: &q_router::CompiledRoute,
) -> q_engine::ContextPlan {
    let needs = compiled
        .plan
        .as_ref()
        .map(|p| p.field_needs)
        .unwrap_or_default();
    let body_prevalidated = needs.body
        && compiled.body_schema_id.is_some()
        && route.validation_strategy == q_pack::Strategy::Native;
    let needs_request_store = (needs.params && compiled.params_schema_id.is_none())
        || (needs.query && compiled.query_schema_id.is_none())
        || (needs.headers && compiled.headers_schema_id.is_none())
        || (needs.body && !body_prevalidated)
        || route.policy.is_some()
        || compiled.policy_id.is_some()
        || compiled.policy_handler_id.is_some()
        || route.capabilities.iter().any(|c| c == "full-request");
    if needs_request_store {
        return q_engine::ContextPlan::RequestBacked;
    }
    // Slotless: which prevalidated fields can appear in `pre`? Exactly the
    // declared schemas (body only when natively prevalidated).
    let has_params = compiled.params_schema_id.is_some();
    let has_query = compiled.query_schema_id.is_some();
    let has_headers = compiled.headers_schema_id.is_some();
    let has_body = body_prevalidated;
    if !has_params && !has_query && !has_headers && !has_body {
        q_engine::ContextPlan::Requestless
    } else if has_params && !has_query && !has_headers && !has_body {
        q_engine::ContextPlan::ValidatedParamsOnly
    } else {
        q_engine::ContextPlan::ValidatedFields
    }
}

#[cfg(test)]
mod detached_log_tests {
    use super::spawn_detached;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    #[test]
    fn blocked_detached_log_does_not_stall_caller() {
        // Shutdown driver logging: a writer blocked on an
        // undrained stdout pipe must not delay the caller past
        // the interrupt boundary.
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let (entered_tx, entered_rx) = mpsc::channel::<()>();
        let t0 = Instant::now();
        assert!(spawn_detached(move || {
            let _ = entered_tx.send(());
            let _ = release_rx.recv();
        }));
        assert!(t0.elapsed() < Duration::from_secs(1));
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let _ = release_tx.send(());
    }

    #[test]
    fn shutdown_watchdog_deadline_is_force_plus_cleanup_budget() {
        // The pre-armed watchdog must cover every bounded stage
        // after the force instant (reap 1s + fetch drain 5s +
        // teardown 2s + report 2s + runtime shutdown 2s + slack)
        // and no more: firing earlier could kill a shutdown that
        // would still complete legitimately.
        let config = q_capabilities::DrainConfig::new(10_000, 2_000);
        let plan = q_capabilities::ShutdownPlan::new(Instant::now(), config);
        assert_eq!(
            super::shutdown_watchdog_deadline(plan),
            plan.force_at() + super::SHUTDOWN_CLEANUP_BUDGET_AFTER_FORCE
        );
        assert_eq!(
            super::SHUTDOWN_CLEANUP_BUDGET_AFTER_FORCE,
            Duration::from_secs(13)
        );
    }

    #[test]
    fn unarmed_shutdown_watchdog_exits_incomplete_immediately() {
        // Astra P2: spawn failure (thread quota exhausted) must
        // fail closed with exit 4, never proceed best-effort
        // without the only starvation-proof shutdown bound.
        let mut exited = None;
        super::enforce_shutdown_watchdog(false, |code| exited = Some(code));
        assert_eq!(exited, Some(super::EXIT_SHUTDOWN_INCOMPLETE));
        let mut exited = None;
        super::enforce_shutdown_watchdog(true, |code| exited = Some(code));
        assert_eq!(exited, None, "armed watchdog proceeds with drain");
    }
}
