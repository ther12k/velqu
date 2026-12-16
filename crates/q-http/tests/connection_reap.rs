//! #1422 — completed connection tasks must be reaped DURING serving.
//!
//! The accept loop historically joined the connection JoinSet only after
//! shutdown, so every finished connection's task entry stayed retained
//! until process exit — unbounded growth under cumulative connection
//! churn, independent of `max_queue`. This suite drives sequential
//! short-lived connections and asserts the reaped counter catches up to
//! the spawned counter WHILE the server is still serving (before any
//! shutdown signal), that serving continues afterwards, and that drain
//! accounting does not double-count already-reaped connections.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

use q_http::{HttpHost, Limits, PlainResponse};

fn plain_ok() -> PlainResponse {
    PlainResponse {
        status: 200,
        headers: vec![],
        body: b"{\"ok\":true}".to_vec(),
        head_only: false,
    }
}

async fn one_closed_connection(addr: std::net::SocketAddr) {
    let mut sock = TcpStream::connect(addr).await.expect("connect");
    sock.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .expect("write request");
    let mut buf = Vec::new();
    sock.read_to_end(&mut buf).await.expect("read to EOF");
    assert!(
        buf.starts_with(b"HTTP/1.1 200"),
        "unexpected response: {}",
        String::from_utf8_lossy(&buf[..buf.len().min(64)])
    );
}

/// Read one complete HTTP response (headers + content-length body) with a
/// timeout, leaving any keep-alive connection usable for the next request.
async fn read_full_response(sock: &mut TcpStream) -> Vec<u8> {
    let read = async {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 1024];
        let (header_len, content_len) = loop {
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                let headers = String::from_utf8_lossy(&buf[..pos]).to_ascii_lowercase();
                let content_len = headers
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length:"))
                    .map(|v| v.trim().parse::<usize>().expect("content-length parses"))
                    .unwrap_or(0);
                break (pos + 4, content_len);
            }
            let n = sock.read(&mut chunk).await.expect("read headers");
            assert!(n > 0, "EOF before full response headers");
            buf.extend_from_slice(&chunk[..n]);
        };
        while buf.len() < header_len + content_len {
            let n = sock.read(&mut chunk).await.expect("read body");
            assert!(n > 0, "EOF before full response body");
            buf.extend_from_slice(&chunk[..n]);
        }
        buf.truncate(header_len + content_len);
        buf
    };
    tokio::time::timeout(Duration::from_secs(5), read)
        .await
        .expect("full response within timeout")
}

