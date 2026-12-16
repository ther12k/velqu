//! q-http — hyper 1.x HTTP/1.1 host with bounded admission, request IDs,
//! structured completion logs, and deterministic graceful shutdown.
//! Independently benchmarkable (no engine/route knowledge).

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use hyper::body::Incoming;
use hyper::header::{HeaderName, HeaderValue};
use hyper::service::Service;
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use tokio::net::TcpListener;

/// M3-007-C/D + #1422: how serving ended and how connection tasks were
/// accounted. `completed` counts connections that reached a terminal state
/// during the drain budget window; `aborted` counts stragglers FORCE-ABORTED
/// at budget expiry (M3-007-D): their tasks are aborted, which drops the
/// in-flight handler futures — running each `CancelOnDrop` guard, settling
/// the ownership binding and delivering `Engine::cancel` exactly once — so
/// no invocation and no native task is orphaned. `reaped_while_serving`
/// counts connection tasks reaped (#1422) while the server was still
/// serving, BEFORE the shutdown signal — finished connections no longer
/// linger in the task set until drain. Every admitted connection is
/// accounted exactly once across the three counters.
/// Second bound after the force deadline: aborting stragglers runs
/// their handler-future drops (cancel guards) on the connection
/// tasks, and a contended/blocked cleanup could otherwise make the
/// reap join wait without bound past the force instant. The reap
/// deadline is ABSOLUTE — force deadline + this budget, fixed
/// before the abort — and only joins proven at or before it are
/// accounted: a cleanup that finishes after the deadline (or a
/// serve/reap task that only resumes after it) can never upgrade
/// the outcome to complete. Cleanup still unfinished at the
/// deadline is simply no longer awaited: there is no background
/// reaper, the aborted tasks finish (or not) on their own
/// threads, detached from `serve`. Logical settlement was
/// already forced by the coordinator; physical units stay
/// charged until worker ack.
pub const FORCE_REAP_BUDGET: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ServeDrain {
    pub completed: usize,
    pub aborted: usize,
    pub reaped_while_serving: u64,
    /// Connection-cleanup outcome, reported separately from logical
    /// settlement and engine exit: `true` only when every connection
    /// task's join was actually OBSERVED (its cleanup drops ran to
    /// completion) at or before the absolute reap deadline, on any
    /// join path — serving→drain transition, drain select,
    /// deadline sweep, or post-abort reaper. A clean join first
    /// observed after that deadline is
    /// not proof of cleanup by the deadline, however early the task
    /// actually finished. `false` means cleanup was unfinished or
    /// unproven when `serve` stopped waiting — a detached task may
    /// still belong to the caller's Tokio runtime, so the caller
    /// must apply a bounded runtime-shutdown / forced-exit policy
    /// instead of dropping the runtime and waiting on it.
    /// The `Default` is fail-closed (`false`).
    pub reap_complete: bool,
    /// Connection tasks not proven joined by the reap deadline:
    /// still unaccounted when the reap cap fired, or first observed
    /// joined only after the deadline (0 when `reap_complete`).
    pub reap_unfinished: usize,
    /// Aborted connection tasks whose cleanup FAILED abnormally
    /// (panicked in a cleanup drop) rather than completing.
    /// Expected cancellation (`JoinError::is_cancelled`) is
    /// accounted as joined, never as failed. Any nonzero value
    /// makes `reap_complete` false and is surfaced to the caller
    /// separately from `reap_unfinished`, so a failed cleanup can
    /// never hide inside a complete-looking count.
    pub reap_failed: usize,
}

/// Admission/body limits (RUN-005). Defaults per docs/specs/pack-format-v1.md.
#[derive(Debug, Clone, Copy, serde::Serialize)]
pub struct Limits {
    pub max_body_bytes: usize,
    pub max_header_bytes: usize,
    pub max_headers: usize,
    pub max_uri_bytes: usize,
    pub max_queue: usize,
    pub header_read_timeout: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            max_body_bytes: 1 << 20,
            max_header_bytes: 32 << 10,
            max_headers: 64,
            max_uri_bytes: 8 << 10,
            max_queue: 256,
            header_read_timeout: Duration::from_secs(10),
        }
    }
}

/// Ingress headers that are ordinary request data, never identity,
/// authentication, authorization, scheme, or routing input (ADR-0034).
/// Keep this list closed and case-insensitive; adding a normalization or
/// trust shortcut here would change the deployment security boundary.
pub const UNTRUSTED_INGRESS_HEADERS: [&str; 7] = [
    "x-forwarded-for",
    "x-forwarded-proto",
    "x-forwarded-host",
    "x-forwarded-port",
    "x-forwarded-all",
    "forwarded",
    "host",
];

/// Returns true for an ingress header that must never be treated as a
/// connection identity claim. Header values remain readable as application
/// data when a route declares them.
pub fn is_untrusted_ingress_header(name: &str) -> bool {
    UNTRUSTED_INGRESS_HEADERS.contains(&name.to_ascii_lowercase().as_str())
}

/// The only peer identity available to the runtime: the accepted TCP
/// connection peer. Forwarded headers are deliberately not consulted.
#[inline]
pub fn connection_peer(peer_addr: SocketAddr, _headers: &hyper::HeaderMap) -> SocketAddr {
    peer_addr
}

/// Native request parts retained through admission (M24-002-A). Method, Uri,
/// HeaderMap, and the body stream stay in their hyper forms; the consumer
/// materializes fields only when its pipeline needs them.
pub struct NativeRequest {
    pub request_id: String,
    /// Connection peer address from `TcpListener::accept`; never derived
    /// from a forwarded/header claim.
    pub peer_addr: SocketAddr,
    pub method: hyper::Method,
    pub uri: hyper::Uri,
    pub headers: hyper::HeaderMap,
    pub body: Incoming,
    pub started: Instant,
}

impl std::fmt::Debug for NativeRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NativeRequest")
            .field("request_id", &self.request_id)
            .field("peer_addr", &self.peer_addr)
            .field("method", &self.method)
            .field("uri", &self.uri)
            .field("header_count", &self.headers.len())
            .field("started", &self.started)
            .finish()
    }
}

