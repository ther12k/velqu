//! Spec B3 process-level shutdown contract: logical settlement,
//! engine exit, and connection cleanup are separate facts, and the
//! process exit is bounded for EITHER incomplete kind.
//!
//! Regression (Dot P2, #1453): the HTTP reap cap detached unfinished
//! connection cleanup on the same Tokio runtime without telling the
//! caller. With every engine exited cleanly, the forced-exit branch
//! was skipped and normal runtime drop could wait on the blocked
//! cleanup worker — full process shutdown was unbounded, and the
//! incomplete teardown still exited 0.
//!
//! This test re-executes itself as a child process: the child exits
//! a healthy engine cleanly, then leaves connection cleanup
//! deliberately unfinished (30s blocked drop) past the reap cap, and
//! applies the same `ShutdownOutcome` policy `run()` uses. The
//! parent asserts the child process exits bounded with
//! `EXIT_SHUTDOWN_INCOMPLETE`, not 0 and not after the cleanup.

use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use velqu_runtime::{ShutdownOutcome, EXIT_SHUTDOWN_INCOMPLETE};

const CHILD_ENV: &str = "VELQU_SHUTDOWN_EXIT_CHILD";
const BLOCKED_STDOUT_CHILD_ENV: &str = "VELQU_SHUTDOWN_BLOCKED_STDOUT_CHILD";

#[test]
fn exit_contract_mapping() {
    let complete = ShutdownOutcome {
        logical_pending: 0,
        engine_complete: true,
        connection_cleanup_complete: true,
        connection_cleanup_unfinished: 0,
        connection_cleanup_failed: 0,
        replacement_builds_unresolved: 0,
        detached_replacement_builds: 0,
        retired_workers_unreaped: 0,
    };
    assert!(complete.complete());
    assert_eq!(complete.exit_code(), 0, "only complete shutdown exits 0");

    for outcome in [
        ShutdownOutcome {
            logical_pending: 0,
            engine_complete: false,
            connection_cleanup_complete: true,
            connection_cleanup_unfinished: 0,
            connection_cleanup_failed: 0,
            replacement_builds_unresolved: 0,
            detached_replacement_builds: 0,
            retired_workers_unreaped: 0,
        },
        ShutdownOutcome {
            logical_pending: 0,
            engine_complete: true,
            connection_cleanup_complete: false,
            connection_cleanup_unfinished: 1,
            connection_cleanup_failed: 0,
            replacement_builds_unresolved: 0,
            detached_replacement_builds: 0,
            retired_workers_unreaped: 0,
        },
        ShutdownOutcome {
            logical_pending: 0,
            engine_complete: false,
            connection_cleanup_complete: false,
            connection_cleanup_unfinished: 2,
            connection_cleanup_failed: 0,
            replacement_builds_unresolved: 0,
            detached_replacement_builds: 0,
            retired_workers_unreaped: 0,
        },
        // Logical pending alone blocks exit 0, even with every
        // engine exited and every connection task joined.
        ShutdownOutcome {
            logical_pending: 1,
            engine_complete: true,
            connection_cleanup_complete: true,
            connection_cleanup_unfinished: 0,
            connection_cleanup_failed: 0,
            replacement_builds_unresolved: 0,
            detached_replacement_builds: 0,
            retired_workers_unreaped: 0,
        },
        // Abnormally failed cleanup blocks exit 0.
        ShutdownOutcome {
            logical_pending: 0,
            engine_complete: true,
            connection_cleanup_complete: false,
            connection_cleanup_unfinished: 0,
            connection_cleanup_failed: 1,
            replacement_builds_unresolved: 0,
            detached_replacement_builds: 0,
            retired_workers_unreaped: 0,
        },
        // Unresolved replacement build alone blocks exit 0.
        ShutdownOutcome {
            logical_pending: 0,
            engine_complete: true,
            connection_cleanup_complete: true,
            connection_cleanup_unfinished: 0,
            connection_cleanup_failed: 0,
            replacement_builds_unresolved: 1,
            detached_replacement_builds: 0,
            retired_workers_unreaped: 0,
        },
        // Detached (unreaped) replacement build alone blocks
        // exit 0, even with every other predicate true (Dot
        // P2: detach-before-report must not read graceful).
        ShutdownOutcome {
            logical_pending: 0,
            engine_complete: true,
            connection_cleanup_complete: true,
            connection_cleanup_unfinished: 0,
            connection_cleanup_failed: 0,
            replacement_builds_unresolved: 0,
            detached_replacement_builds: 1,
            retired_workers_unreaped: 0,
        },
        // Retired predecessor without join proof alone blocks
        // exit 0 (Dot P2).
        ShutdownOutcome {
            logical_pending: 0,
            engine_complete: true,
            connection_cleanup_complete: true,
            connection_cleanup_unfinished: 0,
            connection_cleanup_failed: 0,
            replacement_builds_unresolved: 0,
            detached_replacement_builds: 0,
            retired_workers_unreaped: 1,
        },
        // Inconsistent snapshot fails closed: cleanup claimed
        // complete while tasks remain unfinished.
        ShutdownOutcome {
            logical_pending: 0,
            engine_complete: true,
            connection_cleanup_complete: true,
            connection_cleanup_unfinished: 1,
            connection_cleanup_failed: 0,
            replacement_builds_unresolved: 0,
            detached_replacement_builds: 0,
            retired_workers_unreaped: 0,
        },
    ] {
        assert!(!outcome.complete());
        assert_eq!(
            outcome.exit_code(),
            EXIT_SHUTDOWN_INCOMPLETE,
            "either incomplete kind exits {EXIT_SHUTDOWN_INCOMPLETE}, never 0: {outcome:?}"
        );
    }
    assert_ne!(EXIT_SHUTDOWN_INCOMPLETE, 0);
    assert_ne!(
        EXIT_SHUTDOWN_INCOMPLETE, 2,
        "distinct from startup rejection"
    );
    assert_ne!(
        EXIT_SHUTDOWN_INCOMPLETE, 3,
        "distinct from bundle-load failure"
    );
}