#[tokio::test]
async fn completed_connections_are_reaped_while_serving() {
    let host = HttpHost::new(Limits::default());
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local addr");
    let (shutdown_tx, shutdown_rx) = watch::channel(None::<std::time::Instant>);

    let serve_host = host.clone();
    let serve = tokio::spawn(async move {
        serve_host
            .serve(
                listener,
                |_req| async move { (Ok(plain_ok()), "reap-test".to_string(), "reap-test") },
                shutdown_rx,
                Duration::from_secs(10),
            )
            .await
    });

    // sequential connection churn: each connection completes and closes
    // before the next opens — the exact shape that accumulated retained
    // task entries before the fix
    const N: u64 = 64;
    for _ in 0..N {
        one_closed_connection(addr).await;
    }
    assert_eq!(
        host.connections_spawned(),
        N,
        "every accept spawns one task"
    );

    // reaping must happen while still serving — before any shutdown
    // signal. Poll with a generous bound so a loaded runner cannot flake;
    // the assertion is about WHICH PHASE reaps, not raw speed.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while host.connections_reaped() < N {
        assert!(
            tokio::time::Instant::now() < deadline,
            "only {} of {} connections reaped while serving (retention bug)",
            host.connections_reaped(),
            N
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    // the server is still healthy after churn: one more connection works
    one_closed_connection(addr).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while host.connections_reaped() < N + 1 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "post-churn connection was not reaped while serving"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    // shutdown accounting: all N+1 connections were reaped during serving,
    // so the drain reports zero completions and zero aborts — the reaped
    // gauge and ServeDrain never double-count the same connection.
    shutdown_tx
        .send(Some(std::time::Instant::now() + Duration::from_secs(10)))
        .expect("signal shutdown");
    let drain = serve.await.expect("join serve").expect("serve ok");
    assert_eq!(
        (drain.completed, drain.aborted),
        (0, 0),
        "already-reaped connections must not appear in drain accounting"
    );
    assert_eq!(drain.reaped_while_serving, N + 1);
    assert_eq!(host.connections_spawned(), N + 1);
    assert_eq!(host.connections_reaped(), N + 1);
}

#[tokio::test]
async fn keep_alive_connection_counts_once_until_close() {
    // a keep-alive connection stays in the live set while open and is
    // reaped exactly once after the peer closes it
    let host = HttpHost::new(Limits::default());
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local addr");
    let (shutdown_tx, shutdown_rx) = watch::channel(None::<std::time::Instant>);

    let serve_host = host.clone();
    let serve = tokio::spawn(async move {
        serve_host
            .serve(
                listener,
                |_req| async move { (Ok(plain_ok()), "reap-test".to_string(), "reap-test") },
                shutdown_rx,
                Duration::from_secs(10),
            )
            .await
    });

    let mut sock = TcpStream::connect(addr).await.expect("connect");
    sock.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .expect("write request 1");
    let first = read_full_response(&mut sock).await;
    assert!(first.starts_with(b"HTTP/1.1 200"));
    assert!(first.ends_with(b"{\"ok\":true}"), "full body received");
    // second request on the SAME connection (keep-alive)
    sock.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .expect("write request 2");
    let second = read_full_response(&mut sock).await;
    assert!(second.starts_with(b"HTTP/1.1 200"));
    assert!(second.ends_with(b"{\"ok\":true}"), "full body received");

    assert_eq!(host.connections_spawned(), 1);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while host.connections_reaped() < 1 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "closed keep-alive connection was not reaped while serving"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(host.connections_reaped(), 1);

    shutdown_tx
        .send(Some(std::time::Instant::now() + Duration::from_secs(10)))
        .expect("signal shutdown");
    let drain = serve.await.expect("join serve").expect("serve ok");
    assert_eq!((drain.completed, drain.aborted), (0, 0));
    assert_eq!(drain.reaped_while_serving, 1);
}

struct SettleGuard(Arc<AtomicUsize>);
impl Drop for SettleGuard {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

#[tokio::test]
async fn mixed_drain_counts_completed_and_aborted_separately() {
    // One request completes normally DURING the drain window while a
    // straggler outlives the budget: completed=1, aborted=1, and each
    // handler settles (guard drops) exactly once.
    let host = HttpHost::new(Limits::default());
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local addr");
    let (shutdown_tx, shutdown_rx) = watch::channel(None::<std::time::Instant>);

    let started = Arc::new(AtomicUsize::new(0));
    let fast_settled = Arc::new(AtomicUsize::new(0));
    let slow_settled = Arc::new(AtomicUsize::new(0));
    let handler = {
        let started = Arc::clone(&started);
        let fast_settled = Arc::clone(&fast_settled);
        let slow_settled = Arc::clone(&slow_settled);
        move |req: q_http::NativeRequest| {
            let started = Arc::clone(&started);
            let fast_settled = Arc::clone(&fast_settled);
            let slow_settled = Arc::clone(&slow_settled);
            async move {
                started.fetch_add(1, Ordering::SeqCst);
                if req.uri.path() == "/fast" {
                    let _guard = SettleGuard(fast_settled);
                    tokio::time::sleep(Duration::from_millis(500)).await;
                } else {
                    let _guard = SettleGuard(slow_settled);
                    std::future::pending::<()>().await;
                }
                (Ok(plain_ok()), "drain-test".to_string(), "drain-test")
            }
        }
    };

    let serve_host = host.clone();
    let serve = tokio::spawn(async move {
        serve_host
            .serve(listener, handler, shutdown_rx, Duration::from_secs(2))
            .await
    });

    let mut fast = TcpStream::connect(addr).await.expect("connect fast");
    fast.write_all(b"GET /fast HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .expect("write fast");
    let mut slow = TcpStream::connect(addr).await.expect("connect slow");
    slow.write_all(b"GET /slow HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .expect("write slow");

    // both handlers in flight, fast still sleeping: shutdown now puts
    // the fast completion inside the drain window
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while started.load(Ordering::SeqCst) < 2 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "handlers did not start"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    shutdown_tx
        .send(Some(std::time::Instant::now() + Duration::from_secs(2)))
        .expect("signal shutdown");

    let fast_resp = read_full_response(&mut fast).await;
    assert!(fast_resp.starts_with(b"HTTP/1.1 200"));

    let drain = tokio::time::timeout(Duration::from_secs(10), serve)
        .await
        .expect("serve returns after drain budget")
        .expect("join serve")
        .expect("serve ok");
    assert_eq!(
        (drain.completed, drain.aborted),
        (1, 1),
        "normal drain completion must not be counted as aborted"
    );
    assert_eq!(drain.reaped_while_serving, 0);
    assert!(
        drain.reap_complete && drain.reap_unfinished == 0,
        "cooperative cleanup joins before the cap: reap complete"
    );
    assert_eq!(fast_settled.load(Ordering::SeqCst), 1, "fast settles once");
    assert_eq!(slow_settled.load(Ordering::SeqCst), 1, "slow settles once");
    drop(slow);
}

#[tokio::test]
async fn shutdown_sender_closure_without_deadline_uses_fallback_budget() {
    // Generic host contract: if the shutdown sender closes WITHOUT ever
    // publishing a deadline, serve() must enter the stated fallback —
    // drain bounded by `drain_budget` from closure — not spin on an
    // immediately-ready `changed()` Err with `None` forever.
    let host = HttpHost::new(Limits::default());
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local addr");
    let (shutdown_tx, shutdown_rx) = watch::channel(None::<std::time::Instant>);

    let started = Arc::new(AtomicUsize::new(0));
    let settled = Arc::new(AtomicUsize::new(0));
    let handler = {
        let started = Arc::clone(&started);
        let settled = Arc::clone(&settled);
        move |_req: q_http::NativeRequest| {
            let started = Arc::clone(&started);
            let settled = Arc::clone(&settled);
            async move {
                started.fetch_add(1, Ordering::SeqCst);
                let _guard = SettleGuard(settled);
                std::future::pending::<()>().await;
                (Ok(plain_ok()), "closure-test".to_string(), "closure-test")
            }
        }
    };

    let serve_host = host.clone();
    let serve = tokio::spawn(async move {
        serve_host
            .serve(listener, handler, shutdown_rx, Duration::from_millis(300))
            .await
    });

    let mut sock = TcpStream::connect(addr).await.expect("connect");
    sock.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .expect("write request");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while started.load(Ordering::SeqCst) < 1 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "handler did not start"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // Close the channel without publishing a deadline: the fallback
    // budget (300ms) bounds the drain, the stuck handler is aborted,
    // and serve() returns instead of looping on the closed channel.
    drop(shutdown_tx);
    let drain = tokio::time::timeout(Duration::from_secs(10), serve)
        .await
        .expect("serve returns via closure fallback, not a closed-channel spin")
        .expect("join serve")
        .expect("serve ok");
    assert_eq!(
        (drain.completed, drain.aborted),
        (0, 1),
        "stuck handler aborted at fallback budget expiry"
    );
    assert_eq!(settled.load(Ordering::SeqCst), 1, "handler settles once");
    drop(sock);
}

struct BlockedCleanupGuard {
    entered: Arc<AtomicUsize>,
    finished: Arc<AtomicUsize>,
}
impl Drop for BlockedCleanupGuard {
    fn drop(&mut self) {
        self.entered.fetch_add(1, Ordering::SeqCst);
        // Injected blocked cleanup: synchronous wait far beyond the
        // force deadline + reap budget (contended-lock stand-in).
        std::thread::sleep(Duration::from_secs(3));
        self.finished.fetch_add(1, Ordering::SeqCst);
    }
}

/// Dot P2 (#1453): at the force deadline the host aborts and joins
/// stragglers; a blocked cleanup drop must not extend serve()
/// without bound. Reap is capped (FORCE_REAP_BUDGET); unfinished
/// cleanup detaches and finishes on its own thread.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn force_deadline_blocked_cleanup_reap_is_bounded() {
    let host = HttpHost::new(Limits::default());
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local addr");
    let (shutdown_tx, shutdown_rx) = watch::channel(None::<std::time::Instant>);

    let started = Arc::new(AtomicUsize::new(0));
    let cleanup_entered = Arc::new(AtomicUsize::new(0));
    let cleanup_finished = Arc::new(AtomicUsize::new(0));
    let handler = {
        let started = Arc::clone(&started);
        let entered = Arc::clone(&cleanup_entered);
        let finished = Arc::clone(&cleanup_finished);
        move |_req: q_http::NativeRequest| {
            let started = Arc::clone(&started);
            let entered = Arc::clone(&entered);
            let finished = Arc::clone(&finished);
            async move {
                started.fetch_add(1, Ordering::SeqCst);
                let _guard = BlockedCleanupGuard { entered, finished };
                std::future::pending::<()>().await;
                (
                    Ok(plain_ok()),
                    "blocked-cleanup".to_string(),
                    "blocked-cleanup",
                )
            }
        }
    };

    let serve_host = host.clone();
    let serve = tokio::spawn(async move {
        serve_host
            .serve(listener, handler, shutdown_rx, Duration::from_secs(10))
            .await
    });

    let mut sock = TcpStream::connect(addr).await.expect("connect");
    sock.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .expect("write request");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while started.load(Ordering::SeqCst) < 1 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "handler did not start"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // Force deadline 300ms out; cleanup blocks 3s. serve() must
    // return by force + FORCE_REAP_BUDGET (1s) + slack, while the
    // cleanup is still blocked — not after it finishes.
    let sent_at = std::time::Instant::now();
    shutdown_tx
        .send(Some(sent_at + Duration::from_millis(300)))
        .expect("publish force deadline");
    let drain = tokio::time::timeout(Duration::from_secs(10), serve)
        .await
        .expect("serve returns despite blocked cleanup")
        .expect("join serve")
        .expect("serve ok");
    let elapsed = sent_at.elapsed();
    assert_eq!((drain.completed, drain.aborted), (0, 1));
    assert!(
        elapsed < Duration::from_millis(300) + q_http::FORCE_REAP_BUDGET + Duration::from_secs(1),
        "serve exceeded force + reap bound: {elapsed:?}"
    );
    assert_eq!(cleanup_entered.load(Ordering::SeqCst), 1, "cleanup began");
    assert_eq!(
        cleanup_finished.load(Ordering::SeqCst),
        0,
        "serve returned before blocked cleanup finished (detached, not awaited)"
    );
    // The unfinished cleanup is explicit in the outcome — the
    // caller must not drop its runtime expecting a bounded wait.
    assert!(
        !drain.reap_complete,
        "blocked cleanup at the reap cap reports reap_complete=false"
    );
    assert_eq!(drain.reap_unfinished, 1);
    drop(sock);
}

struct PanickingCleanupGuard;
impl Drop for PanickingCleanupGuard {
    fn drop(&mut self) {
        panic!("injected connection cleanup failure");
    }
}

/// Dot P3 (#1453): a cleanup drop that panics at the force
/// boundary is a FAILED cleanup, not a finished one. The reap
/// must surface it (`reap_failed`) and never report
/// `reap_complete` with a contradictory unfinished count.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn force_deadline_panicking_cleanup_is_failed_not_complete() {
    let host = HttpHost::new(Limits::default());
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local addr");
    let (shutdown_tx, shutdown_rx) = watch::channel(None::<std::time::Instant>);
    let started = Arc::new(AtomicUsize::new(0));
    let handler = {
        let started = Arc::clone(&started);
        move |_req: q_http::NativeRequest| {
            let started = Arc::clone(&started);
            async move {
                started.fetch_add(1, Ordering::SeqCst);
                let _guard = PanickingCleanupGuard;
                std::future::pending::<()>().await;
                (
                    Ok(plain_ok()),
                    "panicking-cleanup".to_string(),
                    "panicking-cleanup",
                )
            }
        }
    };
    let serve_host = host.clone();
    let serve = tokio::spawn(async move {
        serve_host
            .serve(listener, handler, shutdown_rx, Duration::from_secs(10))
            .await
    });
    let mut sock = TcpStream::connect(addr).await.expect("connect");
    sock.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .expect("write request");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while started.load(Ordering::SeqCst) < 1 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "handler did not start"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    shutdown_tx
        .send(Some(std::time::Instant::now() + Duration::from_millis(300)))
        .expect("publish force deadline");
    let drain = tokio::time::timeout(Duration::from_secs(10), serve)
        .await
        .expect("serve returns despite panicking cleanup")
        .expect("join serve")
        .expect("serve ok");
    assert_eq!((drain.completed, drain.aborted), (0, 1));
    assert!(
        !drain.reap_complete,
        "panicked cleanup is never complete: {drain:?}"
    );
    assert_eq!(drain.reap_failed, 1, "failure surfaced: {drain:?}");
    assert_eq!(
        drain.reap_unfinished, 0,
        "failed is accounted, not unfinished: {drain:?}"
    );
    drop(sock);
}

/// Astra P2 (#1453): a cleanup failure reaped WHILE SERVING must
/// reach the final outcome. Accounting that starts at drain
/// reported reap_complete=true (exit 0) for a panicked connection
/// task already observed during serving.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cleanup_failure_while_serving_reaches_final_outcome() {
    let host = HttpHost::new(Limits::default());
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local addr");
    let (shutdown_tx, shutdown_rx) = watch::channel(None::<std::time::Instant>);
    let handler = move |req: q_http::NativeRequest| async move {
        if req.uri.path() == "/panic" {
            panic!("injected serving-phase cleanup failure");
        }
        (
            Ok(plain_ok()),
            "serving-failure".to_string(),
            "serving-failure",
        )
    };
    let serve_host = host.clone();
    let serve = tokio::spawn(async move {
        serve_host
            .serve(listener, handler, shutdown_rx, Duration::from_secs(10))
            .await
    });
    // Panicking connection: task fails, peer sees the close.
    let mut sock = TcpStream::connect(addr).await.expect("connect panic");
    sock.write_all(b"GET /panic HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .expect("write panic request");
    let mut buf = Vec::new();
    let _ = sock.read_to_end(&mut buf).await;
    drop(sock);
    // Wait until the serving loop reaps the failed task, then prove
    // serving continues with a healthy connection.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while host.connections_reaped() < 1 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "failed connection was not reaped while serving"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    one_closed_connection(addr).await;
    while host.connections_reaped() < 2 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "healthy connection was not reaped while serving"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    shutdown_tx
        .send(Some(std::time::Instant::now() + Duration::from_secs(10)))
        .expect("signal shutdown");
    let drain = serve.await.expect("join serve").expect("serve ok");
    assert_eq!(drain.reaped_while_serving, 2);
    assert!(
        !drain.reap_complete,
        "serving-phase cleanup failure blocks complete: {drain:?}"
    );
    assert_eq!(drain.reap_failed, 1, "failure surfaced: {drain:?}");
    assert_eq!(drain.reap_unfinished, 0);
}

/// Astra P2 (#1453): reap accounting is deadline-bound. With one
/// runtime worker, the blocked cleanup drop occupies the only
/// worker past the absolute reap deadline (force + 1s), so the
/// serve/reap futures only resume after cleanup already finished
/// late. That late join must NOT retroactively complete the reap.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn cleanup_finishing_after_reap_deadline_never_completes() {
    let host = HttpHost::new(Limits::default());
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local addr");
    let (shutdown_tx, shutdown_rx) = watch::channel(None::<std::time::Instant>);
    let started = Arc::new(AtomicUsize::new(0));
    let cleanup_finished = Arc::new(AtomicUsize::new(0));
    struct LateCleanupGuard(Arc<AtomicUsize>);
    impl Drop for LateCleanupGuard {
        fn drop(&mut self) {
            // Force at +300ms, reap deadline at +1.3s; cleanup
            // finishes at ~+1.9s, after the deadline.
            std::thread::sleep(Duration::from_millis(1600));
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
    let handler = {
        let started = Arc::clone(&started);
        let finished = Arc::clone(&cleanup_finished);
        move |_req: q_http::NativeRequest| {
            let started = Arc::clone(&started);
            let finished = Arc::clone(&finished);
            async move {
                started.fetch_add(1, Ordering::SeqCst);
                let _guard = LateCleanupGuard(finished);
                std::future::pending::<()>().await;
                (Ok(plain_ok()), "late-cleanup".to_string(), "late-cleanup")
            }
        }
    };
    let serve_host = host.clone();
    let serve = tokio::spawn(async move {
        serve_host
            .serve(listener, handler, shutdown_rx, Duration::from_secs(10))
            .await
    });
    let mut sock = TcpStream::connect(addr).await.expect("connect");
    sock.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .expect("write request");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while started.load(Ordering::SeqCst) < 1 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "handler did not start"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    shutdown_tx
        .send(Some(std::time::Instant::now() + Duration::from_millis(300)))
        .expect("publish force deadline");
    let drain = tokio::time::timeout(Duration::from_secs(10), serve)
        .await
        .expect("serve returns")
        .expect("join serve")
        .expect("serve ok");
    assert_eq!((drain.completed, drain.aborted), (0, 1));
    assert_eq!(
        cleanup_finished.load(Ordering::SeqCst),
        1,
        "cleanup did finish — but after the reap deadline"
    );
    assert!(
        !drain.reap_complete,
        "late cleanup must not retroactively complete: {drain:?}"
    );
    assert_eq!(drain.reap_unfinished, 1, "late join unaccounted: {drain:?}");
    drop(sock);
}

/// Dot P2 (#1453): the deadline/proof rule must cover the
/// PRE-reaper join paths too. With one runtime worker, a
/// synchronous handler block starves the serve future past the
/// absolute reap deadline (force + 1s); the connection then
/// finishes CLEANLY and both its join result and the deadline
/// timer are already ready when serve resumes. Whichever arm
/// wins — drain select join or the timeout sweep's
/// `try_join_next` — that clean completion was first OBSERVED
/// after the cutoff, so it is unproven: reap_complete=false,
/// unfinished=1, completed=0. Before the fix the empty set fell
/// through to reap_complete=true (false exit 0).
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn clean_join_first_observed_after_reap_deadline_never_completes() {
    let host = HttpHost::new(Limits::default());
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local addr");
    let (shutdown_tx, shutdown_rx) = watch::channel(None::<std::time::Instant>);
    let started = Arc::new(AtomicUsize::new(0));
    let handler = {
        let started = Arc::clone(&started);
        move |_req: q_http::NativeRequest| {
            let started = Arc::clone(&started);
            async move {
                started.fetch_add(1, Ordering::SeqCst);
                // Occupy the only worker past force (+300ms) and
                // the reap deadline (+1.3s), then return cleanly.
                std::thread::sleep(Duration::from_millis(1600));
                (Ok(plain_ok()), "late-clean".to_string(), "late-clean")
            }
        }
    };
    // Publish the force deadline from a plain OS thread: the
    // runtime's only worker is blocked inside the handler, so no
    // async task (serve, connection, or this test) can run until
    // after the reap deadline.
    let signal_started = Arc::clone(&started);
    let signaller = std::thread::spawn(move || {
        while signal_started.load(Ordering::SeqCst) < 1 {
            std::thread::sleep(Duration::from_millis(5));
        }
        let force_at = std::time::Instant::now() + Duration::from_millis(300);
        shutdown_tx
            .send(Some(force_at))
            .expect("publish force deadline");
    });
    let serve_host = host.clone();
    let serve = tokio::spawn(async move {
        serve_host
            .serve(listener, handler, shutdown_rx, Duration::from_secs(10))
            .await
    });
    let mut sock = TcpStream::connect(addr).await.expect("connect");
    sock.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .expect("write request");
    let drain = tokio::time::timeout(Duration::from_secs(10), serve)
        .await
        .expect("serve returns")
        .expect("join serve")
        .expect("serve ok");
    signaller.join().expect("signaller thread");
    assert_eq!(
        (drain.completed, drain.aborted),
        (0, 0),
        "late-observed clean join is neither completed nor aborted: {drain:?}"
    );
    assert!(
        !drain.reap_complete,
        "clean join first observed after the reap deadline must not complete: {drain:?}"
    );
    assert_eq!(
        drain.reap_unfinished, 1,
        "late-observed clean join is unfinished/unproven: {drain:?}"
    );
    assert_eq!(drain.reap_failed, 0, "no failure occurred: {drain:?}");
    drop(sock);
}

/// Dot P2 (#1453, follow-up): the serving loop itself held one
/// ungated join. Parked in the SERVING select (handler started,
/// so accept already happened and serve is waiting on
/// signal/accept/join), the serve future resumes only after the
/// reap cutoff with BOTH the shutdown signal and a clean
/// connection join ready. The signal must win reliably (biased
/// select) and any join consumed at the transition is
/// rechecked against the published cutoff — either way the
/// outcome is deterministically unproven, never a
/// reaped-while-serving false-clean. Before the fix an unbiased
/// select could take the join arm first, empty the set, and
/// report reap_complete=true.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn signal_and_join_both_ready_parked_in_serving_select_never_completes() {
    let host = HttpHost::new(Limits::default());
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local addr");
    let (shutdown_tx, shutdown_rx) = watch::channel(None::<std::time::Instant>);
    let started = Arc::new(AtomicUsize::new(0));
    let handler = {
        let started = Arc::clone(&started);
        move |_req: q_http::NativeRequest| {
            let started = Arc::clone(&started);
            async move {
                started.fetch_add(1, Ordering::SeqCst);
                // Occupy the only worker past force (+300ms) and
                // the reap deadline (+1.3s); serve stays parked
                // in its serving select the whole time, then the
                // connection finishes cleanly.
                std::thread::sleep(Duration::from_millis(1600));
                (Ok(plain_ok()), "parked-clean".to_string(), "parked-clean")
            }
        }
    };
    // Publish from a plain OS thread while the only worker is
    // blocked: when serve finally resumes, the watch change and
    // the clean join are both already ready.
    let signal_started = Arc::clone(&started);
    let signaller = std::thread::spawn(move || {
        while signal_started.load(Ordering::SeqCst) < 1 {
            std::thread::sleep(Duration::from_millis(5));
        }
        let force_at = std::time::Instant::now() + Duration::from_millis(300);
        shutdown_tx
            .send(Some(force_at))
            .expect("publish force deadline");
    });
    let serve_host = host.clone();
    let serve = tokio::spawn(async move {
        serve_host
            .serve(listener, handler, shutdown_rx, Duration::from_secs(10))
            .await
    });
    let mut sock = TcpStream::connect(addr).await.expect("connect");
    sock.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .expect("write request");
    let drain = tokio::time::timeout(Duration::from_secs(10), serve)
        .await
        .expect("serve returns")
        .expect("join serve")
        .expect("serve ok");
    signaller.join().expect("signaller thread");
    assert_eq!(
        (drain.completed, drain.aborted, drain.reaped_while_serving),
        (0, 0, 0),
        "late transition join is neither completed, aborted, nor a serving reap: {drain:?}"
    );
    assert!(
        !drain.reap_complete,
        "signal+join both ready after the cutoff must not complete: {drain:?}"
    );
    assert_eq!(
        drain.reap_unfinished, 1,
        "late-observed clean join is unfinished/unproven: {drain:?}"
    );
    assert_eq!(drain.reap_failed, 0, "no failure occurred: {drain:?}");
    drop(sock);
}