/// BETA-006-E: bounded trace-id extraction. Accepts `x-trace-id` or a
/// W3C `traceparent` header; validates shape (printable ASCII, no
/// whitespace/controls, <=128 chars) and returns a bounded id for the
/// structured completion log — or None when absent/invalid. Trace ids
/// are optional by design: absent means the log carries only the
/// request id.
pub const TRACE_ID_LIMIT: usize = 128;

pub fn extract_trace_id(headers: &hyper::HeaderMap) -> Option<String> {
    let raw = headers
        .get("x-trace-id")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string())
        .or_else(|| {
            headers
                .get("traceparent")
                .and_then(|v| v.to_str().ok())
                .and_then(|tp| {
                    // W3C traceparent: version-traceid-spanid-flags
                    tp.split('-').nth(1).map(|s| s.to_string())
                })
        })?;
    let id = raw.trim();
    if id.is_empty() || id.len() > TRACE_ID_LIMIT {
        return None;
    }
    if !id
        .bytes()
        .all(|b| b.is_ascii_graphic() && b != b'{' && b != b'}')
    {
        return None;
    }
    Some(id.to_string())
}

/// Materialize header pairs (lowercased keys) for the bridge's lazy JS
/// surface. Bounded by the admission header limits already enforced.
pub fn materialize_headers(map: &hyper::HeaderMap) -> Vec<(String, String)> {
    map.iter()
        .map(|(name, value)| {
            (
                name.as_str().to_ascii_lowercase(),
                String::from_utf8_lossy(value.as_bytes()).into_owned(),
            )
        })
        .collect()
}

/// M24-005-C: declared-header value with the frozen duplicate/non-UTF8
/// contract — repeated values join with ", " (HTTP list semantics, arrival
/// order); bytes convert lossily to UTF-8 (invalid sequences become U+FFFD,
/// never a panic, never a rejection); a declared-but-absent name yields None.
pub fn declared_header_value(map: &hyper::HeaderMap, name: &str) -> Option<String> {
    let mut joined = String::new();
    for value in map.get_all(name).iter() {
        if !joined.is_empty() {
            joined.push_str(", ");
        }
        joined.push_str(&String::from_utf8_lossy(value.as_bytes()));
    }
    if joined.is_empty() {
        None
    } else {
        Some(joined)
    }
}

/// Read the body once, stopping as soon as the byte budget would be exceeded
/// (413) instead of buffering the whole stream first. Transport failures map
/// to BadBody (400), matching the previous collect-then-check behavior.
pub async fn collect_body_bounded(
    mut body: Incoming,
    max_bytes: usize,
) -> Result<hyper::body::Bytes, HttpError> {
    use http_body_util::BodyExt;
    let mut buf = bytes::BytesMut::new();
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(|e| HttpError::BadBody(e.to_string()))?;
        if let Ok(data) = frame.into_data() {
            if buf.len() + data.len() > max_bytes {
                return Err(HttpError::Limited {
                    status: 413,
                    which: "body",
                });
            }
            buf.extend_from_slice(&data);
        }
    }
    Ok(buf.freeze())
}

#[derive(Debug, thiserror::Error)]
pub enum HttpError {
    #[error("http io: {0}")]
    Io(#[from] std::io::Error),
    /// request exceeded a limit → problem response with the given status
    #[error("limit exceeded: {which}")]
    Limited { status: u16, which: &'static str },
    /// malformed body
    #[error("bad body: {0}")]
    BadBody(String),
    #[error("queue full")]
    QueueFull,
}

/// What the handler produces. Kept deliberately plain so the runtime maps
/// outcomes (problems, engine results) without q-http knowing about them.
pub struct PlainResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub head_only: bool,
}

pub type HandlerResult = Result<PlainResponse, HttpError>;

/// Completion log line fields; the host writes them as one JSON object.
#[derive(serde::Serialize)]
pub struct CompletionRecord {
    pub event: &'static str,
    pub request_id: String,
    pub route_id: String,
    pub status: u16,
    pub duration_ms: f64,
    pub body_bytes: usize,
    pub stage: &'static str,
}

pub trait CompletionSink: Send + Sync + 'static {
    fn record(&self, rec: CompletionRecord);
}

pub struct StdoutJsonSink;

impl CompletionSink for StdoutJsonSink {
    fn record(&self, rec: CompletionRecord) {
        if let Ok(line) = serde_json::to_string(&rec) {
            println!("{line}");
        }
    }
}

struct Shared {
    limits: Limits,
    queue: Arc<tokio::sync::Semaphore>,
    request_clock: AtomicU64,
    start_unix_ms: u64,
    /// #1422 anti-retention gauges: connections admitted into the serve
    /// task set, and connection tasks reaped (joined) DURING serving. The
    /// difference is the live+unreaped task count; it must not grow with
    /// cumulative connection churn.
    connections_spawned: AtomicU64,
    connections_reaped: AtomicU64,
}

#[derive(Clone)]
pub struct HttpHost {
    shared: Arc<Shared>,
}

impl HttpHost {
    pub fn new(limits: Limits) -> HttpHost {
        HttpHost {
            shared: Arc::new(Shared {
                limits,
                // one permit reserved for shutdown so release never deadlocks
                queue: Arc::new(tokio::sync::Semaphore::new(limits.max_queue.max(1))),
                request_clock: AtomicU64::new(1),
                start_unix_ms: now_unix_ms(),
                connections_spawned: AtomicU64::new(0),
                connections_reaped: AtomicU64::new(0),
            }),
        }
    }

    pub fn limits(&self) -> Limits {
        self.shared.limits
    }

    /// Cumulative accepted connections spawned into the serve task set
    /// (#1422 observability).
    pub fn connections_spawned(&self) -> u64 {
        self.shared.connections_spawned.load(Ordering::Relaxed)
    }