const TEARDOWN_SNAPSHOT_CHILD_ENV: &str = "VELQU_SHUTDOWN_TEARDOWN_SNAPSHOT_CHILD";

/// Dot P3 (#1454): process-level teardown wiring — the SAME
/// final replacement-teardown snapshot (real coordinator
/// detached build + real retired-unreaped predecessor, not
/// pre-filled counts) drives the outcome fields, the report
/// fragment, and exit 4. Bypassing the snapshot wiring in
/// `run()` helpers would fail this child.
#[test]
fn final_teardown_snapshot_drives_report_and_exit_4() {
    if std::env::var_os(TEARDOWN_SNAPSHOT_CHILD_ENV).is_some() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("child runtime");
        let outcome = rt.block_on(async {
            let spawn = || {
                q_engine_quickjs::QuickJsEngine::spawn(
                    q_engine_quickjs::QuickJsConfig::default(),
                    tokio::runtime::Handle::current(),
                    Arc::new(q_engine_quickjs::IdentityMapper),
                )
            };
            let old = spawn();
            let fresh = spawn();
            // Retired predecessor generation 0, still resident
            // (old engine alive, never joined).
            let health = velqu_runtime::serve::MultiEngineHealth::new(vec![old.health()], 4);
            health.install_replacement_health(0, 1, fresh.health());
            // Real detached replacement build in a coordinator.
            let coordinator = q_capabilities::AdmissionCoordinator::with_configs(
                1,
                4,
                q_capabilities::DrainConfig::default(),
                q_capabilities::RestartConfig::default(),
            );
            coordinator.quarantine(0);
            let ticket = coordinator.begin_replacement(0).expect("begin build");
            coordinator
                .fail_replacement_detached(ticket)
                .expect("detach build");
            // ONE final snapshot, exactly as run() samples it.
            health.reconcile_retired_joins();
            let snapshot = coordinator.replacement_teardown_snapshot();
            let retired = health.retired_workers_unreaped();
            assert_eq!(snapshot.detached_builds, 1);
            assert_eq!(retired, 1);
            let outcome = velqu_runtime::shutdown_outcome_from_final_snapshot(
                velqu_runtime::ShutdownFinalFacts {
                    logical_pending: 0,
                    engine_complete: true,
                    connection_cleanup_complete: true,
                    connection_cleanup_unfinished: 0,
                    connection_cleanup_failed: 0,
                    replacement_teardown: snapshot,
                    retired_workers_unreaped: retired,
                },
            );
            let report = serde_json::json!({
                "event": "shutdown.complete",
                "replacementBuilds": velqu_runtime::replacement_builds_report(snapshot, retired),
                "shutdownOutcome": {
                    "complete": outcome.complete(),
                    "exitCode": outcome.exit_code(),
                },
            })
            .to_string();
            velqu_runtime::emit_shutdown_report(&report, outcome);
            // Engines intentionally left resident: exit must be
            // forced by the outcome, not by clean teardown.
            std::mem::forget((old, fresh, health));
            outcome
        });
        std::process::exit(outcome.exit_code());
    }
    let exe = std::env::current_exe().expect("current exe");
    let started = Instant::now();
    let mut child = Command::new(&exe)
        .args([
            "--exact",
            "final_teardown_snapshot_drives_report_and_exit_4",
            "--nocapture",
        ])
        .env(TEARDOWN_SNAPSHOT_CHILD_ENV, "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn child");
    let bound = Duration::from_secs(15);
    let status = loop {
        match child.try_wait().expect("poll child") {
            Some(status) => break status,
            None => {
                if started.elapsed() > bound {
                    let _ = child.kill();
                    panic!("teardown-snapshot child exceeded {bound:?}");
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    };
    let mut stdout = String::new();
    if let Some(mut pipe) = child.stdout.take() {
        let _ = pipe.read_to_string(&mut stdout);
    }
    assert_eq!(
        status.code(),
        Some(EXIT_SHUTDOWN_INCOMPLETE),
        "detached build + retired unreaped exits 4; stdout: {stdout}"
    );
    assert!(
        stdout.contains("\"detachedBuilds\":1"),
        "report carries snapshot detached count: {stdout}"
    );
    assert!(
        stdout.contains("\"retiredWorkersUnreaped\":1"),
        "report carries retired-unreaped count: {stdout}"
    );
    assert!(
        stdout.contains("\"exitCode\":4"),
        "report exit code matches process exit: {stdout}"
    );
}

struct BlockedCleanupGuard;
impl Drop for BlockedCleanupGuard {
    fn drop(&mut self) {
        // Deliberately unfinished connection cleanup: synchronous
        // block far beyond force deadline + reap cap + any runtime
        // drop grace. If process shutdown waited on this, the
        // parent-side bound below would blow.
        std::thread::sleep(Duration::from_secs(30));
    }
}

fn child_scenario() -> ! {
    use q_engine::Engine as _;
    use q_http::{HttpHost, Limits, PlainResponse};
    use tokio::io::AsyncWriteExt;
    use tokio::net::{TcpListener, TcpStream};
    use tokio::sync::watch;

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .expect("child runtime");
    let outcome = rt.block_on(async {
        // Clean engine exit: healthy worker, bounded teardown
        // completes — engine_complete is genuinely true here.
        let mut engine = q_engine_quickjs::QuickJsEngine::spawn(
            q_engine_quickjs::QuickJsConfig::default(),
            tokio::runtime::Handle::current(),
            Arc::new(q_engine_quickjs::IdentityMapper),
        );
        let engine_complete = engine.shutdown_bounded(Instant::now() + Duration::from_secs(5));
        assert!(engine_complete, "healthy engine exits cleanly");
        drop(engine);

        // Unfinished connection cleanup: handler guard blocks 30s
        // in Drop when the straggler is force-aborted.
        let host = HttpHost::new(Limits::default());
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local addr");
        let (shutdown_tx, shutdown_rx) = watch::channel(None::<Instant>);
        let started = Arc::new(AtomicUsize::new(0));
        let handler = {
            let started = Arc::clone(&started);
            move |_req: q_http::NativeRequest| {
                let started = Arc::clone(&started);
                async move {
                    started.fetch_add(1, Ordering::SeqCst);
                    let _guard = BlockedCleanupGuard;
                    std::future::pending::<()>().await;
                    (
                        Ok(PlainResponse {
                            status: 200,
                            headers: vec![],
                            body: b"{}".to_vec(),
                            head_only: false,
                        }),
                        "shutdown-exit-test".to_string(),
                        "shutdown-exit-test",
                    )
                }
            }
        };
        let serve = tokio::spawn(async move {
            host.serve(listener, handler, shutdown_rx, Duration::from_secs(10))
                .await
        });
        let mut sock = TcpStream::connect(addr).await.expect("connect");
        sock.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await
            .expect("write request");
        let deadline = Instant::now() + Duration::from_secs(5);
        while started.load(Ordering::SeqCst) < 1 {
            assert!(Instant::now() < deadline, "handler did not start");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        shutdown_tx
            .send(Some(Instant::now() + Duration::from_millis(300)))
            .expect("publish force deadline");
        let drain = serve.await.expect("join serve").expect("serve ok");
        assert_eq!(drain.aborted, 1);
        assert!(
            !drain.reap_complete && drain.reap_unfinished == 1,
            "unfinished cleanup is explicit: {drain:?}"
        );
        ShutdownOutcome {
            logical_pending: 0,
            engine_complete,
            connection_cleanup_complete: drain.reap_complete,
            connection_cleanup_unfinished: drain.reap_unfinished,
            connection_cleanup_failed: drain.reap_failed,
            replacement_builds_unresolved: 0,
            detached_replacement_builds: 0,
            retired_workers_unreaped: 0,
        }
    });
    // Same report + policy as run(): watchdog-armed emit, then
    // forced exit for either incomplete kind instead of dropping
    // the runtime (which would wait on the blocked cleanup worker).
    let report = serde_json::json!({
        "event": "shutdown.complete",
        "engineTeardown": { "complete": outcome.engine_complete },
        "connectionCleanup": {
            "complete": outcome.connection_cleanup_complete,
            "unfinished": outcome.connection_cleanup_unfinished,
        },
        "shutdownOutcome": {
            "complete": outcome.complete(),
            "exitCode": outcome.exit_code(),
        },
    })
    .to_string();
    velqu_runtime::emit_shutdown_report(&report, outcome);
    std::process::exit(outcome.exit_code());
}

#[test]
fn clean_engine_exit_with_unfinished_cleanup_exits_bounded_nonzero() {
    if std::env::var_os(CHILD_ENV).is_some() {
        child_scenario();
    }
    let exe = std::env::current_exe().expect("current exe");
    let started = Instant::now();
    let mut child = Command::new(exe)
        .args([
            "--exact",
            "clean_engine_exit_with_unfinished_cleanup_exits_bounded_nonzero",
            "--nocapture",
        ])
        .env(CHILD_ENV, "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn child");
    // Cleanup blocks 30s in the child; bounded shutdown must exit
    // far sooner (force 300ms + reap cap 1s + engine teardown).
    let bound = Duration::from_secs(15);
    let status = loop {
        match child.try_wait().expect("poll child") {
            Some(status) => break status,
            None => {
                if started.elapsed() > bound {
                    let _ = child.kill();
                    panic!(
                        "child process shutdown exceeded {bound:?} — runtime drop \
                         waited on unfinished connection cleanup"
                    );
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    };
    let elapsed = started.elapsed();
    let mut stdout = String::new();
    if let Some(mut pipe) = child.stdout.take() {
        let _ = pipe.read_to_string(&mut stdout);
    }
    assert_eq!(
        status.code(),
        Some(EXIT_SHUTDOWN_INCOMPLETE),
        "clean engine + unfinished cleanup exits {EXIT_SHUTDOWN_INCOMPLETE}, \
         not graceful 0; stdout: {stdout}"
    );
    assert!(
        elapsed < bound,
        "process exit bounded well before the 30s cleanup: {elapsed:?}"
    );
    assert!(
        stdout.contains("\"engineTeardown\":{\"complete\":true}"),
        "engine exit reported complete separately: {stdout}"
    );
    assert!(
        stdout.contains("\"connectionCleanup\":{\"complete\":false,\"unfinished\":1}"),
        "connection cleanup reported incomplete separately: {stdout}"
    );
}

/// Regression (Astra P2, #1453): forced exit must not depend on
/// stdout being read. The child emits an oversized report into a
/// pipe nobody drains; the report write blocks once the pipe
/// fills, and only the watchdog armed before the write can exit
/// the process (code 4, within the report grace).
#[test]
fn incomplete_shutdown_exits_bounded_with_blocked_stdout() {
    if std::env::var_os(BLOCKED_STDOUT_CHILD_ENV).is_some() {
        let outcome = ShutdownOutcome {
            logical_pending: 0,
            engine_complete: false,
            connection_cleanup_complete: true,
            connection_cleanup_unfinished: 0,
            connection_cleanup_failed: 0,
            replacement_builds_unresolved: 0,
            detached_replacement_builds: 0,
            retired_workers_unreaped: 0,
        };
        // Far larger than any pipe buffer: println! blocks partway
        // because the parent deliberately never reads stdout.
        let report = serde_json::json!({
            "event": "shutdown.complete",
            "padding": "x".repeat(4 * 1024 * 1024),
        })
        .to_string();
        velqu_runtime::emit_shutdown_report(&report, outcome);
        std::process::exit(0); // unreachable if the policy holds
    }
    let exe = std::env::current_exe().expect("current exe");
    let started = Instant::now();
    let mut child = Command::new(exe)
        .args([
            "--exact",
            "incomplete_shutdown_exits_bounded_with_blocked_stdout",
            "--nocapture",
        ])
        .env(BLOCKED_STDOUT_CHILD_ENV, "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn child");
    // Deliberately do NOT read child.stdout: the pipe fills and
    // the child's report write blocks; exit must come from the
    // watchdog, bounded by the report grace plus slack.
    let bound = Duration::from_secs(15);
    let status = loop {
        match child.try_wait().expect("poll child") {
            Some(status) => break status,
            None => {
                if started.elapsed() > bound {
                    let _ = child.kill();
                    panic!(
                        "child with blocked stdout exceeded {bound:?} — \
                         forced exit depended on stdout being read"
                    );
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    };
    let elapsed = started.elapsed();
    drop(child.stdout.take());
    drop(child.stderr.take());
    assert_eq!(
        status.code(),
        Some(EXIT_SHUTDOWN_INCOMPLETE),
        "blocked-stdout incomplete shutdown exits {EXIT_SHUTDOWN_INCOMPLETE}"
    );
    assert!(
        elapsed < bound,
        "watchdog exit bounded despite blocked stdout: {elapsed:?}"
    );
}

const COMPLETE_BLOCKED_STDOUT_CHILD_ENV: &str = "VELQU_SHUTDOWN_COMPLETE_BLOCKED_STDOUT_CHILD";

/// Regression (Dot P2, #1453): complete reporting was a
/// synchronous print before the bounded runtime shutdown, so an
/// undrained stdout could block a fully complete shutdown
/// forever before exit 0. Complete reporting is now best-effort
/// under the same independent report deadline: the child emits
/// an oversized report into a pipe nobody drains and must still
/// exit 0 boundedly (code 0 attests shutdown completeness, not
/// report delivery).
#[test]
fn complete_shutdown_exits_bounded_with_blocked_stdout() {
    if std::env::var_os(COMPLETE_BLOCKED_STDOUT_CHILD_ENV).is_some() {
        let outcome = ShutdownOutcome {
            logical_pending: 0,
            engine_complete: true,
            connection_cleanup_complete: true,
            connection_cleanup_unfinished: 0,
            connection_cleanup_failed: 0,
            replacement_builds_unresolved: 0,
            detached_replacement_builds: 0,
            retired_workers_unreaped: 0,
        };
        assert!(outcome.complete());
        let report = serde_json::json!({
            "event": "shutdown.complete",
            "padding": "x".repeat(4 * 1024 * 1024),
        })
        .to_string();
        velqu_runtime::emit_shutdown_report(&report, outcome);
        std::process::exit(outcome.exit_code());
    }
    let exe = std::env::current_exe().expect("current exe");
    let started = Instant::now();
    let mut child = Command::new(exe)
        .args([
            "--exact",
            "complete_shutdown_exits_bounded_with_blocked_stdout",
            "--nocapture",
        ])
        .env(COMPLETE_BLOCKED_STDOUT_CHILD_ENV, "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn child");
    // Deliberately do NOT read child.stdout: the pipe fills and
    // the report write blocks; emit must return at its deadline.
    let bound = Duration::from_secs(15);
    let status = loop {
        match child.try_wait().expect("poll child") {
            Some(status) => break status,
            None => {
                if started.elapsed() > bound {
                    let _ = child.kill();
                    panic!(
                        "complete shutdown with blocked stdout exceeded {bound:?} — \
                         complete reporting was not bounded"
                    );
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    };
    let elapsed = started.elapsed();
    drop(child.stdout.take());
    drop(child.stderr.take());
    assert_eq!(
        status.code(),
        Some(0),
        "complete shutdown exits 0 even when the report is truncated"
    );
    assert!(
        elapsed < bound,
        "complete emit bounded despite blocked stdout: {elapsed:?}"
    );
}

const STARTUP_BLOCKED_STDOUT_CHILD_ENV: &str = "VELQU_STARTUP_BLOCKED_STDOUT_CHILD";

/// Regression (Astra P2, #1453): the startup `ready` line is
/// emitted after the signal task is registered. A blocking
/// `println!` there stalls the main future before `serve()` on
/// an undrained stdout pipe — the shutdown plan is published
/// but never acted on, and no watchdog exists yet. The ready
/// line now goes through the detached log helper: the child
/// emits an oversized line into a pipe nobody drains and must
/// return/exit boundedly instead of blocking in the write.
#[test]
fn startup_ready_line_detached_with_blocked_stdout() {
    if std::env::var_os(STARTUP_BLOCKED_STDOUT_CHILD_ENV).is_some() {
        velqu_runtime::log_json_detached(serde_json::json!({
            "event": "ready",
            "padding": "x".repeat(4 * 1024 * 1024),
        }));
        std::process::exit(0);
    }
    let exe = std::env::current_exe().expect("current exe");
    let started = Instant::now();
    let mut child = Command::new(exe)
        .args([
            "--exact",
            "startup_ready_line_detached_with_blocked_stdout",
            "--nocapture",
        ])
        .env(STARTUP_BLOCKED_STDOUT_CHILD_ENV, "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn child");
    // Deliberately do NOT read child.stdout.
    let bound = Duration::from_secs(15);
    let status = loop {
        match child.try_wait().expect("poll child") {
            Some(status) => break status,
            None => {
                if started.elapsed() > bound {
                    let _ = child.kill();
                    panic!(
                        "startup ready line with blocked stdout exceeded {bound:?} — \
                         the emit blocked the caller"
                    );
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    };
    drop(child.stdout.take());
    drop(child.stderr.take());
    assert_eq!(status.code(), Some(0));
    assert!(
        started.elapsed() < bound,
        "detached ready emit bounded despite blocked stdout: {:?}",
        started.elapsed()
    );
}

const SIGNAL_SPAWN_FAILURE_CHILD_ENV: &str = "VELQU_SIGNAL_SPAWN_FAILURE_CHILD";
const SIGNAL_SPAWN_FAILURE_FILE_CHILD_ENV: &str = "VELQU_SIGNAL_SPAWN_FAILURE_FILE_CHILD";

/// Regression (Astra/Dot P2, #1453): signal-thread spawn
/// failure rejects startup with exit 2, but SIGTERM/SIGINT are
/// already blocked and no consumer/watchdog exists — any
/// stderr diagnostic could block before exit 2 forever: a full
/// undrained pipe stalls a blocking write, and `O_NONBLOCK`
/// does not make regular-file writes (stalled log storage)
/// nonblocking. The rejection therefore does no stderr I/O.
/// Child 1: fill its stderr pipe completely, then run the
/// exact rejection path `run()` uses; parent never drains and
/// asserts bounded exit 2. Child 2: stderr is a regular file;
/// parent asserts exit 2 and the file stayed empty, proving
/// no write was attempted on that fd type either.
#[cfg(unix)]
#[test]
fn signal_thread_spawn_failure_rejects_bounded_with_full_stderr_pipe() {
    if std::env::var_os(SIGNAL_SPAWN_FAILURE_FILE_CHILD_ENV).is_some() {
        std::process::exit(velqu_runtime::reject_startup_without_signal_thread());
    }
    if std::env::var_os(SIGNAL_SPAWN_FAILURE_CHILD_ENV).is_some() {
        // SAFETY: fcntl/write on fd 2 in the child only.
        unsafe {
            let flags = libc::fcntl(libc::STDERR_FILENO, libc::F_GETFL);
            assert!(flags >= 0, "F_GETFL stderr");
            assert_eq!(
                libc::fcntl(libc::STDERR_FILENO, libc::F_SETFL, flags | libc::O_NONBLOCK),
                0,
                "F_SETFL O_NONBLOCK stderr"
            );
            let chunk = [b'x'; 65536];
            loop {
                let n = libc::write(
                    libc::STDERR_FILENO,
                    chunk.as_ptr().cast::<libc::c_void>(),
                    chunk.len(),
                );
                if n <= 0 {
                    break; // EAGAIN: pipe is full.
                }
            }
            assert_eq!(
                libc::fcntl(libc::STDERR_FILENO, libc::F_SETFL, flags),
                0,
                "restore blocking stderr"
            );
        }
        std::process::exit(velqu_runtime::reject_startup_without_signal_thread());
    }
    let exe = std::env::current_exe().expect("current exe");
    let started = Instant::now();
    let mut child = Command::new(&exe)
        .args([
            "--exact",
            "signal_thread_spawn_failure_rejects_bounded_with_full_stderr_pipe",
            "--nocapture",
        ])
        .env(SIGNAL_SPAWN_FAILURE_CHILD_ENV, "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn child");
    // Deliberately do NOT read child.stderr: the pipe stays full.
    let bound = Duration::from_secs(15);
    let status = loop {
        match child.try_wait().expect("poll child") {
            Some(status) => break status,
            None => {
                if started.elapsed() > bound {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!(
                        "spawn-failure rejection with full stderr pipe exceeded {bound:?} — \
                         the diagnostic blocked before exit 2"
                    );
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    };
    drop(child.stdout.take());
    drop(child.stderr.take());
    assert_eq!(
        status.code(),
        Some(2),
        "spawn failure rejects startup with exit 2"
    );
    assert!(
        started.elapsed() < bound,
        "rejection bounded despite full stderr pipe: {:?}",
        started.elapsed()
    );

    // Regular-file stderr: O_NONBLOCK would not protect a
    // write here, so the rejection must not write at all.
    // The log lives in an exclusively created private temp
    // directory (RAII-removed) and is created with
    // `create_new`: a pre-existing entry at a guessed shared
    // path is never truncated, read, or deleted.
    let mut log = ExclusiveTempLog::create();
    let stderr = log.file.try_clone().expect("clone stderr log handle");
    let started = Instant::now();
    let mut child = Command::new(&exe)
        .args([
            "--exact",
            "signal_thread_spawn_failure_rejects_bounded_with_full_stderr_pipe",
            "--nocapture",
        ])
        .env(SIGNAL_SPAWN_FAILURE_FILE_CHILD_ENV, "1")
        .stdout(Stdio::null())
        .stderr(stderr)
        .spawn()
        .expect("spawn file-stderr child");
    let status = loop {
        match child.try_wait().expect("poll file-stderr child") {
            Some(status) => break status,
            None => {
                if started.elapsed() > bound {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!("spawn-failure rejection with regular-file stderr exceeded {bound:?}");
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    };
    assert_eq!(
        status.code(),
        Some(2),
        "spawn failure rejects startup with exit 2 (regular-file stderr)"
    );
    // Read back through the same handle that was exclusively
    // created — never reopen a path.
    use std::io::Seek;
    log.file
        .seek(std::io::SeekFrom::Start(0))
        .expect("seek log");
    let mut written = Vec::new();
    log.file.read_to_end(&mut written).expect("read stderr log");
    assert!(
        written.is_empty(),
        "rejection must not write to stderr at all, wrote {} bytes",
        written.len()
    );
}

/// RAII-owned exclusively created temp log: a private
/// directory claimed with `create_dir` (fails if the name is
/// taken, retried with a fresh name) containing a file claimed
/// with `create_new`. Nothing pre-existing is truncated, read,
/// or removed; drop removes only what this guard created.
struct ExclusiveTempLog {
    dir: std::path::PathBuf,
    path: std::path::PathBuf,
    file: std::fs::File,
}

impl ExclusiveTempLog {
    fn create() -> Self {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        for _ in 0..100 {
            let unique = format!(
                "velqu-signal-spawn-failure-{}-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0)
            );
            let dir = std::env::temp_dir().join(unique);
            // Atomic private mode at creation (unix): no window
            // where the directory exists with default permissions,
            // and no ignored chmod failure.
            let mut builder = std::fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            match builder.create(&dir) {
                Ok(()) => {
                    // Cleanup guard armed before the file is
                    // opened: any failure below removes the
                    // directory this guard claimed.
                    struct DirCleanup<'a>(&'a std::path::Path);
                    impl Drop for DirCleanup<'_> {
                        fn drop(&mut self) {
                            let _ = std::fs::remove_dir(self.0);
                        }
                    }
                    let cleanup = DirCleanup(&dir);
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        let mode = std::fs::metadata(&dir)
                            .expect("stat private temp dir")
                            .permissions()
                            .mode()
                            & 0o777;
                        assert_eq!(mode, 0o700, "temp dir created private atomically");
                    }
                    let path = dir.join("stderr.log");
                    let file = std::fs::OpenOptions::new()
                        .read(true)
                        .write(true)
                        .create_new(true)
                        .open(&path)
                        .expect("exclusively create stderr log file");
                    std::mem::forget(cleanup);
                    return Self { dir, path, file };
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => panic!("create private temp dir: {e}"),
            }
        }
        panic!("could not claim an exclusive temp directory");
    }
}

impl Drop for ExclusiveTempLog {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
        let _ = std::fs::remove_dir(&self.dir);
    }
}

/// RAII child guard: any panic/assertion path after spawn kills
/// and reaps the child instead of leaking a live process.
struct ChildGuard(std::process::Child);

impl std::ops::Deref for ChildGuard {
    type Target = std::process::Child;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::DerefMut for ChildGuard {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(None)) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

const STARVED_RUNTIME_CHILD_ENV: &str = "VELQU_SHUTDOWN_STARVED_RUNTIME_CHILD";

/// Regression (Astra P2, #1453): every Tokio worker stuck before
/// the force boundary means the host abort timer is never
/// processed and the reap-cap thread (spawned after the abort)
/// never exists. The process watchdog pre-armed at signal time
/// on an OS thread must still exit the process incomplete at
/// the total cleanup bound. Child: arm the watchdog for a plan
/// whose force instant is already past (deadline ~300ms out),
/// then block the main thread synchronously for 30s — no timer,
/// abort, or report path can run. Parent asserts bounded exit
/// with EXIT_SHUTDOWN_INCOMPLETE.
#[test]
fn prearmed_watchdog_exits_starved_process_bounded() {
    if std::env::var_os(STARVED_RUNTIME_CHILD_ENV).is_some() {
        let config = q_capabilities::DrainConfig::new(0, 0);
        // force_at = started_at; watchdog deadline is
        // force_at + 13s, so start the plan 12.7s in the past
        // to bring the deadline ~300ms out.
        let plan = q_capabilities::ShutdownPlan::new(
            Instant::now() - Duration::from_millis(12_700),
            config,
        );
        assert!(
            velqu_runtime::arm_shutdown_watchdog(plan),
            "watchdog thread spawns"
        );
        std::thread::sleep(Duration::from_secs(30));
        std::process::exit(0);
    }
    let exe = std::env::current_exe().expect("current exe");
    let started = Instant::now();
    let mut child = Command::new(exe)
        .args([
            "--exact",
            "prearmed_watchdog_exits_starved_process_bounded",
            "--nocapture",
        ])
        .env(STARVED_RUNTIME_CHILD_ENV, "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn child");
    let bound = Duration::from_secs(10);
    let status = loop {
        match child.try_wait().expect("poll child") {
            Some(status) => break status,
            None => {
                if started.elapsed() > bound {
                    let _ = child.kill();
                    panic!("starved process exceeded {bound:?} — pre-armed watchdog did not fire");
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    };
    drop(child.stdout.take());
    drop(child.stderr.take());
    assert_eq!(
        status.code(),
        Some(EXIT_SHUTDOWN_INCOMPLETE),
        "watchdog exit is incomplete, never 0"
    );
    assert!(
        started.elapsed() < bound,
        "watchdog bounded the starved process: {:?}",
        started.elapsed()
    );
}

const STARVED_SIGNAL_CHILD_ENV: &str = "VELQU_SHUTDOWN_STARVED_SIGNAL_CHILD";

/// Regression (Dot P2, #1453): the watchdog must arm even when
/// the Tokio pool is starved BEFORE SIGTERM arrives and the
/// drain lock is contended. Parent blocks signals pre-exec (mask
/// preserved across exec, harness threads inherit it — blocking
/// inside the test thread alone would leave the libtest main
/// thread unblocked and default-killable) and waits for the
/// child's readiness handshake. Child mirrors production
/// ordering: spawn the dedicated sigwait thread whose
/// callback arms the watchdog FIRST and then blocks forever
/// (contended coordinator lock), and block the main thread
/// (starved runtime — nothing else can run). Parent sends
/// SIGTERM and asserts bounded exit EXIT_SHUTDOWN_INCOMPLETE:
/// proof the signal was consumed and the watchdog armed without
/// any Tokio task being scheduled.
#[cfg(unix)]
#[test]
fn signal_thread_arms_watchdog_under_starvation() {
    if std::env::var_os(STARVED_SIGNAL_CHILD_ENV).is_some() {
        velqu_runtime::block_shutdown_signals();
        let spawned = velqu_runtime::spawn_shutdown_signal_thread(|| {
            // Backdated plan compresses force+13s to ~300ms,
            // same trick as the pre-armed watchdog test.
            let plan = q_capabilities::ShutdownPlan::new(
                Instant::now() - Duration::from_millis(12_700),
                q_capabilities::DrainConfig::new(0, 0),
            );
            assert!(velqu_runtime::arm_shutdown_watchdog(plan));
            // Contended drain lock: never returns.
            std::thread::sleep(Duration::from_secs(30));
        });
        assert!(spawned, "signal thread spawns");
        // Readiness handshake: parent must not SIGTERM until the
        // sigwait thread exists (mask already blocked pre-exec).
        use std::io::Write;
        println!("VELQU_SIGNAL_CHILD_READY");
        std::io::stdout().flush().expect("flush readiness");
        // Starved runtime: main thread never runs shutdown work.
        std::thread::sleep(Duration::from_secs(30));
        std::process::exit(0);
    }
    let exe = std::env::current_exe().expect("current exe");
    let started = Instant::now();
    let mut command = Command::new(exe);
    command
        .args([
            "--exact",
            "signal_thread_arms_watchdog_under_starvation",
            "--nocapture",
        ])
        .env(STARVED_SIGNAL_CHILD_ENV, "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // Block SIGTERM/SIGINT in the child BEFORE exec: the mask is
    // preserved across exec, so the libtest harness main thread
    // and every thread it spawns inherit it. Blocking only from
    // inside the test function is thread-local — the harness
    // main thread stays unblocked and a process-directed SIGTERM
    // would default-kill the child instead of reaching sigwait.
    // SAFETY: the pre_exec closure runs in the forked child
    // before exec; sigemptyset/sigaddset/sigprocmask are
    // async-signal-safe and touch only stack data.
    unsafe {
        use std::os::unix::process::CommandExt;
        command.pre_exec(|| {
            let mut set: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            libc::sigaddset(&mut set, libc::SIGTERM);
            libc::sigaddset(&mut set, libc::SIGINT);
            if libc::sigprocmask(libc::SIG_BLOCK, &set, std::ptr::null_mut()) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = ChildGuard(command.spawn().expect("spawn child"));
    // Readiness handshake (no fixed sleep): wait until the child
    // reports its sigwait thread spawned, bounded, and fail if
    // the child exits first.
    {
        use std::os::unix::io::AsRawFd;
        let mut stdout = child.stdout.take().expect("child stdout");
        let fd = stdout.as_raw_fd();
        let mut seen = Vec::new();
        let ready_deadline = Instant::now() + Duration::from_secs(10);
        while !String::from_utf8_lossy(&seen).contains("VELQU_SIGNAL_CHILD_READY") {
            assert!(
                Instant::now() < ready_deadline,
                "child never reported readiness: {}",
                String::from_utf8_lossy(&seen)
            );
            if let Some(status) = child.try_wait().expect("poll child") {
                panic!(
                    "child exited {status} before readiness: {}",
                    String::from_utf8_lossy(&seen)
                );
            }
            let mut pfd = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: pfd is valid stack data; 100ms timeout.
            let rc = unsafe { libc::poll(&mut pfd, 1, 100) };
            assert!(rc >= 0, "poll child stdout");
            if rc > 0 && pfd.revents & libc::POLLIN != 0 {
                let mut buf = [0u8; 4096];
                let n = stdout.read(&mut buf).expect("read child stdout");
                assert!(n > 0, "child stdout closed before readiness");
                seen.extend_from_slice(&buf[..n]);
            }
        }
        // Keep the pipe open until exit assertions below; dropping
        // it here is fine (child writes nothing more).
        drop(stdout);
    }
    // SAFETY: child pid from a live Child handle.
    let rc = unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
    assert_eq!(rc, 0, "SIGTERM delivered");
    let bound = Duration::from_secs(10);
    let status = loop {
        match child.try_wait().expect("poll child") {
            Some(status) => break status,
            None => {
                if started.elapsed() > bound {
                    let _ = child.kill();
                    panic!(
                        "starved-signal child exceeded {bound:?} — \
                         watchdog did not arm/fire without Tokio"
                    );
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    };
    drop(child.stdout.take());
    drop(child.stderr.take());
    assert_eq!(
        status.code(),
        Some(EXIT_SHUTDOWN_INCOMPLETE),
        "watchdog exit is incomplete, never 0 or signal-killed"
    );
    assert!(started.elapsed() < bound);
}