    /// Cumulative connection tasks reaped (joined) WHILE SERVING — before
    /// any shutdown signal. Reaping during serving is what keeps retained
    /// task state bounded under connection churn (#1422); connections that
    /// finish during the drain wait are counted in `ServeDrain.completed`
    /// instead, so the two counters never double-count.
    pub fn connections_reaped(&self) -> u64 {
        self.shared.connections_reaped.load(Ordering::Relaxed)
    }

    /// Returns the connection peer supplied by the accept loop. This API
    /// intentionally has no forwarded-header parameter: a proxy claim can
    /// never become a runtime identity by accident.
    pub fn peer_addr(req: &NativeRequest) -> SocketAddr {
        connection_peer(req.peer_addr, &req.headers)
    }

    /// Accept loop. Returns once `shutdown` fires AND in-flight work drained.
    ///
    /// M3-007-C: connection tasks are tracked; after the accept loop
    /// stops, in-flight work is ALLOWED to complete — the drain wait is
    /// bounded by the absolute force deadline carried on the shutdown
    /// channel (spec B3: the one trusted shutdown plan's T+drain+
    /// interrupt instant, NOT a budget re-derived from when this loop
    /// happens to wake). Connections that finish are counted; at the
    /// deadline the stragglers are force-aborted and counted
    /// (M3-007-D), so the caller can report both honestly.
    ///
    /// #1422: completed connection tasks are reaped (joined) WHILE
    /// SERVING, not only after shutdown. Tokio's `JoinSet` retains a task
    /// entry for every spawned task until it is joined — spawning does not
    /// reap — so joining only in the drain phase let finished-task entries
    /// accumulate without bound under cumulative connection churn,
    /// independent of `max_queue`. The serving-phase reap keeps retained
    /// task state at the live-connection count; reaped-during-serving
    /// connections are NOT part of `ServeDrain.completed` (drain-phase
    /// accounting only).
    pub async fn serve<H, F>(
        self,
        listener: TcpListener,
        handler: H,
        mut shutdown: tokio::sync::watch::Receiver<Option<Instant>>,
        // Fallback bound only if the channel closes without ever
        // carrying a deadline; production always sends the plan's
        // absolute force instant.
        drain_budget: std::time::Duration,
    ) -> std::io::Result<ServeDrain>
    where
        H: Fn(NativeRequest) -> F + Send + Sync + 'static,
        F: std::future::Future<Output = (HandlerResult, String, &'static str)> + Send,
    {
        let handler = Arc::new(handler);
        let mut connections = tokio::task::JoinSet::new();
        // Per-serve reap count for ServeDrain: the shared gauge is
        // cumulative across serve() calls on a cloned host, so drain
        // accounting tracks this call's reaps locally.
        let mut reaped_while_serving: u64 = 0;
        // Connection tasks whose cleanup FAILED abnormally while
        // still serving (panicked handler/cleanup drop reaped by
        // the serving loop). This must reach the final outcome:
        // accounting that only starts at drain would report a
        // clean exit 0 for a cleanup failure already observed.
        let mut cleanup_failed_while_serving: usize = 0;
        // Clean joins consumed by the serving loop AFTER a
        // shutdown force deadline was already published and its
        // reap cutoff had passed (serve future parked in the
        // serving select, resuming late with signal and join both
        // ready). Unproven like any late drain join: carried
        // into drain accounting as unfinished, never silently
        // reaped-while-serving into a false-clean outcome.
        let mut late_unproven_while_serving: usize = 0;
        // M3-007-C: hyper's graceful-shutdown watcher. When triggered it
        // closes IDLE keep-alive connections immediately and lets
        // IN-FLIGHT requests finish before their connection closes.
        let graceful = hyper_util::server::graceful::GracefulShutdown::new();
        // The shutdown deadline may already be published before this
        // loop starts (signal raced startup): `changed()` would not
        // fire for a value this receiver was cloned after, so check
        // the current value first and on every wake.
        let force_deadline = loop {
            if let Some(deadline) = *shutdown.borrow() {
                break deadline;
            }
            // Biased, signal first: the shutdown signal wins
            // reliably when it and a connection join (or accept)
            // are ready at the same wake — an unbiased select
            // could consume the join first at the serving→drain
            // transition and bypass the reap-deadline proof rule
            // below. Join before accept so sustained accept load
            // cannot starve reaping (#1422 accumulation).
            tokio::select! {
                biased;
                changed = shutdown.changed() => {
                    match changed {
                        Ok(()) => {
                            if let Some(deadline) = *shutdown.borrow() { break deadline; }
                        }
                        // Sender closed. If it published a deadline
                        // first, honor it; otherwise this is the
                        // stated fallback: drain bounded by
                        // `drain_budget` from closure. Ignoring the
                        // Err would leave this branch immediately
                        // ready forever with `None` and never drain.
                        Err(_) => {
                            if let Some(deadline) = *shutdown.borrow() {
                                break deadline;
                            }
                            break Instant::now() + drain_budget;
                        }
                    }
                }
                // #1422: reap finished connection tasks during serving so
                // completed entries cannot accumulate until shutdown. The
                // branch is disabled while the set is empty; join_next is
                // cancel-safe, and serving-phase reaps go to the gauge.
                // Only a late-unproven or failed transition join carries
                // into drain accounting (below).
                joined = connections.join_next(), if !connections.is_empty() => {
                    if let Some(joined) = joined {
                        self.shared.connections_reaped.fetch_add(1, Ordering::Relaxed);
                        // Recheck the published plan even though
                        // the biased select prefers the signal:
                        // a join consumed around the
                        // serving→drain transition is classified
                        // by the same deadline/proof rule as
                        // every drain join path. A clean join
                        // first observed after the reap cutoff
                        // is unproven (unfinished), never a
                        // serving reap into a false-clean exit;
                        // an observed abnormal failure is sticky
                        // either way. Expected cancellation
                        // counts as joined.
                        match classify_transition_join(
                            matches!(&joined, Err(e) if !e.is_cancelled()),
                            *shutdown.borrow(),
                            Instant::now(),
                            drain_budget,
                        ) {
                            DrainJoinClass::Completed => {
                                reaped_while_serving += 1;
                            }
                            DrainJoinClass::Failed => {
                                // Observed failure: still a serving
                                // reap, and sticky in the outcome.
                                reaped_while_serving += 1;
                                cleanup_failed_while_serving += 1;
                            }
                            DrainJoinClass::LateUnproven => {
                                late_unproven_while_serving += 1;
                            }
                        }
                    }
                }
                accepted = listener.accept() => {
                    let (stream, peer_addr) = match accepted {
                        Ok(x) => x,
                        Err(e) => return Err(e),
                    };
                    let host = self.clone();
                    let handler = Arc::clone(&handler);
                    let watcher = graceful.watcher();
                    self.shared.connections_spawned.fetch_add(1, Ordering::Relaxed);
                    connections.spawn(async move {
                        let io = TokioIo::new(stream);
                        let service = ReqService {
                            host: host.clone(),
                            handler: Arc::clone(&handler),
                            peer_addr,
                        };
                        let conn = hyper::server::conn::http1::Builder::new()
                            .keep_alive(true)
                            // hyper's default 8 KiB buffer would reject large
                            // headers itself; size it so OUR header accounting
                            // produces a proper 431 problem instead
                            .max_buf_size((host.shared.limits.max_header_bytes + 64 * 1024).min(512 * 1024))
                            .header_read_timeout(host.shared.limits.header_read_timeout)
                            .timer(hyper_util::rt::TokioTimer::new())
                            .serve_connection(io, service);
                        if let Err(e) = watcher.watch(conn).await {
                            let _ = e;
                        }
                    });
                }
            }
        };
        // M3-007-C/D: allow bounded in-flight completion. Idle
        // keep-alive connections close at once; every in-flight request
        // is allowed to finish; stragglers that outlive the drain
        // budget are force-aborted (M3-007-D).
        let mut completed: usize = 0;
        // Clean joins first OBSERVED after the absolute reap
        // deadline (runtime starvation: the serve future only
        // resumed then, with the result and the deadline timer
        // both ready). Not proof of cleanup by the deadline:
        // counted unfinished, never completed, on every join
        // path — including any already consumed at the
        // serving→drain transition above.
        let mut late_unproven: usize = late_unproven_while_serving;
        // Connection tasks whose cleanup panicked — while serving
        // (above) or during drain: accounted as failed, never as
        // completed, and they make the cleanup outcome incomplete
        // below. One accumulator across both phases.
        let mut cleanup_failed: usize = cleanup_failed_while_serving;
        // Hard abort at the plan's absolute force instant (T+12s by
        // default), however late this loop woke. `drain_budget` is
        // only a fallback ceiling if that instant is somehow beyond
        // it from signal receipt — it never extends the deadline.
        let deadline_std = force_deadline.min(Instant::now() + drain_budget);
        let deadline = tokio::time::Instant::from_std(deadline_std);
        // Absolute reap deadline, fixed BEFORE any abort: force
        // deadline + FORCE_REAP_BUDGET. Reap accounting below only
        // accepts joins proven at or before this instant, so a
        // cleanup finishing late — or this future resuming late —
        // cannot retroactively complete the reap.
        let reap_deadline = deadline_std + FORCE_REAP_BUDGET;
        let graceful_wait = graceful.shutdown();
        tokio::pin!(graceful_wait);
        let mut graceful_done = false;
        // Join connection tasks AS they finish during the drain window,
        // concurrently with the graceful watcher wait. Awaiting the
        // watchers first left normally-completed tasks unjoined in the
        // set, so on budget expiry they were miscounted as aborted
        // alongside the true stragglers.
        let timed_out = loop {
            if connections.is_empty() {
                break false;
            }
            tokio::select! {
                _ = &mut graceful_wait, if !graceful_done => {
                    graceful_done = true;
                }
                joined = connections.join_next() => {
                    // Same deadline/proof rule as the post-abort
                    // reaper: if this future only resumed after
                    // the reap deadline, a ready clean result is
                    // unproven, not completed. An observed
                    // abnormal failure is preserved either way.
                    if let Some(joined) = joined {
                        match classify_drain_join(
                            matches!(&joined, Err(e) if !e.is_cancelled()),
                            Instant::now(),
                            reap_deadline,
                        ) {
                            DrainJoinClass::Completed => completed += 1,
                            DrainJoinClass::Failed => cleanup_failed += 1,
                            DrainJoinClass::LateUnproven => late_unproven += 1,
                        }
                    }
                }
                _ = tokio::time::sleep_until(deadline) => {
                    break true;
                }
            }
        };
        if timed_out {
            // Collect any results that became ready at the deadline
            // before classifying the remainder as stragglers — under
            // the same deadline/proof rule: a clean result first
            // observed after the reap deadline (this future resumed
            // late, timer and result both ready) is unproven, not
            // completed; observed abnormal failures are preserved.
            while let Some(joined) = connections.try_join_next() {
                match classify_drain_join(
                    matches!(&joined, Err(e) if !e.is_cancelled()),
                    Instant::now(),
                    reap_deadline,
                ) {
                    DrainJoinClass::Completed => completed += 1,
                    DrainJoinClass::Failed => cleanup_failed += 1,
                    DrainJoinClass::LateUnproven => late_unproven += 1,
                }
            }
            if !connections.is_empty() {
                // M3-007-D: the budget fired with ACTIVE stragglers
                // still open. Abort them THROUGH their tasks: tokio
                // drops each connection future, which drops the in-flight
                // handler future and runs its `CancelOnDrop` guard — the
                // ownership binding settles and `Engine::cancel` is
                // delivered exactly once; pending native ops are aborted
                // by the worker's settlement owner. Guard drops are
                // lock-free by construction, and the reap below is
                // additionally capped (FORCE_REAP_BUDGET) so even a
                // blocked cleanup cannot extend the force bound.
                let aborted = connections.len();
                connections.abort_all();
                // Reap without counting: aborted stragglers are reported
                // as aborted, never as completed. Bounded second
                // wait until the absolute reap deadline (force
                // deadline + FORCE_REAP_BUDGET, fixed above): a
                // blocked cleanup drop must not extend serve()
                // past that deadline, and a late-resuming serve
                // future cannot count joins proven after it. The
                // cap timer
                // runs on its own OS thread, NOT the tokio timer:
                // a synchronous blocked drop can occupy the runtime
                // worker that would otherwise service the timer, so
                // an async timeout alone does not bound this wait
                // (observed: reap returned only after the 3s blocked
                // cleanup finished). At the cap, unfinished cleanup
                // is simply no longer awaited — the reap task is
                // detached (dropping its JoinHandle), there is no
                // background reaper, and the aborted tasks finish
                // on their own threads.
                // Account every join so the cap outcome is
                // explicit: the caller learns whether connection
                // cleanup actually finished, failed abnormally, or
                // was left unfinished on its runtime. A cancelled
                // task is the expected abort outcome (its cleanup
                // drops ran) and counts as joined; a panicked
                // cleanup counts as failed, never as finished.
                // One packed atomic (joined in the high half,
                // failed in the low half) so the cap snapshot is
                // a single load: two separate counters could be
                // read across a detached reaper update and report
                // complete with a failure landing between reads.
                let accounted = Arc::new(AtomicU64::new(0));
                let accounted_reap = Arc::clone(&accounted);
                let reap_task = tokio::spawn(async move {
                    while let Some(result) = connections.join_next().await {
                        // Deadline-bound accounting, same rule as
                        // the pre-reaper join paths: only a clean
                        // join proven at or before the absolute
                        // reap deadline counts. A clean join
                        // observed after it — cleanup finished
                        // late, or this reap task / the serve
                        // future only resumed after the cap —
                        // stays unaccounted (unfinished), never
                        // complete. An observed abnormal failure
                        // is preserved as failed either way; it
                        // can never upgrade completeness.
                        match classify_drain_join(
                            matches!(&result, Err(e) if !e.is_cancelled()),
                            Instant::now(),
                            reap_deadline,
                        ) {
                            DrainJoinClass::Completed => {
                                accounted_reap.fetch_add(1 << 32, Ordering::SeqCst);
                            }
                            DrainJoinClass::Failed => {
                                accounted_reap.fetch_add(1, Ordering::SeqCst);
                            }
                            DrainJoinClass::LateUnproven => {}
                        }
                    }
                });
                let (cap_tx, cap_rx) = tokio::sync::oneshot::channel::<()>();
                // Builder::spawn, never thread::spawn: resource
                // exhaustion must not panic past abort_all and
                // skip the bounded/incomplete exit path. On
                // spawn failure the closure (and cap sender) is
                // dropped, cap_rx resolves Err immediately, and
                // the reap is reported unfinished/incomplete.
                let _ = std::thread::Builder::new()
                    .name("velqu-reap-cap".into())
                    .spawn(move || {
                        // Sleep until the ABSOLUTE reap deadline,
                        // not a relative budget from spawn: a late
                        // force branch does not push the cap out.
                        std::thread::sleep(reap_deadline.saturating_duration_since(Instant::now()));
                        let _ = cap_tx.send(());
                    });
                // The reap task's own outcome is checked, never
                // assumed: a panicked reaper is not a finished
                // reap. Cap expiry is distinguished from the
                // reaper ending, because only the latter can be
                // abnormal.
                enum ReapWait {
                    ReaperEnded(bool),
                    CapFired,
                }
                let reap_wait = tokio::select! {
                    result = reap_task => ReapWait::ReaperEnded(result.is_ok()),
                    _ = cap_rx => {
                        // Cap reached: reap_task's JoinHandle drops
                        // here, detaching it; serve() returns now and
                        // reports the unfinished cleanup below.
                        ReapWait::CapFired
                    }
                };
                let (reap_joined, reap_failed_count) =
                    unpack_reap_accounted(accounted.load(Ordering::SeqCst));
                let reap_failed = cleanup_failed + reap_failed_count;
                // Plus any clean join already consumed pre-reaper
                // but first observed after the reap deadline.
                let reap_unfinished =
                    aborted.saturating_sub(reap_joined + reap_failed_count) + late_unproven;
                // Completeness comes from accounted joins: every
                // aborted task joined (cancelled counts, cleanup
                // ran), none failed, none unaccounted. A finished
                // reap task never upgrades unaccounted/failed
                // cleanup; cap expiry after every task was
                // already accounted does not downgrade it; a
                // reaper that ended abnormally never completes.
                let reap_complete = reap_unfinished == 0
                    && reap_failed == 0
                    && !matches!(reap_wait, ReapWait::ReaperEnded(false));
                return Ok(ServeDrain {
                    completed,
                    aborted,
                    reaped_while_serving,
                    reap_complete,
                    reap_unfinished,
                    reap_failed,
                });
            }
        }
        Ok(ServeDrain {
            completed,
            aborted: 0,
            reaped_while_serving,
            // Every connection task was joined above, but cleanup
            // is complete only if none of those joins failed
            // abnormally AND every clean join was observed at or
            // before the reap deadline. An empty set here proves
            // nothing by itself: under runtime starvation this
            // future may have consumed an already-ready clean
            // result only after the deadline.
            reap_complete: cleanup_failed == 0 && late_unproven == 0,
            reap_unfinished: late_unproven,
            reap_failed: cleanup_failed,
        })
    }

    pub fn active_requests(&self) -> usize {
        self.shared.queue.available_permits()
    }
}

/// Decode the packed reap counter: joined in the high 32 bits,
/// failed in the low 32 bits. One atomic load gives one
/// consistent snapshot even while a detached reaper still runs.
fn unpack_reap_accounted(packed: u64) -> (usize, usize) {
    ((packed >> 32) as usize, (packed & 0xffff_ffff) as usize)
}

/// A reap join counts only when proven at or before the absolute
/// reap deadline. Observation after the deadline — however the
/// delay arose — is not proof of cleanup by the deadline and
/// fails closed as unfinished.
fn reap_join_within_deadline(observed_at: Instant, reap_deadline: Instant) -> bool {
    observed_at <= reap_deadline
}

/// Classification of one connection join, shared by every join
/// path (serving→drain transition, drain select arm, deadline
/// `try_join_next` sweep, post-abort reaper) so no path can
/// bypass the proof rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DrainJoinClass {
    /// Clean (or expected-cancellation) join observed at or before
    /// the reap deadline: cleanup proven by the cutoff.
    Completed,
    /// Abnormal failure (panicked cleanup) actually observed.
    /// Preserved whenever observed, before or after the cutoff:
    /// it is a fact about cleanup, and it never upgrades
    /// completeness.
    Failed,
    /// Clean join first observed after the reap deadline. The
    /// task may well have finished earlier, but nothing proved
    /// it by the cutoff — unfinished, never completed.
    LateUnproven,
}

fn classify_drain_join(
    abnormal_failure: bool,
    observed_at: Instant,
    reap_deadline: Instant,
) -> DrainJoinClass {
    if abnormal_failure {
        DrainJoinClass::Failed
    } else if reap_join_within_deadline(observed_at, reap_deadline) {
        DrainJoinClass::Completed
    } else {
        DrainJoinClass::LateUnproven
    }
}

/// Classification of a join consumed by the SERVING loop around
/// the serving→drain transition. With no shutdown deadline
/// published yet there is no cutoff: clean is completed, an
/// observed abnormal failure is failed. Once a force deadline
/// IS published, the same proof rule as drain applies, with the
/// reap cutoff derived exactly as the drain phase derives it
/// (force deadline capped by the drain budget from observation,
/// plus `FORCE_REAP_BUDGET`): a clean join first observed after
/// that cutoff is unproven, however ready it was when the serve
/// future resumed; an abnormal failure stays failed.
fn classify_transition_join(
    abnormal_failure: bool,
    published_force_deadline: Option<Instant>,
    observed_at: Instant,
    drain_budget: Duration,
) -> DrainJoinClass {
    match published_force_deadline {
        None => {
            if abnormal_failure {
                DrainJoinClass::Failed
            } else {
                DrainJoinClass::Completed
            }
        }
        Some(force_deadline) => classify_drain_join(
            abnormal_failure,
            observed_at,
            force_deadline.min(observed_at + drain_budget) + FORCE_REAP_BUDGET,
        ),
    }
}

fn query_raw_len(uri: &hyper::Uri) -> usize {
    uri.query().map(|q| q.len() + 1).unwrap_or(0)
}

struct ReqService<H> {
    host: HttpHost,
    handler: Arc<H>,
    peer_addr: SocketAddr,
}

impl<H, F> Service<Request<Incoming>> for ReqService<H>
where
    H: Fn(NativeRequest) -> F + Send + Sync + 'static,
    F: std::future::Future<Output = (HandlerResult, String, &'static str)> + Send,
{
    type Response = Response<http_body_util::Full<hyper::body::Bytes>>;
    type Error = HttpError;
    type Future = std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Self::Response, Self::Error>> + Send>,
    >;

    fn call(&self, req: Request<Incoming>) -> Self::Future {
        let host = self.host.clone();
        let handler = Arc::clone(&self.handler);
        let peer_addr = self.peer_addr;
        Box::pin(async move {
            let permit = match host.shared.queue.clone().try_acquire_owned() {
                Ok(p) => p,
                Err(_) => {
                    return Ok(problem_response(
                        503,
                        "queue full",
                        &[("retry-after".into(), "1".into())],
                    ));
                }
            };
            let out = match admit(&host, req, peer_addr) {
                Ok(native) => handler(native).await,
                Err(e) => (Err(e), "admission".into(), "admission"),
            };
            drop(permit);
            let (result, _route, _stage) = out;
            match result {
                Ok(plain) => Ok(render(plain)),
                // service errors abort the connection in hyper; limits become
                // proper problem responses instead
                Err(e) => {
                    let (status, which) = match &e {
                        HttpError::Limited { status, which } => (*status, *which),
                        HttpError::BadBody(_) => (400, "body"),
                        HttpError::QueueFull => (503, "queue"),
                        HttpError::Io(_) => (500, "io"),
                    };
                    Ok(problem_response(status, which, &[]))
                }
            }
        })
    }
}

/// Admission over the native head only: URI/header limits are enforced here
/// with zero materialization — no query parse, no header clone, no body poll.
/// The queue permit is already held by the caller (before this function).
fn admit(
    host: &HttpHost,
    req: Request<Incoming>,
    peer_addr: SocketAddr,
) -> Result<NativeRequest, HttpError> {
    let limits = host.shared.limits;
    let (parts, body) = req.into_parts();
    let uri = parts.uri;
    if uri.path().len() + query_raw_len(&uri) > limits.max_uri_bytes {
        return Err(HttpError::Limited {
            status: 414,
            which: "uri",
        });
    }
    if parts.headers.len() > limits.max_headers {
        return Err(HttpError::Limited {
            status: 431,
            which: "headers",
        });
    }
    let header_bytes = parts
        .headers
        .iter()
        .map(|(name, value)| name.as_str().len() + value.len())
        .sum::<usize>();
    if header_bytes > limits.max_header_bytes {
        return Err(HttpError::Limited {
            status: 431,
            which: "headers",
        });
    }
    Ok(NativeRequest {
        request_id: format!(
            "req-{}-{}",
            host.shared.start_unix_ms,
            host.shared.request_clock.fetch_add(1, Ordering::Relaxed)
        ),
        peer_addr,
        method: parts.method,
        uri,
        headers: parts.headers,
        body,
        started: Instant::now(),
    })
}

fn render(p: PlainResponse) -> Response<http_body_util::Full<hyper::body::Bytes>> {
    let mut builder = Response::builder().status(p.status);
    for (k, v) in &p.headers {
        builder = builder.header(
            HeaderName::from_bytes(k.as_bytes()).unwrap_or(HeaderName::from_static("x-unknown")),
            HeaderValue::from_str(v).unwrap_or(HeaderValue::from_static("")),
        );
    }
    if p.head_only {
        let mut r = builder
            .body(http_body_util::Full::new(hyper::body::Bytes::new()))
            .expect("static response");
        r.headers_mut().insert(
            "content-length",
            HeaderValue::from_str(&p.body.len().to_string()).unwrap(),
        );
        return r;
    }
    builder
        .body(http_body_util::Full::new(hyper::body::Bytes::from(p.body)))
        .expect("static response")
}

fn problem_response(
    status: u16,
    detail: &str,
    extra: &[(String, String)],
) -> Response<http_body_util::Full<hyper::body::Bytes>> {
    let mut plain = PlainResponse {
        status,
        headers: vec![("content-type".into(), "application/json".into())],
        body: serde_json::to_vec(&serde_json::json!({
            "type": "https://velqu.dev/problems/overload",
            "title": "Overloaded",
            "status": status,
            "detail": detail,
        }))
        .unwrap_or_default(),
        head_only: false,
    };
    plain.headers.extend(extra.iter().cloned());
    render(plain)
}

/// Repeated-key behavior for query/cookie fields. M24-006-B freezes
/// schema-facing semantics as last-value-wins while retaining arrival order
/// in the raw pair list for diagnostics and future policies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepeatedKeyPolicy {
    LastValueWins,
}

pub const QUERY_REPEATED_KEY_POLICY: RepeatedKeyPolicy = RepeatedKeyPolicy::LastValueWins;

/// Parse query pairs without collapsing duplicates. Consumers apply the
/// declared repeated-key policy when projecting into schema objects.
pub fn parse_query(raw: &str) -> Vec<(String, String)> {
    parse_query_with_policy(raw, QUERY_REPEATED_KEY_POLICY)
}

pub fn parse_query_with_policy(raw: &str, policy: RepeatedKeyPolicy) -> Vec<(String, String)> {
    let mut out = VecDeque::new();
    match policy {
        RepeatedKeyPolicy::LastValueWins => {}
    }
    for pair in raw.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = match pair.split_once('=') {
            Some((k, v)) => (k, v),
            None => (pair, ""),
        };
        out.push_back((percent_decode(k), percent_decode(v)));
    }
    out.into()
}

/// Invalid-byte behavior for percent-decoded query/cookie values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InvalidBytePolicy {
    ReplaceWithUfffd,
}

/// Malformed `%` escapes remain literal; decoded bytes that are not UTF-8
/// become U+FFFD. This policy is shared by query and future cookie decoding.
pub const QUERY_INVALID_BYTE_POLICY: InvalidBytePolicy = InvalidBytePolicy::ReplaceWithUfffd;

pub fn percent_decode(s: &str) -> String {
    percent_decode_with_policy(s, QUERY_INVALID_BYTE_POLICY)
}

pub fn percent_decode_with_policy(s: &str, policy: InvalidBytePolicy) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = |b: u8| -> Option<u8> {
                match b {
                    b'0'..=b'9' => Some(b - b'0'),
                    b'a'..=b'f' => Some(b - b'a' + 10),
                    b'A'..=b'F' => Some(b - b'A' + 10),
                    _ => None,
                }
            };
            if i + 2 < bytes.len() {
                if let (Some(hi), Some(lo)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                    out.push(hi << 4 | lo);
                    i += 3;
                    continue;
                }
            }
            out.push(b'%');
            i += 1;
            continue;
        }
        out.push(if bytes[i] == b'+' { b' ' } else { bytes[i] });
        i += 1;
    }
    match policy {
        InvalidBytePolicy::ReplaceWithUfffd => String::from_utf8_lossy(&out).into_owned(),
    }
}

fn now_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reap_accounted_snapshot_is_consistent() {
        // Packed single-load snapshot: joined/failed can never
        // be read across a detached reaper update.
        assert_eq!(unpack_reap_accounted(0), (0, 0));
        assert_eq!(unpack_reap_accounted(3 << 32), (3, 0));
        assert_eq!(unpack_reap_accounted((2 << 32) | 1), (2, 1));
        assert_eq!(unpack_reap_accounted(1), (0, 1));
    }

    #[test]
    fn reap_join_after_absolute_deadline_never_counts() {
        let deadline = Instant::now();
        assert!(reap_join_within_deadline(
            deadline - Duration::from_millis(1),
            deadline
        ));
        assert!(reap_join_within_deadline(deadline, deadline));
        assert!(!reap_join_within_deadline(
            deadline + Duration::from_millis(1),
            deadline
        ));
    }

    #[test]
    fn drain_join_classification_cutoff_and_failure_preservation() {
        let deadline = Instant::now();
        let before = deadline - Duration::from_millis(1);
        let after = deadline + Duration::from_millis(1);
        // Clean joins: proven only at or before the cutoff.
        assert_eq!(
            classify_drain_join(false, before, deadline),
            DrainJoinClass::Completed
        );
        assert_eq!(
            classify_drain_join(false, deadline, deadline),
            DrainJoinClass::Completed
        );
        assert_eq!(
            classify_drain_join(false, after, deadline),
            DrainJoinClass::LateUnproven
        );
        // Observed abnormal failures are preserved either side of
        // the cutoff — never dropped, never completed.
        assert_eq!(
            classify_drain_join(true, before, deadline),
            DrainJoinClass::Failed
        );
        assert_eq!(
            classify_drain_join(true, after, deadline),
            DrainJoinClass::Failed
        );
    }

    #[test]
    fn transition_join_classification_published_cutoff() {
        // Serving→drain transition: the join arm rechecks the
        // published plan, so signal+join both ready after the
        // cutoff can never classify clean, whichever arm the
        // biased select takes.
        let force = Instant::now();
        let budget = Duration::from_secs(10);
        let cutoff = force + FORCE_REAP_BUDGET;
        // No deadline published yet: no cutoff applies.
        assert_eq!(
            classify_transition_join(false, None, cutoff + Duration::from_secs(60), budget),
            DrainJoinClass::Completed
        );
        assert_eq!(
            classify_transition_join(true, None, force, budget),
            DrainJoinClass::Failed
        );
        // Published: clean proven only at or before the cutoff.
        assert_eq!(
            classify_transition_join(false, Some(force), cutoff, budget),
            DrainJoinClass::Completed
        );
        assert_eq!(
            classify_transition_join(
                false,
                Some(force),
                cutoff + Duration::from_millis(1),
                budget
            ),
            DrainJoinClass::LateUnproven
        );
        // Abnormal failure sticky on both sides of the cutoff.
        assert_eq!(
            classify_transition_join(true, Some(force), force, budget),
            DrainJoinClass::Failed
        );
        assert_eq!(
            classify_transition_join(true, Some(force), cutoff + Duration::from_millis(1), budget),
            DrainJoinClass::Failed
        );
    }

    #[test]
    fn forwarded_headers_are_data_not_identity() {
        for name in [
            "X-Forwarded-For",
            "x-forwarded-proto",
            "X-Forwarded-Host",
            "X-Forwarded-Port",
            "X-Forwarded-All",
            "Forwarded",
            "Host",
        ] {
            assert!(
                is_untrusted_ingress_header(name),
                "{name} must stay untrusted"
            );
        }
        for name in ["Authorization", "X-Trace-Id", "Content-Type"] {
            assert!(!is_untrusted_ingress_header(name));
        }

        let peer = "127.0.0.1:4321".parse().unwrap();
        let mut headers = hyper::HeaderMap::new();
        headers.insert("x-forwarded-for", "203.0.113.10".parse().unwrap());
        headers.insert("host", "attacker.invalid".parse().unwrap());
        assert_eq!(connection_peer(peer, &headers), peer);
    }

    #[test]
    fn query_parsing_and_decoding() {
        let q = parse_query("ms=50&name=Rafi+Z&x=%41");
        assert_eq!(q[0], ("ms".into(), "50".into()));
        assert_eq!(q[1], ("name".into(), "Rafi Z".into()));
        assert_eq!(q[2], ("x".into(), "A".into()));
        assert!(parse_query("").is_empty());
    }

    #[test]
    fn repeated_query_policy_preserves_pairs_for_last_value_projection() {
        assert_eq!(QUERY_REPEATED_KEY_POLICY, RepeatedKeyPolicy::LastValueWins);
        let pairs = parse_query_with_policy("a=1&a=2&b=3", QUERY_REPEATED_KEY_POLICY);
        assert_eq!(
            pairs,
            vec![
                ("a".into(), "1".into()),
                ("a".into(), "2".into()),
                ("b".into(), "3".into())
            ]
        );
        let mut projected = std::collections::BTreeMap::new();
        for (key, value) in pairs {
            projected.insert(key, value);
        }
        assert_eq!(projected.get("a"), Some(&"2".to_string()));
    }

    #[test]
    fn declared_header_value_joins_duplicates_and_is_lossy() {
        use hyper::header::{HeaderMap, HeaderName, HeaderValue};
        let mut map = HeaderMap::new();
        map.append(
            HeaderName::from_static("authorization"),
            HeaderValue::from_str("Bearer a").unwrap(),
        );
        map.append(
            HeaderName::from_static("authorization"),
            HeaderValue::from_str("Bearer b").unwrap(),
        );
        // duplicate values join in arrival order (HTTP list semantics)
        assert_eq!(
            declared_header_value(&map, "authorization").as_deref(),
            Some("Bearer a, Bearer b")
        );
        // absent name → None (declared but not sent)
        assert_eq!(declared_header_value(&map, "x-missing"), None);
        // non-UTF8 bytes convert lossily — no panic, no rejection
        let mut raw = HeaderMap::new();
        raw.insert(
            HeaderName::from_static("x-bin"),
            HeaderValue::from_bytes(&[0x41, 0xff, 0xfe, 0x42]).unwrap(),
        );
        let v = declared_header_value(&raw, "x-bin").unwrap();
        assert!(v.starts_with('A') && v.ends_with('B') && v.contains('\u{fffd}'));
    }

    #[test]
    fn header_materialization_lowercases_names_and_keeps_values() {
        use hyper::header::HeaderValue;
        let mut map = hyper::HeaderMap::new();
        map.insert(
            "Content-Type",
            HeaderValue::from_str("application/json").unwrap(),
        );
        map.insert("X-Custom", HeaderValue::from_str("v").unwrap());
        let pairs = materialize_headers(&map);
        assert!(pairs.contains(&("content-type".to_string(), "application/json".to_string())));
        assert!(pairs.contains(&("x-custom".to_string(), "v".to_string())));
    }
}

#[cfg(test)]
mod trace_id_tests {
    use super::*;

    fn headers(list: &[(&str, &str)]) -> hyper::HeaderMap {
        let mut map = hyper::HeaderMap::new();
        for (k, v) in list {
            map.insert(
                hyper::header::HeaderName::from_bytes(k.as_bytes()).unwrap(),
                hyper::header::HeaderValue::from_str(v).unwrap(),
            );
        }
        map
    }

    #[test]
    fn extracts_x_trace_id_and_w3c_traceparent_id() {
        let h = headers(&[("x-trace-id", "abc-123")]);
        assert_eq!(extract_trace_id(&h).as_deref(), Some("abc-123"));

        let h = headers(&[(
            "traceparent",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
        )]);
        assert_eq!(
            extract_trace_id(&h).as_deref(),
            Some("4bf92f3577b34da6a3ce929d0e0e4736")
        );
    }

    #[test]
    fn absent_headers_return_none() {
        let h = headers(&[]);
        assert_eq!(extract_trace_id(&h), None);
    }

    #[test]
    fn rejects_control_chars_oversized_and_empty_ids() {
        let h = headers(&[("x-trace-id", "bad id")]); // space: non-graphic
        assert_eq!(extract_trace_id(&h), None);
        let h = headers(&[("x-trace-id", "")]);
        assert_eq!(extract_trace_id(&h), None);
        let oversized = "a".repeat(129);
        let h = headers(&[("x-trace-id", oversized.as_str())]);
        assert_eq!(extract_trace_id(&h), None);
        let max_ok = "a".repeat(128);
        let h = headers(&[("x-trace-id", max_ok.as_str())]);
        assert_eq!(extract_trace_id(&h).as_deref(), Some(max_ok.as_str()));
    }
}
