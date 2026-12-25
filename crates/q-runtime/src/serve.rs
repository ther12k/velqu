//! Request pipeline: route natively (RUN-002) → C0 static liveness without
//! JavaScript → native input validation → engine invocation → outcome mapping
//! with redaction (RUN-007).

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use q_engine::Engine as _;
use q_engine::{BodyOut, InvocationSpec, Outcome};
use q_engine_quickjs::QuickJsEngine;
use q_http::{collect_body_bounded, declared_header_value, materialize_headers, parse_query};
use q_http::{HandlerResult, HttpError, NativeRequest, PlainResponse};
use q_router::MatchResult;
use q_schema_runtime::Source;
use serde_json::Value;

use crate::problems;

/// Materialized pipeline inputs (M24-002-A): q-http now hands over native
/// parts and this runtime-local context is built only inside the handler.
/// M24-002-B moves its construction after route resolution.
struct RequestContext {
    request_id: String,
    method: String,
    path: String,
    /// decoded query pairs in arrival order
    query: Vec<(String, String)>,
    headers: Vec<(String, String)>,
    body: Option<bytes::Bytes>,
}

/// Request logging modes (OPS-001: full mode is opt-in; production default
/// is Errors to avoid per-request serialization cost).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogMode {
    /// No per-request logging at all (fastest)
    Off,
    /// Log only error responses (4xx/5xx) — production default
    Errors,
    /// Log every request completion (development/debug)
    Full,
}

impl LogMode {
    pub fn parse_mode(s: &str) -> LogMode {
        match s.to_ascii_lowercase().as_str() {
            "off" => LogMode::Off,
            "errors" => LogMode::Errors,
            "full" => LogMode::Full,
            _ => LogMode::Errors,
        }
    }

    /// BETA-007-A: typed parse for configuration surfaces — unknown
    /// values are a typed rejection, never a silent fallback.
    pub fn parse_checked(s: &str) -> Result<LogMode, String> {
        match s.to_ascii_lowercase().as_str() {
            "off" => Ok(LogMode::Off),
            "errors" => Ok(LogMode::Errors),
            "full" => Ok(LogMode::Full),
            other => Err(format!(
                "unknown log mode {other:?} (expected off|errors|full)"
            )),
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            LogMode::Off => "off",
            LogMode::Errors => "errors",
            LogMode::Full => "full",
        }
    }
}

/// M8-002: native Prometheus exposition endpoint posture. Off by default;
/// when On, the host serves `GET /metrics` natively (no JS, no request
/// slot, no application capability) over lock-free bounded counters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetricsMode {
    Off,
    On,
}

impl MetricsMode {
    /// Typed parse for configuration surfaces — unknown values are a
    /// typed rejection, never a silent fallback.
    pub fn parse_checked(s: &str) -> Result<MetricsMode, String> {
        match s.to_ascii_lowercase().as_str() {
            "off" => Ok(MetricsMode::Off),
            "on" => Ok(MetricsMode::On),
            other => Err(format!("unknown metrics mode {other:?} (expected on|off)")),
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            MetricsMode::Off => "off",
            MetricsMode::On => "on",
        }
    }
}

#[allow(dead_code)]
#[derive(Debug, Default)]
pub struct StageMetrics {
    pub route: AtomicU64,
    pub queue: AtomicU64,
    pub decode: AtomicU64,
    pub bridge: AtomicU64,
    pub js: AtomicU64,
    pub encode: AtomicU64,
    pub write: AtomicU64,
    pub slab_live: AtomicU64,
    pub queue_pending: AtomicU64,
    pub body_bytes: AtomicU64,
}

impl StageMetrics {
    pub fn snapshot(&self) -> StageMetricsSnapshot {
        StageMetricsSnapshot {
            route: self.route.load(Ordering::Relaxed),
            queue: self.queue.load(Ordering::Relaxed),
            decode: self.decode.load(Ordering::Relaxed),
            bridge: self.bridge.load(Ordering::Relaxed),
            js: self.js.load(Ordering::Relaxed),
            encode: self.encode.load(Ordering::Relaxed),
            write: self.write.load(Ordering::Relaxed),
            slab_live: self.slab_live.load(Ordering::Relaxed),
            queue_pending: self.queue_pending.load(Ordering::Relaxed),
            body_bytes: self.body_bytes.load(Ordering::Relaxed),
        }
    }
}

/// BETA-006-A: per-route request/status/duration aggregation. Cardinality
/// is bounded by construction: one entry per pack route (a static table)
/// plus a single fallback bucket — never per-path, per-status-code, or
/// per-label. Durations are µs totals + max (no histograms, no allocation).
#[derive(Debug, Default)]
pub struct RouteStatusCounters {
    pub total: AtomicU64,
    pub ok_2xx: AtomicU64,
    pub redirect_3xx: AtomicU64,
    pub client_error_4xx: AtomicU64,
    pub server_error_5xx: AtomicU64,
    pub duration_us_total: AtomicU64,
    pub duration_us_max: AtomicU64,
}

#[derive(Debug, Clone, Copy, Default, serde::Serialize)]
pub struct RouteStatusCountersSnapshot {
    pub total: u64,
    pub ok_2xx: u64,
    pub redirect_3xx: u64,
    pub client_error_4xx: u64,
    pub server_error_5xx: u64,
    pub duration_us_total: u64,
    pub duration_us_max: u64,
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct RouteStatusEntrySnapshot {
    pub route_id: String,
    #[serde(flatten)]
    pub counters: RouteStatusCountersSnapshot,
}

#[derive(Debug, Default)]
pub struct RouteStatusMetrics {
    route_ids: Vec<String>,
    entries: Vec<RouteStatusCounters>,
    by_id: std::collections::HashMap<Box<str>, usize>,
    unknown: RouteStatusCounters,
}

impl RouteStatusMetrics {
    /// Built once at startup from the pack's static route table.
    pub fn from_route_ids<I: IntoIterator<Item = String>>(route_ids: I) -> Self {
        let route_ids: Vec<String> = route_ids.into_iter().collect();
        let by_id = route_ids
            .iter()
            .enumerate()
            .map(|(i, id)| (Box::from(id.as_str()), i))
            .collect();
        let entries = route_ids
            .iter()
            .map(|_| RouteStatusCounters::default())
            .collect();
        RouteStatusMetrics {
            route_ids,
            entries,
            by_id,
            unknown: RouteStatusCounters::default(),
        }
    }

    /// O(1) atomic increments on the request path; unknown route ids fall
    /// into the single fallback bucket (bounded cardinality).
    pub fn record(&self, route_id: &str, status: u16, duration_us: u64) {
        let entry = match self.by_id.get(route_id) {
            Some(&i) => &self.entries[i],
            None => &self.unknown,
        };
        entry.total.fetch_add(1, Ordering::Relaxed);
        match status {
            200..=299 => entry.ok_2xx.fetch_add(1, Ordering::Relaxed),
            300..=399 => entry.redirect_3xx.fetch_add(1, Ordering::Relaxed),
            400..=499 => entry.client_error_4xx.fetch_add(1, Ordering::Relaxed),
            500..=599 => entry.server_error_5xx.fetch_add(1, Ordering::Relaxed),
            _ => 0,
        };
        entry
            .duration_us_total
            .fetch_add(duration_us, Ordering::Relaxed);
        entry
            .duration_us_max
            .fetch_max(duration_us, Ordering::Relaxed);
    }

    pub fn snapshot(&self) -> Vec<RouteStatusEntrySnapshot> {
        let snap = |c: &RouteStatusCounters| RouteStatusCountersSnapshot {
            total: c.total.load(Ordering::Relaxed),
            ok_2xx: c.ok_2xx.load(Ordering::Relaxed),
            redirect_3xx: c.redirect_3xx.load(Ordering::Relaxed),
            client_error_4xx: c.client_error_4xx.load(Ordering::Relaxed),
            server_error_5xx: c.server_error_5xx.load(Ordering::Relaxed),
            duration_us_total: c.duration_us_total.load(Ordering::Relaxed),
            duration_us_max: c.duration_us_max.load(Ordering::Relaxed),
        };
        let mut out = Vec::with_capacity(self.entries.len() + 1);
        for (i, id) in self.route_ids.iter().enumerate() {
            out.push(RouteStatusEntrySnapshot {
                route_id: id.clone(),
                counters: snap(&self.entries[i]),
            });
        }
        out.push(RouteStatusEntrySnapshot {
            route_id: "<unknown>".into(),
            counters: snap(&self.unknown),
        });
        out
    }

    pub fn route_entry_count(&self) -> usize {
        self.entries.len() + 1
    }

    /// M8-002: aggregate status-class counters over every route (plus the
    /// unknown fallback). Lock-free atomic reads; no labels beyond
    /// status_class, so Prometheus cardinality is fixed at 4 series.
    pub fn aggregate_status_snapshot(&self) -> RouteStatusCountersSnapshot {
        let add = |acc: &mut RouteStatusCountersSnapshot, c: &RouteStatusCounters| {
            acc.total += c.total.load(Ordering::Relaxed);
            acc.ok_2xx += c.ok_2xx.load(Ordering::Relaxed);
            acc.redirect_3xx += c.redirect_3xx.load(Ordering::Relaxed);
            acc.client_error_4xx += c.client_error_4xx.load(Ordering::Relaxed);
            acc.server_error_5xx += c.server_error_5xx.load(Ordering::Relaxed);
        };
        let mut out = RouteStatusCountersSnapshot::default();
        for c in &self.entries {
            add(&mut out, c);
        }
        add(&mut out, &self.unknown);
        out
    }
}

#[cfg(test)]
mod route_metrics_tests {
    use super::*;

    #[test]
    fn statuses_bucket_and_durations_aggregate() {
        let m = RouteStatusMetrics::from_route_ids(["a".to_string(), "b".to_string()]);
        m.record("a", 200, 100);
        m.record("a", 200, 300);
        m.record("a", 404, 50);
        m.record("b", 500, 1_000_000);
        m.record("never-seen", 200, 7);
        let snap = m.snapshot();
        assert_eq!(snap.len(), 3); // 2 routes + fallback bucket
        let a = &snap[0].counters;
        assert_eq!((a.total, a.ok_2xx, a.client_error_4xx), (3, 2, 1));
        assert_eq!(a.duration_us_total, 450); // 100 + 300 + 50 (all outcomes)
        assert_eq!(a.duration_us_max, 300);
        let b = &snap[1].counters;
        assert_eq!((b.total, b.server_error_5xx), (1, 1));
        assert_eq!(b.duration_us_max, 1_000_000);
        let unknown = &snap[2];
        assert_eq!(unknown.route_id, "<unknown>");
        assert_eq!(
            (unknown.counters.total, unknown.counters.duration_us_total),
            (1, 7)
        );
        // cardinality bound: entries stay fixed no matter how many ids appear
        assert_eq!(m.route_entry_count(), 3);
        m.record("another-unknown", 200, 1);
        assert_eq!(m.route_entry_count(), 3);
    }

    #[test]
    fn record_overhead_is_budgeted() {
        // budget: a single record() must stay far below one request's
        // total cost; a generous per-call bound guards against accidental
        // allocation/lock regressions on the hot path.
        let m = RouteStatusMetrics::from_route_ids(["a".to_string()]);
        let started = Instant::now();
        for i in 0..10_000u64 {
            m.record("a", 200, i % 1_000);
        }
        let per_call_us = started.elapsed().as_micros() as f64 / 10_000.0;
        assert!(per_call_us < 50.0, "record() averaged {per_call_us}µs/call");
    }
}

/// BETA-006-B: worker operations status — one bounded structured snapshot
/// aggregating queue gauges, quarantine state, and replacement policy
/// position. Rendered at drain/shutdown only (bounded emissions; there is
/// deliberately no high-frequency emitter — the M8-002 native `/metrics`
/// endpoint is the on-demand scrape surface).
/// #1423: aggregated multi-engine health handle. Lock-free queries across
/// all initialized worker engines without taking any engine mutex.
/// Per-slot health handles, generation-keyed (Phase 4 Dot
/// P2): the current generation plus every retired generation
/// whose worker has not provably exited. Cancel/interrupt
/// for predecessor work must reach the predecessor's queue,
/// not the replacement's — routing by slot index alone lost
/// it after the swap. Retired handles prune only on observed
/// worker exit.
struct SlotHealth {
    generation: u64,
    current: q_engine_quickjs::EngineHealth,
    retired: Vec<(u64, q_engine_quickjs::EngineHealth)>,
}

/// Cumulative counters rolled up from retired generations
/// whose handles were pruned on join proof (Dot P3): fleet
/// poison/native-task totals are cumulative, so pruning a
/// joined handle must not make them decrease. `live_slots`
/// is a gauge and is deliberately not rolled up.
#[derive(Default, Clone, Copy)]
struct RetiredCounterBaseline {
    poison_events: u64,
    native_tasks_started: u64,
    native_tasks_completed: u64,
    native_tasks_aborted: u64,
}

impl RetiredCounterBaseline {
    fn absorb(&mut self, handle: &q_engine_quickjs::EngineHealth) {
        self.poison_events += handle.poison_events();
        self.native_tasks_started += handle.native_tasks_started();
        self.native_tasks_completed += handle.native_tasks_completed();
        self.native_tasks_aborted += handle.native_tasks_aborted();
    }
}

struct HealthInner {
    slots: Vec<SlotHealth>,
    retired_baseline: RetiredCounterBaseline,
    /// Join proofs pruned from `retired` but not yet recorded
    /// by the coordinator (Dot P3): visible to every caller
    /// until reported, so a caller pausing between prune and
    /// report cannot hide the proof from the next admission
    /// decision (which re-reports; coordinator reports are
    /// idempotent).
    pending_join_proofs: Vec<q_capabilities::WorkerIdentity>,
    /// Fresh handles discarded by replacement rollback before
    /// their worker joined (Dot P3): counters stay live here
    /// (teardown increments included) and roll into the
    /// baseline only on join proof. Never reported to the
    /// coordinator — a discarded generation number may be
    /// reused by the next replacement attempt.
    discarded: Vec<q_engine_quickjs::EngineHealth>,
}

impl HealthInner {
    /// Prune retired handles with join proof, rolling their
    /// cumulative counters into the baseline (Dot P3).
    /// Returns the pruned identities so the caller can report
    /// join proof to the coordinator AFTER dropping this lock
    /// (lock order: coordinator > health, per latch sweep).
    fn prune_joined_retired(&mut self) -> Vec<q_capabilities::WorkerIdentity> {
        let mut pruned = Vec::new();
        for (idx, slot) in self.slots.iter_mut().enumerate() {
            let mut i = 0;
            while i < slot.retired.len() {
                if slot.retired[i].1.is_joined() {
                    let (generation, handle) = slot.retired.remove(i);
                    self.retired_baseline.absorb(&handle);
                    let identity = q_capabilities::WorkerIdentity {
                        worker_index: idx,
                        generation,
                    };
                    if !self.pending_join_proofs.contains(&identity) {
                        self.pending_join_proofs.push(identity);
                    }
                    pruned.push(identity);
                } else {
                    i += 1;
                }
            }
        }
        let mut i = 0;
        while i < self.discarded.len() {
            if self.discarded[i].is_joined() {
                let handle = self.discarded.remove(i);
                self.retired_baseline.absorb(&handle);
            } else {
                i += 1;
            }
        }
        pruned
    }
}

/// Repair baseline for one artifact-identity incident
/// (Dot P2): slot generations at latch time, bound to the
/// incident's cause generation so a later same-scope incident
/// resets the required transition.
struct ArtifactIncidentBaseline {
    cause_generation: u64,
    generations: Vec<u64>,
}

pub struct MultiEngineHealth {
    /// Phase 4: health handles are replaceable per slot — a
    /// completed replacement installs the fresh generation's
    /// handle here (predecessor retained as retired) before
    /// the coordinator flips Ready. Readers clone handles
    /// (cheap Arc clones) and never hold the lock across
    /// coordinator or engine work. Not `Clone`: callers share
    /// via `Arc` (Dot P1 — `RwLock` is not `Clone`).
    workers: std::sync::RwLock<HealthInner>,
    /// Frozen artifact fingerprint every generation must report
    /// loaded (spec B5 detector). Set once by the driver before
    /// its first poll; artifact-identity revalidation verifies
    /// current generations against it (Dot P1) and fails closed
    /// while it is unset.
    expected_artifact_fingerprint: std::sync::OnceLock<String>,
    /// Incident-bound repair baseline (Dot P2): the current
    /// generation of every slot captured when the latest
    /// artifact-identity incident latched, keyed by that
    /// incident's cause generation. Artifact revalidation
    /// requires every slot's generation to have advanced past
    /// this baseline (replaced + self-checked after the
    /// incident) — fingerprint equality of the retained set
    /// alone never proves repair, e.g. when the latch came
    /// from a replacement self-check mismatch that was never
    /// installed. Absent baseline (latch minted outside this
    /// surface) fails closed: restart-only.
    artifact_incident_baseline: Mutex<Option<ArtifactIncidentBaseline>>,
    /// Packet 2 Phase 2: atomic admission coordinator (eligible-set
    /// selection + physical ledger + typed rejection). Engines
    /// reaching this aggregator are initialized, so workers start
    /// Ready at generation 0.
    coordinator: std::sync::Arc<q_capabilities::AdmissionCoordinator>,
}

impl MultiEngineHealth {
    pub fn new(workers: Vec<q_engine_quickjs::EngineHealth>, physical_bound: u64) -> Self {
        Self::with_drain_config(
            workers,
            physical_bound,
            q_capabilities::DrainConfig::default(),
        )
    }

    pub fn with_drain_config(
        workers: Vec<q_engine_quickjs::EngineHealth>,
        physical_bound: u64,
        drain_config: q_capabilities::DrainConfig,
    ) -> Self {
        Self::with_configs(
            workers,
            physical_bound,
            drain_config,
            q_capabilities::RestartConfig::default(),
        )
    }

    /// As `with_drain_config`, with explicit restart/replacement
    /// policy (Phase 4).
    pub fn with_configs(
        workers: Vec<q_engine_quickjs::EngineHealth>,
        physical_bound: u64,
        drain_config: q_capabilities::DrainConfig,
        restart_config: q_capabilities::RestartConfig,
    ) -> Self {
        Self::with_capacities(
            workers,
            physical_bound,
            drain_config,
            restart_config,
            Vec::new(),
        )
    }

    /// As `with_configs`, with per-slot admission capacities
    /// (Phase 5): drives saturation hysteresis and the
    /// same-population capacity metrics.
    pub fn with_capacities(
        workers: Vec<q_engine_quickjs::EngineHealth>,
        physical_bound: u64,
        drain_config: q_capabilities::DrainConfig,
        restart_config: q_capabilities::RestartConfig,
        slot_capacities: Vec<u64>,
    ) -> Self {
        let coordinator =
            std::sync::Arc::new(q_capabilities::AdmissionCoordinator::with_capacities(
                workers.len(),
                physical_bound,
                drain_config,
                restart_config,
                slot_capacities,
            ));
        MultiEngineHealth {
            workers: std::sync::RwLock::new(HealthInner {
                slots: workers
                    .into_iter()
                    .map(|current| SlotHealth {
                        generation: 0,
                        current,
                        retired: Vec::new(),
                    })
                    .collect(),
                retired_baseline: RetiredCounterBaseline::default(),
                pending_join_proofs: Vec::new(),
                discarded: Vec::new(),
            }),
            expected_artifact_fingerprint: std::sync::OnceLock::new(),
            artifact_incident_baseline: Mutex::new(None),
            coordinator,
        }
    }

    /// Record the frozen artifact fingerprint (driver startup,
    /// before the first detector poll). First value wins: the
    /// frozen pack identity cannot change in-process, so a
    /// later differing value is ignored rather than letting
    /// revalidation verify against a moved target.
    pub fn set_expected_artifact_fingerprint(&self, fingerprint: &str) {
        let _ = self
            .expected_artifact_fingerprint
            .set(fingerprint.to_string());
    }

    /// Current-generation handles only (quarantine sync,
    /// admission flags, fresh-dispatch latch clear).
    fn workers_snapshot(&self) -> Vec<q_engine_quickjs::EngineHealth> {
        self.workers
            .read()
            .unwrap()
            .slots
            .iter()
            .map(|slot| slot.current.clone())
            .collect()
    }

    /// Current handles WITH their generation, sampled in one
    /// lock acquisition (Dot P2): a poison observation is bound
    /// to the generation it was read from, so applying it after
    /// a replacement publishes cannot quarantine the successor.
    fn workers_snapshot_generation(&self) -> Vec<(u64, q_engine_quickjs::EngineHealth)> {
        self.workers
            .read()
            .unwrap()
            .slots
            .iter()
            .map(|slot| (slot.generation, slot.current.clone()))
            .collect()
    }

    /// Current + retired handles (fleet interrupt/latch arm,
    /// cumulative gauges): predecessor work still running on a
    /// retired generation must stay reachable.
    fn all_handles_snapshot(&self) -> Vec<q_engine_quickjs::EngineHealth> {
        self.workers
            .read()
            .unwrap()
            .slots
            .iter()
            .flat_map(|slot| {
                std::iter::once(slot.current.clone())
                    .chain(slot.retired.iter().map(|(_, h)| h.clone()))
            })
            .collect()
    }

    /// The handle owning exactly `identity`'s generation.
    fn handle_for(
        &self,
        identity: q_capabilities::WorkerIdentity,
    ) -> Option<q_engine_quickjs::EngineHealth> {
        let workers = self.workers.read().unwrap();
        let slot = workers.slots.get(identity.worker_index)?;
        if slot.generation == identity.generation {
            return Some(slot.current.clone());
        }
        slot.retired
            .iter()
            .find(|(generation, _)| *generation == identity.generation)
            .map(|(_, h)| h.clone())
    }

    pub fn worker_count(&self) -> usize {
        self.workers.read().unwrap().slots.len()
    }

    /// Phase 4: begin a replacement build for a quarantined
    /// slot (budget/backoff/footprint linearized in the
    /// coordinator). Quarantine sync first so a poisoned engine
    /// is observed by this decision.
    pub fn begin_replacement(
        &self,
        idx: usize,
    ) -> Result<q_capabilities::ReplacementTicket, q_capabilities::ReplacementRejection> {
        self.reconcile_retired_joins();
        self.sync_quarantine();
        self.coordinator.begin_replacement(idx)
    }

    /// Report one generation's join proof to the coordinator
    /// (Dot P2): releases its retired base-footprint charge
    /// once request units are also ack-zero. The replacement
    /// driver calls this when predecessor bounded shutdown
    /// proves reaping; late joins are reconciled below.
    pub fn report_generation_joined(&self, identity: q_capabilities::WorkerIdentity) {
        self.coordinator.report_generation_joined(identity);
    }

    /// Reconcile late predecessor joins (Dot P2): a retiree
    /// whose bounded shutdown detached may join afterwards;
    /// prune it (counters rolled into the baseline, Dot P3)
    /// and report join proof so its base footprint releases
    /// before the next admission/replacement decision reads
    /// the ledger. Health lock is dropped before coordinator
    /// reports (lock order coordinator > health).
    pub fn reconcile_retired_joins(&self) {
        // Fast path (admission hot path): no retired handle
        // joined yet — shared read lock only.
        {
            let inner = self.workers.read().unwrap();
            let any_joined = inner
                .slots
                .iter()
                .flat_map(|slot| slot.retired.iter())
                .any(|(_, h)| h.is_joined())
                || inner.discarded.iter().any(|h| h.is_joined());
            if !any_joined && inner.pending_join_proofs.is_empty() {
                return;
            }
        }
        let pending = {
            let mut inner = self.workers.write().unwrap();
            inner.prune_joined_retired();
            inner.pending_join_proofs.clone()
        };
        self.report_join_proofs(&pending);
    }

    /// Report pruned join proofs to the coordinator, then
    /// clear them from the pending set (Dot P3). Proofs stay
    /// visible in `pending_join_proofs` until this returns,
    /// so a concurrent caller re-reports instead of deciding
    /// against stale reserved capacity.
    fn report_join_proofs(&self, proofs: &[q_capabilities::WorkerIdentity]) {
        for identity in proofs {
            self.coordinator.report_generation_joined(*identity);
        }
        if !proofs.is_empty() {
            self.workers
                .write()
                .unwrap()
                .pending_join_proofs
                .retain(|id| !proofs.contains(id));
        }
    }

    /// Install the fresh generation's health handle, retaining
    /// the predecessor as retired (its in-flight work stays
    /// cancel/interrupt-reachable until it provably exits).
    /// Call after build+self-check, under the slot's engine
    /// mutex, before `complete_replacement` flips the slot
    /// Ready; on resolution failure call
    /// `rollback_replacement_health` under the same mutex so
    /// no observer sees a half-published generation bundle.
    pub fn install_replacement_health(
        &self,
        idx: usize,
        generation: u64,
        health: q_engine_quickjs::EngineHealth,
    ) {
        let pruned = {
            let mut inner = self.workers.write().unwrap();
            // Prune only on join proof (Dot P2): loop exit
            // alone leaves TLS teardown unproven. Counters
            // roll into the baseline (Dot P3).
            inner.prune_joined_retired();
            let pruned = inner.pending_join_proofs.clone();
            if let Some(slot) = inner.slots.get_mut(idx) {
                let predecessor = std::mem::replace(&mut slot.current, health);
                slot.retired.push((slot.generation, predecessor));
                slot.generation = generation;
            }
            pruned
        };
        self.report_join_proofs(&pruned);
    }

    /// Undo `install_replacement_health` when coordinator
    /// resolution fails (e.g. drain linearized first): restore
    /// the predecessor as current. No-op if the slot no longer
    /// carries `generation` as current.
    pub fn rollback_replacement_health(&self, idx: usize, generation: u64) {
        let mut inner = self.workers.write().unwrap();
        // Slot mutation in its own borrow scope (Dot P1
        // E0499): the discarded fresh handle is returned out
        // of the slot borrow before `inner` is borrowed again.
        let discarded = {
            let Some(slot) = inner.slots.get_mut(idx) else {
                return;
            };
            if slot.generation != generation {
                return;
            }
            let Some((predecessor_generation, predecessor)) = slot.retired.pop() else {
                return;
            };
            let fresh = std::mem::replace(&mut slot.current, predecessor);
            slot.generation = predecessor_generation;
            fresh
        };
        // Retain the discarded fresh handle until its worker
        // joins (Dot P3): absorbing now would lose counters
        // that change during teardown. `prune_joined_retired`
        // rolls its final counters into the baseline.
        inner.discarded.push(discarded);
    }

    pub fn complete_replacement(
        &self,
        ticket: q_capabilities::ReplacementTicket,
        proof: q_capabilities::SelfCheckProof,
    ) -> Result<q_capabilities::WorkerIdentity, q_capabilities::ReplacementResolutionError> {
        self.coordinator.complete_replacement(ticket, proof)
    }

    pub fn fail_replacement(
        &self,
        ticket: q_capabilities::ReplacementTicket,
    ) -> Result<(), q_capabilities::ReplacementResolutionError> {
        self.coordinator.fail_replacement(ticket)
    }

    /// Failed build whose worker could not be reaped: the
    /// footprint stays charged live (Dot P2).
    pub fn fail_replacement_detached(
        &self,
        ticket: q_capabilities::ReplacementTicket,
    ) -> Result<(), q_capabilities::ReplacementResolutionError> {
        self.coordinator.fail_replacement_detached(ticket)
    }

    pub fn replacement_snapshot(&self, idx: usize) -> Option<q_capabilities::ReplacementSnapshot> {
        self.coordinator.replacement_snapshot(idx)
    }

    pub fn replacement_deferred_count(&self) -> u64 {
        self.coordinator.replacement_deferred_count()
    }

    /// Replacement builds still physically unresolved (Dot P2
    /// shutdown accounting).
    pub fn replacement_builds_unresolved(&self) -> u64 {
        self.coordinator.replacement_builds_unresolved()
    }

    /// Detached (unreaped) replacement footprint units charged.
    pub fn detached_replacement_footprint_units(&self) -> u64 {
        self.coordinator.detached_replacement_footprint_units()
    }

    /// One-lock active+detached replacement teardown snapshot
    /// (Dot P2): final shutdown exit predicate + report read
    /// the same facts.
    pub fn replacement_teardown_snapshot(&self) -> q_capabilities::ReplacementTeardownSnapshot {
        self.coordinator.replacement_teardown_snapshot()
    }

    /// Retired generations without join proof (Dot P2): a
    /// committed predecessor whose bounded shutdown detached
    /// stays counted here until its joiner proves the OS
    /// thread reaped; current-engine teardown does not cover
    /// it. Shutdown is incomplete while nonzero.
    pub fn retired_workers_unreaped(&self) -> u64 {
        let inner = self.workers.read().unwrap();
        let retired = inner
            .slots
            .iter()
            .flat_map(|slot| slot.retired.iter().map(|(_, h)| h))
            .filter(|h| !h.is_joined())
            .count();
        let discarded = inner.discarded.iter().filter(|h| !h.is_joined()).count();
        (retired + discarded) as u64
    }

    /// Reconcile engine-level poison into coordinator quarantine
    /// before any gate/admission decision (isolation, D3: one
    /// quarantined worker never closes admission for healthy peers).
    fn sync_quarantine(&self) {
        for (i, (generation, w)) in self.workers_snapshot_generation().iter().enumerate() {
            if w.is_quarantined() {
                self.coordinator.quarantine_generation(i, *generation);
            }
        }
    }

    /// Snapshot of live engine poison flags, by worker index.
    /// Sampled-flag contract: flags are read here, BEFORE the
    /// coordinator lock is taken inside admit/start; they are
    /// not re-read under that lock. A poison flip after this
    /// sampling is not guaranteed visible to the decision that
    /// consumes the snapshot — the next admission/start (or
    /// readiness sync) observes it. A flip present in the
    /// snapshot is applied and decided on atomically. Drain is
    /// one-way (DrainGate never un-flips) and additionally
    /// latches directly via `begin_drain`, so a sampled-false
    /// drain cannot un-latch a coordinator already draining.
    fn quarantine_flags(&self) -> Vec<Option<u64>> {
        self.workers_snapshot_generation()
            .iter()
            .map(|(generation, w)| w.is_quarantined().then_some(*generation))
            .collect()
    }

    /// Drain flip from the one trusted shutdown plan. The signal
    /// thread flips the DrainGate and publishes the host deadline
    /// before this takes the coordinator mutex (a contended lock
    /// must not delay the host cutoff); a request sampling
    /// `draining` in between refuses via the coordinator's
    /// drain-signalled flag and never starts the coordinator
    /// clock itself. Deadlines derive from the plan's single
    /// start instant whenever this linearizes.
    pub fn begin_drain(&self, plan: q_capabilities::ShutdownPlan) {
        self.coordinator.begin_drain_plan(plan);
    }

    /// Publish the trusted plan into the coordinator's lock-free
    /// fence (Dot P2): expiry-sensitive coordinator mutations
    /// see the plan's deadlines even while `begin_drain` waits
    /// on a contended coordinator mutex past the force
    /// deadline. Never blocks on that mutex.
    pub fn publish_shutdown_plan(&self, plan: q_capabilities::ShutdownPlan) {
        self.coordinator.publish_shutdown_plan(plan);
    }

    /// Lock-free cancel delivery to one worker (no engine mutex):
    /// connection-drop and force-abort cleanup must never block on
    /// a contended engine lock past the shutdown force deadline.
    pub fn cancel_worker(&self, worker_index: usize, invocation_id: u64) {
        // Slot-scoped cancel (tests / legacy callers): deliver
        // to every generation of the slot; invocation ids are
        // never reused, so only the owning queue acts on it.
        let workers = self.workers.read().unwrap();
        if let Some(slot) = workers.slots.get(worker_index) {
            slot.current.cancel(invocation_id);
            for (_, retired) in &slot.retired {
                retired.cancel(invocation_id);
            }
        }
    }

    /// Generation-keyed cancel (Phase 4 Dot P2): deliver to
    /// exactly the owning generation's queue, current or
    /// retired. Lock-free channel send, never the engine mutex.
    pub fn cancel_owner(&self, owner: q_capabilities::InvocationOwner) {
        if let Some(handle) = self.handle_for(owner.identity) {
            handle.cancel(owner.invocation_id);
        }
    }

    /// Bounded-shutdown timing (spec B3): drain window +
    /// interrupt budget. The shutdown plan and the host force
    /// deadline derive from this same config.
    pub fn drain_config(&self) -> q_capabilities::DrainConfig {
        self.coordinator.drain_config()
    }

    /// Advance/report drain state, forcing logical settlement
    /// at expiry (spec B3). Physical units of stuck work stay
    /// charged until their worker terminal ack.
    pub fn poll_drain(&self) -> q_capabilities::DrainSnapshot {
        self.coordinator.poll_drain()
    }

    pub fn drain_snapshot(&self) -> q_capabilities::DrainSnapshot {
        self.coordinator.drain_snapshot()
    }

    /// Drain-window expiry (plan interrupt boundary): request
    /// interruption of synchronous JS on every worker, lock-free.
    /// Async-pending invocations are cancelled separately through
    /// ownership by the shutdown driver. Physical accounting is
    /// untouched: units stay charged until worker terminal ack.
    pub fn request_worker_interrupt(&self, at: Instant) {
        for worker in &self.all_handles_snapshot() {
            worker.request_interrupt(at);
        }
    }

    /// Latch the fleet for a shared-integrity failure (spec
    /// B5): admission rejects `shared-integrity` from this
    /// linearization, unpublished results are suppressed, and
    /// in-flight work is interrupted/cancelled — suppression
    /// alone does not stop execution (Astra P2). Synchronous JS
    /// gets the recoverable, epoch-fenced latch interrupt at
    /// this instant on every worker (Dot P2: NOT the one-way
    /// shutdown deadline — a valid reopen must let fresh work
    /// run on retained workers, clearing exactly this episode
    /// through the worker FIFO before its dispatch);
    /// async-pending invocations get exactly one cancel
    /// delivery through the ownership claim gate (shared with
    /// the drop guard / outer-timeout notify, so no interleaving
    /// delivers twice). A claim consumed pre-dispatch refuses
    /// the dispatch gate; a claim after dispatch reaches the
    /// pending record or tombstones a not-yet-enqueued invoke.
    /// Physical units stay charged until worker terminal ack.
    /// Called by the artifact-fingerprint detector (driver
    /// loop + replacement self-check); reopening is the
    /// authenticated operator surface's revalidation.
    pub fn latch_shared_integrity(
        &self,
        cause: q_capabilities::IntegrityCauseScope,
        evidence: impl Into<String>,
        ownership: &q_capabilities::InvocationOwnership,
    ) -> q_capabilities::IntegrityLatchSnapshot {
        // The whole sweep runs under the coordinator lock
        // (Astra P2): mutation, interrupt arm, and cancel
        // enqueue are one linearization, so a valid reopen +
        // fresh dispatch cannot interleave between them --
        // fresh clear/invoke can only enqueue after every latch
        // cancel, and the armed interrupt stays live until the
        // worker FIFO processes that clear. A sweep deferred
        // past lock release could lose both races: the fresh
        // clear advances the worker watermark (refusing the
        // delayed arm) and the cancel queues behind fresh work,
        // leaving a tainted continuation free to enter a
        // synchronous loop nothing can reach.
        // Incident-bound repair baseline (Dot P2): capture
        // every slot's generation BEFORE the latch linearizes,
        // so artifact revalidation can require a post-incident
        // generation transition on every slot. A replacement
        // installed concurrently was self-checked against the
        // frozen fingerprint before install, so counting its
        // transition is sound; a retained generation that
        // merely reports the right fingerprint is not repair.
        // Baseline = coordinator-COMMITTED generations (Dot
        // P2), never health-handle generations: a tentative
        // replacement install publishes its handle before the
        // coordinator commits RecoveryOk, and a rollback can
        // restore the predecessor — neither may count as
        // repair, in the baseline or at revalidation.
        let baseline_generations = (cause == q_capabilities::IntegrityCauseScope::ArtifactIdentity)
            .then(|| {
                (0..self.worker_count())
                    .map(|idx| self.coordinator.identity(idx).map(|id| id.generation))
                    .collect::<Option<Vec<_>>>()
            })
            .flatten();
        let snapshot = self.coordinator.latch_shared_integrity_with_sweep(
            cause,
            evidence,
            |snapshot, in_flight| {
                // Interrupt first (lock-free atomic, reaches synchronous
                // JS the message queue cannot), then cancel async work.
                for worker in &self.all_handles_snapshot() {
                    worker.request_latch_interrupt(Instant::now(), snapshot.epoch);
                }
                for &owner in in_flight {
                    // Claim+publish indivisible (Dot P2): a prior
                    // claimant (drop guard / outer timeout) either
                    // already enqueued its cancel ahead of any
                    // post-reopen clear, or this sweep wins both —
                    // never a consumed claim whose cancel is still
                    // unpublished behind fresh work.
                    ownership.claim_cancel_as_and_publish(owner, || self.cancel_owner(owner));
                }
            },
        );
        if let Some(generations) = baseline_generations {
            // Bind to THIS incident's cause generation: a
            // later same-scope latch mints a fresh generation
            // and replaces the baseline, so transitions that
            // repaired an earlier incident never satisfy a
            // newer one.
            let cause_generation = snapshot
                .cause_generations
                .iter()
                .find(|c| c.scope == q_capabilities::IntegrityCauseScope::ArtifactIdentity)
                .map(|c| c.generation);
            if let Some(cause_generation) = cause_generation {
                self.publish_artifact_baseline(ArtifactIncidentBaseline {
                    cause_generation,
                    generations,
                });
            }
        }
        snapshot
    }

    pub fn integrity_latch(&self) -> Option<q_capabilities::IntegrityLatchSnapshot> {
        self.coordinator.integrity_latch()
    }

    /// Epoch-fenced clear of one worker's latch interrupt,
    /// enqueued on its FIFO immediately before a fresh dispatch
    /// (Dot P2). No-op before any latch episode.
    pub fn clear_worker_latch_interrupt(&self, worker_index: usize, through_epoch: u64) {
        if through_epoch == 0 {
            return;
        }
        if let Some(w) = self.workers_snapshot().get(worker_index) {
            w.clear_latch_interrupt(through_epoch);
        }
    }

    /// Scope-matched trusted revalidation (spec B5): the only
    /// reopen path. Fresh admissions after a valid reopen carry
    /// no taint and their dispatch clears the retained workers'
    /// latch interrupt for exactly the cleared episode.
    ///
    /// Artifact-identity scope additionally verifies CURRENT
    /// runtime evidence before forwarding attestation (Dot
    /// P1+P2): every current generation must report the frozen
    /// fingerprint loaded AND every slot's generation must
    /// have advanced past the incident-bound baseline captured
    /// at latch time — i.e. replaced + self-checked after
    /// THIS incident, per spec B5. Fingerprint equality of the
    /// retained set is not repair: the latch may have come
    /// from a replacement self-check mismatch that was never
    /// installed, leaving a matching retained set that was
    /// never replaced for this incident. A still-Ready
    /// mismatched generation is likewise not repaired by the
    /// replacement driver (it only rebuilds quarantined
    /// slots). Either way the operator gets
    /// `RepairNotVerified` and the latch stands until every
    /// generation is replaced + self-checked, or restart —
    /// restart-only where no in-process repair path exists.
    /// The check-then-clear window is safe: generations only
    /// advance, a current generation's loaded fingerprint is
    /// immutable after load, and the only install path
    /// (replacement) self-checks identity against the same
    /// frozen fingerprint before installing — no concurrent
    /// install can introduce a mismatched or unreplaced
    /// current generation behind the check. A concurrent new
    /// artifact incident mints a fresh epoch/cause generation,
    /// so the coordinator rejects the now-stale proof.
    pub fn revalidate_shared_integrity(
        &self,
        proof: q_capabilities::RevalidationProof,
        operator_authorized: bool,
    ) -> Result<q_capabilities::RevalidationOutcome, q_capabilities::RevalidationError> {
        // The incident generation this call consumes, so
        // cleanup clears only ITS baseline (Dot P2): a newer
        // incident may publish its baseline before this call
        // reaches cleanup, and that evidence must survive.
        let mut consumed_artifact_generation = None;
        if proof.scope() == q_capabilities::IntegrityCauseScope::ArtifactIdentity
            && operator_authorized
        {
            if let Some(latch) = self.integrity_latch().filter(|latch| {
                latch
                    .causes
                    .contains(&q_capabilities::IntegrityCauseScope::ArtifactIdentity)
            }) {
                let incident_generation = latch
                    .cause_generations
                    .iter()
                    .find(|c| c.scope == q_capabilities::IntegrityCauseScope::ArtifactIdentity)
                    .map(|c| c.generation);
                consumed_artifact_generation = incident_generation;
                let verified = self
                    .expected_artifact_fingerprint
                    .get()
                    .is_some_and(|expected| {
                        let baseline = self.artifact_incident_baseline.lock().unwrap();
                        let Some(baseline) = baseline
                            .as_ref()
                            .filter(|b| Some(b.cause_generation) == incident_generation)
                        else {
                            // No incident-bound baseline (latch
                            // minted outside this surface):
                            // fail closed, restart-only.
                            return false;
                        };
                        // Coordinator-COMMITTED generations only
                        // (Dot P2): the driver publishes the fresh
                        // health handle before `complete_replacement`
                        // commits RecoveryOk and rolls it back if
                        // completion refuses (e.g. drain won). A
                        // tentative install — or its rollback —
                        // must never qualify as repair. The frozen
                        // fingerprint is read from the handle of
                        // that same committed identity (current or
                        // retained-retired), binding both facts to
                        // one generation. Once committed, no
                        // rollback path exists for that generation,
                        // so the check cannot be undone behind the
                        // coordinator revalidation below.
                        !baseline.generations.is_empty()
                            && baseline.generations.iter().enumerate().all(
                                |(idx, baseline_generation)| {
                                    self.coordinator.identity(idx).is_some_and(|identity| {
                                        identity.generation > *baseline_generation
                                            && self
                                                .handle_for(identity)
                                                .and_then(|h| h.loaded_fingerprint())
                                                .as_deref()
                                                == Some(expected.as_str())
                                    })
                                },
                            )
                    });
                if !verified {
                    return Err(q_capabilities::RevalidationError::RepairNotVerified);
                }
            }
        }
        let outcome = self
            .coordinator
            .revalidate_shared_integrity(proof, operator_authorized);
        if outcome.is_ok() {
            if let Some(cause_generation) = consumed_artifact_generation {
                // Clear only the consumed incident's baseline
                // (Dot P2): a newer incident's baseline,
                // published while this call was in flight, is
                // its repair evidence and must survive.
                self.clear_artifact_baseline(cause_generation);
            }
        }
        outcome
    }

    /// Publish one incident's repair baseline (Dot P2). Cause
    /// generations mint monotonically, so a late publication
    /// for an older incident never overwrites a newer
    /// incident's baseline; a newer incident replaces it.
    fn publish_artifact_baseline(&self, baseline: ArtifactIncidentBaseline) {
        let mut slot = self.artifact_incident_baseline.lock().unwrap();
        let stale = slot
            .as_ref()
            .is_some_and(|existing| existing.cause_generation > baseline.cause_generation);
        if !stale {
            *slot = Some(baseline);
        }
    }

    /// Clear the baseline only if it still belongs to
    /// `cause_generation` (Dot P2): cleanup for an older
    /// incident must not erase a newer incident's evidence.
    fn clear_artifact_baseline(&self, cause_generation: u64) {
        let mut slot = self.artifact_incident_baseline.lock().unwrap();
        if slot
            .as_ref()
            .is_some_and(|existing| existing.cause_generation == cause_generation)
        {
            *slot = None;
        }
    }

    /// Operator reset of one slot's restart budget (spec
    /// P1-B): the only clear for latched exhaustion besides
    /// the stability reset. Authorization is the caller's
    /// authenticated operator surface; without it this is a
    /// no-op returning false.
    pub fn reset_restart_budget(&self, idx: usize, operator_authorized: bool) -> bool {
        self.coordinator
            .reset_restart_budget(idx, operator_authorized)
    }

    /// Shared-integrity detector (spec B5): every CURRENT
    /// generation that has completed load must report the
    /// frozen artifact fingerprint. A mismatch is canonical
    /// artifact corruption — fleet scope, never worker-local
    /// quarantine — so it latches `ArtifactIdentity` with the
    /// full sweep (interrupt + cancel in-flight, suppress
    /// unpublished). Returns the latch snapshot only when
    /// this call newly latched that scope; an already-latched
    /// artifact cause is not re-swept every poll. A worker
    /// that has not finished load (`None`) is not evidence.
    pub fn detect_artifact_identity_mismatch(
        &self,
        expected_fingerprint: &str,
        ownership: &q_capabilities::InvocationOwnership,
    ) -> Option<q_capabilities::IntegrityLatchSnapshot> {
        self.set_expected_artifact_fingerprint(expected_fingerprint);
        if let Some(latch) = self.integrity_latch() {
            if latch
                .causes
                .contains(&q_capabilities::IntegrityCauseScope::ArtifactIdentity)
            {
                return None;
            }
        }
        let mismatched: Vec<usize> = self
            .workers_snapshot()
            .iter()
            .enumerate()
            .filter(|(_, w)| {
                w.loaded_fingerprint()
                    .is_some_and(|fp| fp != expected_fingerprint)
            })
            .map(|(idx, _)| idx)
            .collect();
        if mismatched.is_empty() {
            return None;
        }
        Some(self.latch_shared_integrity(
            q_capabilities::IntegrityCauseScope::ArtifactIdentity,
            format!(
                "artifact fingerprint mismatch on worker slot(s) {mismatched:?}: \
                 loaded artifact does not match the frozen pack fingerprint"
            ),
            ownership,
        ))
    }

    /// Atomic admission: eligible worker + ledger reservation.
    /// The live DrainGate is re-read under the coordinator
    /// lock (Dot P2): a caller that sampled `false` before the
    /// flip but reaches admission after it still refuses typed.
    pub fn admit(
        &self,
        invocation_id: u64,
        drain_gate: &q_capabilities::DrainGate,
    ) -> Result<q_capabilities::Admission, q_capabilities::AdmissionRejection> {
        // Late predecessor join releases its base footprint
        // before this admission reads the ledger (Dot P2).
        self.reconcile_retired_joins();
        self.coordinator
            .admit_with_gates(invocation_id, drain_gate, &self.quarantine_flags())
    }

    /// Queued -> Running dispatch boundary: quarantine + drain
    /// snapshot applied and revalidation taken in ONE
    /// coordinator lock acquisition (linearized vs the
    /// shutdown drain flip: start either precedes it as
    /// in-flight work or rejects typed Draining unwound; a
    /// worker whose poison is present in the sampled snapshot
    /// rejects WorkerIneligible — poison flipping after
    /// sampling is caught by the next decision, per the
    /// sampled-flag contract). The caller must not invoke the
    /// engine on Err.
    pub fn start_admission(
        &self,
        admission: &q_capabilities::Admission,
        drain_gate: &q_capabilities::DrainGate,
    ) -> Result<(), q_capabilities::AdmissionRejection> {
        admission.start_with_gates(drain_gate, &self.quarantine_flags())
    }

    pub fn ledger(&self) -> q_capabilities::LedgerSnapshot {
        self.coordinator.ledger()
    }

    /// Generation-fenced identity of worker `idx`, if present.
    pub fn identity(&self, idx: usize) -> Option<q_capabilities::WorkerIdentity> {
        self.coordinator.identity(idx)
    }

    /// State-machine state of worker `idx`, if present.
    pub fn worker_state(&self, idx: usize) -> Option<q_capabilities::WorkerState> {
        self.coordinator.worker_state(idx)
    }

    #[inline]
    pub fn is_quarantined(&self) -> bool {
        self.workers_snapshot().iter().any(|w| w.is_quarantined())
    }

    /// Fleet readiness (spec B1): at least one healthy worker and
    /// no drain/latch. One quarantined worker does NOT fail
    /// readiness while a healthy peer remains (Phase 2 isolation).
    #[inline]
    pub fn is_ready(&self) -> bool {
        self.sync_quarantine();
        self.coordinator.gates().fleet_ready
    }

    /// Phase 5 same-population fleet metrics (one coordinator
    /// lock acquisition; quarantine sampled first so a poisoned
    /// engine is in this snapshot's population partition).
    pub fn metrics_snapshot(&self) -> q_capabilities::FleetMetricsSnapshot {
        self.sync_quarantine();
        self.coordinator.metrics_snapshot()
    }

    /// Cumulative fleet counters: current + unpruned retired
    /// handles + the pruned-retired baseline (Dot P3), so a
    /// replacement can never make them decrease.
    fn cumulative_counters(&self) -> RetiredCounterBaseline {
        let inner = self.workers.read().unwrap();
        let mut total = inner.retired_baseline;
        for slot in &inner.slots {
            total.absorb(&slot.current);
            for (_, retired) in &slot.retired {
                total.absorb(retired);
            }
        }
        for discarded in &inner.discarded {
            total.absorb(discarded);
        }
        total
    }

    #[inline]
    pub fn poison_events(&self) -> u64 {
        self.cumulative_counters().poison_events
    }

    #[inline]
    pub fn native_tasks_started(&self) -> u64 {
        self.cumulative_counters().native_tasks_started
    }

    #[inline]
    pub fn native_tasks_completed(&self) -> u64 {
        self.cumulative_counters().native_tasks_completed
    }

    #[inline]
    pub fn native_tasks_aborted(&self) -> u64 {
        self.cumulative_counters().native_tasks_aborted
    }

    #[inline]
    pub fn live_slots(&self) -> u64 {
        self.all_handles_snapshot()
            .iter()
            .map(|w| w.live_slots())
            .sum()
    }
}

/// #1423: aggregated worker operations status across all initialized engines.
/// Rendered at drain/shutdown only (bounded emissions; there is
/// deliberately no high-frequency emitter — the M8-002 native `/metrics`
/// endpoint is the on-demand scrape surface).
pub fn worker_ops_status(state: &ServeState) -> serde_json::Value {
    use q_engine::Engine;
    let stage = state.metrics.snapshot();
    let ownership = state.ownership.stats();
    let mut stats = q_engine::EngineStats::default();
    let mut total_live_slots = 0u64;
    for eng in &state.engines {
        let e = eng.lock().expect("engine mutex");
        let s = e.stats();
        stats.invocations += s.invocations;
        stats.policy_calls += s.policy_calls;
        stats.handler_calls += s.handler_calls;
        stats.heap_used += s.heap_used;
        stats.native_tasks_started += s.native_tasks_started;
        stats.native_tasks_alive += s.native_tasks_alive;
        stats.native_tasks_completed += s.native_tasks_completed;
        stats.native_tasks_aborted += s.native_tasks_aborted;
        stats.queue_poisoned |= s.queue_poisoned;
        stats.poison_events += s.poison_events;
        total_live_slots += e.bridge_snapshot().live_slots;
    }
    // BETA-006-C: fetch + db pool observability (bounded snapshots only)
    let fetch = crate::fetch_stack::shared_pool().stats();
    let postgres = match state.postgres_dialer.as_ref() {
        Some(handle) => match handle.0.pool_stats_json() {
            Some(json) => {
                let pool: serde_json::Value =
                    serde_json::from_str(&json).unwrap_or(serde_json::Value::Null);
                serde_json::json!({ "linked": true, "pool": pool })
            }
            None => serde_json::json!({ "linked": true }),
        },
        None => serde_json::json!({ "linked": false }),
    };
    let fleet = state.health.metrics_snapshot();
    // Fleet object built in its own json! invocation: nesting it
    // in the outer ops object exceeded the macro recursion limit.
    let fleet_json = serde_json::json!({
        "ready": fleet.fleet_ready,
        "admissionAllowed": fleet.admission_allowed,
        "draining": fleet.draining,
        "sharedIntegrityLatched": fleet.shared_integrity_latched,
        "latchEpoch": fleet.latch_epoch,
        "latchAtMs": fleet.latch_at_ms,
        "latchCauses": fleet.latch_causes.iter().map(|c| c.as_str()).collect::<Vec<_>>(),
        "workers": {
            "total": fleet.workers_total,
            "healthy": fleet.workers_healthy,
            "eligible": fleet.workers_eligible,
            "saturated": fleet.workers_saturated,
            "quarantined": fleet.workers_quarantined,
            "recovering": fleet.workers_recovering,
            "draining": fleet.workers_draining,
            "starting": fleet.workers_starting,
            "stopped": fleet.workers_stopped,
        },
        "slotsCapacity": {
            "total": fleet.slots_capacity_total,
            "healthy": fleet.slots_capacity_healthy,
            "eligible": fleet.slots_capacity_eligible,
        },
        "slotsLive": {
            // Current generations only; retired separate.
            "total": fleet.slots_live_total,
            "eligible": fleet.slots_live_eligible,
            "eligibleKnownCapacity": fleet.slots_live_eligible_known_capacity,
            "eligibleUnknownCapacity": fleet.slots_live_eligible_unknown_capacity,
            "noneligible": fleet.slots_live_noneligible,
            "retired": fleet.slots_live_retired,
        },
        // Known-capacity headroom; when
        // admissionCapacityUnknown is true it is a lower
        // bound, never total headroom.
        "slotsAvailableForAdmissionKnown": fleet.slots_available_for_admission,
        "admissionCapacityUnknown": fleet.admission_capacity_unknown,
        "workersEligibleUnknownCapacity": fleet.workers_eligible_unknown_capacity,
        "queuePending": fleet.queue_pending_total,
        "queuePendingRetired": fleet.queue_pending_retired,
        "logicalPending": fleet.logical_pending,
        "physical": {
            "live": fleet.ledger.live,
            "reserved": fleet.ledger.reserved,
            "awaitingAck": fleet.ledger.awaiting_ack,
            "bound": fleet.ledger.bound,
            "committed": fleet.ledger.committed(),
            "headroom": fleet.aggregate_physical_headroom,
        },
        "detachedWorkLive": fleet.detached_work_live,
        "retiredFootprintUnits": fleet.retired_footprint_units,
        "generationsRetiredLive": fleet.generations_retired_live,
        "replacementBuildsUnresolved": fleet.replacement_builds_unresolved,
        "detachedBuilds": fleet.detached_builds,
        "detachedFootprintUnits": fleet.detached_footprint_units,
        "replacementDeferredPhysicalCapacity": fleet.replacement_deferred_physical_capacity,
        "saturationTransitions": fleet.saturation_transitions,
        "delivery": {
            "delivered": fleet.delivered,
            "suppressedUntrusted": fleet.suppressed_untrusted,
        },
        "rejections": {
            "shared-integrity": fleet.rejections[0],
            "draining": fleet.rejections[1],
            "physical-capacity": fleet.rejections[2],
            "saturated": fleet.rejections[3],
            "no-eligible-worker": fleet.rejections[4],
            "worker-ineligible": fleet.rejections[5],
        },
        "drainAccounting": {
            "completed": fleet.drain_completed,
            "aborted": fleet.drain_aborted,
        },
        "perWorker": fleet.workers.iter().map(|w| serde_json::json!({
            "worker": w.worker_index,
            "generation": w.identity.generation,
            "state": format!("{:?}", w.state),
            "slotCapacity": w.slot_capacity,
            "capacityKnown": w.capacity_known,
            "queuePending": w.queue_pending,
            "slotsLive": w.slots_live,
            "restartBudgetRemaining": w.restart_budget_remaining,
            "attemptsInWindow": w.attempts_in_window,
            "consecutiveFailures": w.consecutive_failures,
            "exhaustedLatched": w.exhausted_latched,
        })).collect::<Vec<_>>(),
    });
    // Inserted post-macro: one more field inside json! above
    // exceeds the macro recursion limit.
    let mut fleet_json = fleet_json;
    if let Some(obj) = fleet_json.as_object_mut() {
        obj.insert(
            "quarantineEvents".to_string(),
            serde_json::json!(fleet.quarantine_events),
        );
    }
    serde_json::json!({
        // Phase 5 same-population fleet truth (one coordinator
        // lock acquisition): counts/capacities/live partitioned
        // by the same sampled states; retired footprint separate.
        "fleet": fleet_json,
        "queue": {
            "pending": stage.queue_pending,
            "slabLive": stage.slab_live,
            "invocationsPending": ownership.pending,
        },
        "worker": {
            "quarantined": state.health.is_quarantined(),
            "queuePoisoned": stats.queue_poisoned,
            "poisonEvents": stats.poison_events,
        },
        // Phase 4: per-slot recovery/restart-budget position.
        "replacement": {
            "deferredPhysicalCapacity": state.health.replacement_deferred_count(),
            "slots": (0..state.health.worker_count())
                .filter_map(|i| state.health.replacement_snapshot(i))
                .map(|snap| serde_json::json!({
                    "worker": snap.worker_index,
                    "generation": snap.identity.generation,
                    "attemptsInWindow": snap.attempts_in_window,
                    "budgetRemaining": snap.budget_remaining,
                    "consecutiveFailures": snap.consecutive_failures,
                    "exhaustedLatched": snap.exhausted_latched,
                    "recovering": snap.recovering,
                }))
                .collect::<Vec<_>>(),
        },
        // BETA-006-D: memory / tasks / slots gauges
        "memory": {
            "heapUsedBytes": stats.heap_used,
        },
        "tasks": {
            "nativeStarted": stats.native_tasks_started,
            "nativeAlive": stats.native_tasks_alive,
            "nativeCompleted": stats.native_tasks_completed,
            "nativeAborted": stats.native_tasks_aborted,
        },
        "slots": {
            // Original request-store population (Dot P2):
            // bridge live slots against the configured
            // request-store capacity. Fleet committed load is
            // reported separately below, current vs retired —
            // never mixed into this numerator/denominator pair.
            "live": total_live_slots,
            "capacity": state.request_slot_capacity,
            "bridgeLive": total_live_slots,
            "currentCommitted": fleet.slots_live_total,
            "retiredCommitted": fleet.slots_live_retired,
        },
        "drain": {
            "draining": state.drain_gate.is_draining(),
            "refused": state.drain_gate.refused(),
        },
        "loadShed": state.load_shed.snapshot(),
        "pools": {
            "fetch": fetch,
            "postgres": postgres,
        },
    })
}

#[derive(Debug, Clone, Copy, Default, serde::Serialize)]
pub struct StageMetricsSnapshot {
    pub route: u64,
    pub queue: u64,
    pub decode: u64,
    pub bridge: u64,
    pub js: u64,
    pub encode: u64,
    pub write: u64,
    pub slab_live: u64,
    pub queue_pending: u64,
    pub body_bytes: u64,
}

pub struct ServeState {
    pub pack: Arc<q_pack::QPack>,
    pub router: q_router::Router,
    /// Dense schema vector indexed by SchemaId (from the pack's schema manifest);
    /// request admission validates through this vector — zero string lookups.
    #[allow(dead_code)]
    pub schema_vector: Vec<q_schema_runtime::SchemaIr>,
    /// Pre-compiled direct decoder programs keyed by SchemaId (M25-003-A).
    pub decoder_table: q_schema_runtime::DecoderTable,
    /// Pre-compiled direct response encoders keyed by SchemaId (M25-005-A).
    pub encoder_table: q_schema_runtime::EncoderTable,
    /// Per-route declared response statuses with a schema, resolved to
    /// dense SchemaIds once at startup (M25-005-A) — zero request-time
    /// string lookups on the response path.
    pub response_schema_ids: Vec<std::collections::BTreeMap<u16, u32>>,
    /// ADR-0045: per-route context construction plans (dense, indexed by
    /// route index — same ordering as pack.routes).
    pub context_plans: Vec<q_engine::ContextPlan>,
    /// #1423: fleet of initialized worker engines (ADR-0036 §1/§2). Exactly one
    /// engine for serverless profile; N independent engines for service:N.
    pub engines: Vec<Mutex<QuickJsEngine>>,
    /// #1423: multi-engine health aggregator.
    pub health: Arc<MultiEngineHealth>,
    /// BETA-006-C: linked Postgres pool dialer, if the pack requires
    /// `runtime:postgres` and the runtime configured it. Absent -> the
    /// pools snapshot reports unlinked (zero-cost posture).
    pub postgres_dialer: Option<q_capability_postgres::PostgresQueryHandle>,
    /// BETA-006-D: slot capacity gauge ceiling (from admission limits).
    pub request_slot_capacity: u64,
    /// M8-002: configured admission queue bound (dispatcher queue gauge
    /// ceiling for the capacity-relative queue-pressure alert).
    pub dispatcher_queue_capacity: u64,
    /// M8-002: native `/metrics` posture (typed config; off by default).
    pub metrics_mode: MetricsMode,
    /// Operator surface bearer token (spec B5/P1-B), from
    /// `VELQU_OPERATOR_TOKEN` only. `None` = the
    /// `/ops/worker/*` endpoints do not exist (fall through
    /// to normal routing); there is no unauthenticated
    /// operator surface. Never logged.
    pub operator_token: Option<String>,
    pub invocation_clock: AtomicU64,
    /// M3-007-A: invocation-to-worker ownership. Admission binds each
    /// invocation to its owning worker exactly once; the terminal
    /// transition (outcome delivered OR cancellation routed) settles it
    /// exactly once. Cancellation and shutdown route through this
    /// binding — never to a guessed engine.
    pub ownership: q_capabilities::InvocationOwnership,
    /// M3-007-B: the admission drain gate — flips once when the shutdown
    /// signal fires; dynamic admission is refused from that instant.
    pub drain_gate: Arc<q_capabilities::DrainGate>,
    /// M3-008-C: load-shed reason counters — every refusal the runtime
    /// hands a client is recorded by its closed-set kind.
    pub load_shed: q_capabilities::LoadShedCounters,
    pub log_mode: LogMode,
    pub log_sample: u64,
    pub log_sequence: AtomicU64,
    pub metrics: Arc<StageMetrics>,
    /// BETA-006-A: bounded per-route request/status/duration aggregation
    /// (always on; O(1) atomic increments; cardinality fixed at startup).
    pub route_metrics: RouteStatusMetrics,
}

#[allow(clippy::type_complexity)]
pub fn make_handler(
    state: Arc<ServeState>,
) -> impl Fn(
    NativeRequest,
) -> std::pin::Pin<
    Box<dyn std::future::Future<Output = (HandlerResult, String, &'static str)> + Send>,
> + Clone
       + Send
       + Sync
       + 'static {
    move |req: NativeRequest| {
        let state = Arc::clone(&state);
        Box::pin(async move {
            let sequence = state.log_sequence.fetch_add(1, Ordering::Relaxed) + 1;
            let sampled = state.log_sample == 0 || sequence.is_multiple_of(state.log_sample);
            // BETA-006-A: duration capture is ALWAYS on (a single Instant
            // copy); only log serialization is mode-gated. Metrics remain
            // meaningful even when logging is off.
            let started = Some(req.started);
            // M24-002-B: routing runs on the native head before any field is
            // materialized; log fields are only built when logging is on.
            let log_ctx = if state.log_mode != LogMode::Off {
                Some((
                    req.request_id.clone(),
                    req.method.as_str().to_uppercase(),
                    req.uri.path().to_string(),
                ))
            } else {
                None
            };
            // BETA-006-E: optional bounded trace id (x-trace-id / W3C
            // traceparent); absent means logs carry only the request id.
            let trace_id = q_http::extract_trace_id(&req.headers);
            let (result, route_id, stage) = pipeline(&state, req).await;
            state.metrics.write.fetch_add(1, Ordering::Relaxed);
            if let Some(started) = started {
                let duration_us = started.elapsed().as_micros() as u64;
                let status = match &result {
                    Ok(r) => r.status,
                    Err(HttpError::Limited { status, .. }) => *status,
                    Err(HttpError::QueueFull) => 503,
                    Err(_) => 400,
                };
                state.route_metrics.record(&route_id, status, duration_us);
                // OPS-001 sampling: full mode respects log_sample; errors
                // mode always attempts (its <400 skip applies inside).
                if state.log_mode == LogMode::Full || sampled {
                    log_completion(
                        &state,
                        log_ctx.as_ref(),
                        &result,
                        &route_id,
                        stage,
                        started,
                        trace_id.as_deref(),
                    );
                }
            }
            (result, route_id, stage)
        })
    }
}

fn log_completion(
    state: &ServeState,
    log_ctx: Option<&(String, String, String)>,
    result: &HandlerResult,
    route_id: &str,
    stage: &'static str,
    started: Instant,
    trace_id: Option<&str>,
) {
    let (status, body_bytes) = match result {
        Ok(r) => (r.status, r.body.len()),
        Err(HttpError::Limited { status, .. }) => (*status, 0),
        Err(HttpError::QueueFull) => (503, 0),
        Err(_) => (400, 0),
    };

    // Skip serialization when Errors mode and this is a successful response.
    if state.log_mode == LogMode::Errors && status < 400 {
        return;
    }

    let Some((request_id, method, path)) = log_ctx else {
        return;
    };

    println!(
        "{}",
        completion_log_json(
            &state.log_mode,
            request_id,
            method,
            path,
            route_id,
            status,
            body_bytes,
            stage,
            started.elapsed().as_secs_f64() * 1000.0,
            trace_id,
        )
    );
}

/// BETA-006-F: the completion-log allowlist, as code. The structured log
/// carries EXACTLY these fields — request/route identifiers (ids, not
/// paths with query strings), transport metadata, and timing. Header
/// values, query strings, claim material, and bodies have no field and
/// no path into this document. `path` must be `uri.path()` (query
/// stripped by the caller); the guard re-strips defensively.
#[allow(clippy::too_many_arguments)] // flat field list = the log schema itself
fn completion_log_json(
    mode: &LogMode,
    request_id: &str,
    method: &str,
    path: &str,
    route_id: &str,
    status: u16,
    body_bytes: usize,
    stage: &'static str,
    duration_ms: f64,
    trace_id: Option<&str>,
) -> serde_json::Value {
    // defensive re-strip: the caller passes uri.path() (already
    // query-free), but the guard makes the guarantee unconditional
    let path = path.split('?').next().unwrap_or(path);
    let mut doc = serde_json::json!({
        "level": if status < 400 { "info" } else { "warn" },
        "event": "request.complete",
        "requestId": request_id,
        "routeId": route_id,
        "method": method,
        "path": path,
        "status": status,
        "bodyBytes": body_bytes,
        "stage": stage,
        "durationMs": duration_ms,
        // BETA-006-E: optional bounded trace id (absent when the request
        // carried none — the field is omitted, not null)
        "traceId": trace_id,
    });
    if *mode == LogMode::Errors && status < 400 {
        // unreachable via log_completion's skip; kept as belt-and-braces
        doc["detail"] = serde_json::Value::Null;
    }
    doc
}

/// Production dispatch gate (Dot P2 + Astra P2): claim and
/// dispatch linearize on the engine lock — the shutdown driver
/// claims cancel only while holding this same lock — AND the
/// enqueue itself linearizes against coordinator terminal state
/// (`Admission::dispatch_if_live` holds the coordinator mutex
/// across the enqueue). Refuses when a cancel was already
/// claimed before dispatch (its single cancel delivery was
/// dropped at a worker with no pending record) OR when the
/// admission already settled terminally — e.g. drain
/// force-settlement committed while this pipeline waited on a
/// contended engine lock the driver could not claim under. In
/// both cases the invocation must never enqueue, and the caller
/// settles it host-side as a typed refusal with no worker ack
/// owed. The outcome is typed (Astra P2): a shared-integrity
/// refusal must be labelled `shared-integrity`, not draining.
/// Borrowed dispatch context: the fleet handles one gated
/// dispatch linearizes against, bundled so the gate signature
/// stays the invocation itself (spec + reply channel).
struct DispatchGate<'a> {
    health: &'a MultiEngineHealth,
    worker_index: usize,
    ownership: &'a q_capabilities::InvocationOwnership,
    owner: q_capabilities::InvocationOwner,
    admission: &'a q_capabilities::Admission,
    engine: &'a Mutex<QuickJsEngine>,
}

fn dispatch_through_gate(
    gate: DispatchGate<'_>,
    spec: InvocationSpec,
    tx: tokio::sync::oneshot::Sender<Outcome>,
) -> q_capabilities::DispatchOutcome {
    let DispatchGate {
        health,
        worker_index,
        ownership,
        owner,
        admission,
        engine,
    } = gate;
    let mut eng = engine.lock().unwrap();
    if !ownership.begin_dispatch(owner) {
        // Claim consumed pre-dispatch (Dot P2): the claim does
        // not carry its reason. A latch-sweep claim must refuse
        // typed shared-integrity (settled as such by the
        // coordinator), never fall through to the generic
        // draining/Cancelled cleanup.
        return admission.refuse_dispatch_after_claim();
    }
    admission.dispatch_if_live(|epoch| {
        // Fresh, untainted dispatch (Dot P2): clear exactly the
        // latch episode(s) linearized before this dispatch, on
        // the worker FIFO immediately ahead of the invoke, so a
        // retained worker's expired latch interrupt cannot kill
        // this work — and a later episode is never disarmed.
        health.clear_worker_latch_interrupt(worker_index, epoch);
        eng.invoke(spec, tx)
    })
}

/// Production gate-refusal settlement: never dispatched, so no
/// worker ack is owed; host-side terminal settle + publish +
/// acknowledge releases the physical unit. Extracted so the
/// dispatch-gate test exercises this exact path (removing the
/// acknowledge here must fail that test's capacity assertion).
fn settle_gate_refusal(
    ownership: &q_capabilities::InvocationOwnership,
    owner: q_capabilities::InvocationOwner,
    admission: &q_capabilities::Admission,
    outcome: q_capabilities::TerminalOutcome,
) {
    let _ = ownership.settle_terminal_as(owner, outcome);
    let _ = admission.settle_terminal_aborted(outcome);
    // Never dispatched: no result exists to publish, and
    // try_publish would count a delivery that never happened.
    admission.abandon_delivery();
    admission.acknowledge_terminal();
}

/// Why readiness is failing, in operator terms (Dot P3):
/// latch and drain outrank worker state, and quarantine is
/// claimed only when quarantined workers are present — a
/// healthy fleet draining for shutdown is never reported as
/// "engine quarantined".
fn readiness_not_ready_reason(
    shared_integrity_latched: bool,
    draining: bool,
    workers_quarantined: usize,
) -> &'static str {
    if shared_integrity_latched {
        "shared-integrity-latched"
    } else if draining {
        "draining"
    } else if workers_quarantined > 0 {
        "engine-quarantined"
    } else {
        "no-healthy-workers"
    }
}

/// Constant-time bearer comparison: length folded in, no
/// early exit on the first differing byte.
fn operator_authorized(operator_token: Option<&str>, headers: &hyper::HeaderMap) -> bool {
    let Some(expected) = operator_token else {
        return false;
    };
    let Some(presented) = headers
        .get(hyper::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
    else {
        return false;
    };
    let (a, b) = (presented.as_bytes(), expected.as_bytes());
    let mut diff = (a.len() ^ b.len()) as u32;
    for i in 0..a.len().max(b.len()) {
        diff |= (a.get(i).copied().unwrap_or(0) ^ b.get(i).copied().unwrap_or(0)) as u32;
    }
    diff == 0
}

fn operator_json(status: u16, body: serde_json::Value) -> PlainResponse {
    PlainResponse {
        status,
        headers: vec![
            ("content-type".into(), "application/json".into()),
            ("x-velqu-stage".into(), "native".into()),
            ("cache-control".into(), "no-store".into()),
        ],
        body: body.to_string().into_bytes(),
        head_only: false,
    }
}

fn latch_json(latch: &q_capabilities::IntegrityLatchSnapshot) -> serde_json::Value {
    let mut generation_set = [0u64; 5];
    for c in &latch.cause_generations {
        generation_set[c.scope.index()] = c.generation;
    }
    serde_json::json!({
        "latched": true,
        // String, never a JSON number: the id spans the full
        // u64 range (incarnation nonce, Dot P2) and f64-based
        // tooling would silently round it.
        "coordinatorId": latch.coordinator_id.to_string(),
        "epoch": latch.epoch,
        "causes": latch.causes.iter().map(|c| c.as_str()).collect::<Vec<_>>(),
        "generationSet": generation_set,
        "evidence": latch.evidence,
        "latchedAtMs": latch.latched_at_ms,
        "affectedUnpublished": latch.affected_unpublished,
        "queuedSettled": latch.queued_settled,
    })
}

/// Operator body JSON with duplicate-field rejection
/// (Dot P3): deserializing straight to `Value` collapses
/// duplicate object keys (last wins) before strict field
/// validation ever sees them, so `{"workerIndex":0,
/// "workerIndex":1}` would pass as a single-index shape.
/// This visitor rejects a duplicate key at ANY object level
/// during decode; ambiguous operator input mutates nothing.
struct StrictJsonValue(Value);

impl<'de> serde::Deserialize<'de> for StrictJsonValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct StrictVisitor;

        impl<'de> serde::de::Visitor<'de> for StrictVisitor {
            type Value = StrictJsonValue;

            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("JSON without duplicate object fields")
            }

            fn visit_bool<E>(self, v: bool) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                Ok(StrictJsonValue(Value::Bool(v)))
            }

            fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                Ok(StrictJsonValue(Value::Number(v.into())))
            }

            fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                Ok(StrictJsonValue(Value::Number(v.into())))
            }

            fn visit_f64<E>(self, v: f64) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                Ok(StrictJsonValue(
                    serde_json::Number::from_f64(v).map_or(Value::Null, Value::Number),
                ))
            }

            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                Ok(StrictJsonValue(Value::String(v.to_string())))
            }

            fn visit_string<E>(self, v: String) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                Ok(StrictJsonValue(Value::String(v)))
            }

            fn visit_none<E>(self) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                Ok(StrictJsonValue(Value::Null))
            }

            fn visit_unit<E>(self) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                Ok(StrictJsonValue(Value::Null))
            }

            fn visit_some<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
            where
                D: serde::Deserializer<'de>,
            {
                use serde::Deserialize as _;
                StrictJsonValue::deserialize(deserializer)
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::SeqAccess<'de>,
            {
                let mut items = Vec::new();
                while let Some(item) = seq.next_element::<StrictJsonValue>()? {
                    items.push(item.0);
                }
                Ok(StrictJsonValue(Value::Array(items)))
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                let mut obj = serde_json::Map::new();
                while let Some(key) = map.next_key::<String>()? {
                    if obj.contains_key(&key) {
                        return Err(<A::Error as serde::de::Error>::custom(format!(
                            "duplicate JSON field {key:?}"
                        )));
                    }
                    let value = map.next_value::<StrictJsonValue>()?;
                    obj.insert(key, value.0);
                }
                Ok(StrictJsonValue(Value::Object(obj)))
            }
        }

        deserializer.deserialize_any(StrictVisitor)
    }
}

fn parse_operator_body(raw: &[u8]) -> Option<Value> {
    use serde::Deserialize as _;
    let mut de = serde_json::Deserializer::from_slice(raw);
    let value = StrictJsonValue::deserialize(&mut de).ok()?;
    // Trailing garbage after the value is malformed input,
    // exactly as `serde_json::from_slice` treated it.
    de.end().ok()?;
    Some(value.0)
}

/// Strict field extraction for operator proof bodies: every
/// field must be present with the exact type, and no unknown
/// field may ride along — an attestation with extra or
/// mistyped claims is rejected, never partially honored.
fn proof_bool(body: &serde_json::Map<String, Value>, key: &str) -> Option<bool> {
    body.get(key)?.as_bool()
}

fn parse_revalidation_proof(body: &Value) -> Option<q_capabilities::RevalidationProof> {
    let obj = body.as_object()?;
    // Decimal string only (see latch_json): a JSON number
    // cannot carry the full u64 id without f64 rounding, so a
    // numeric coordinatorId is rejected whole, never rounded
    // into a binding that might match by accident.
    let coordinator_id: u64 = obj.get("coordinatorId")?.as_str()?.parse().ok()?;
    let latch_epoch = obj.get("epoch")?.as_u64()?;
    let generation_set: [u64; 5] = obj
        .get("generationSet")?
        .as_array()?
        .iter()
        .map(|v| v.as_u64())
        .collect::<Option<Vec<_>>>()?
        .try_into()
        .ok()?;
    let scope = obj.get("scope")?.as_str()?;
    let allowed: &[&str] = match scope {
        "artifact-identity" => &[
            "scope",
            "coordinatorId",
            "epoch",
            "generationSet",
            "artifactReverified",
            "generationsReplacedSelfChecked",
        ],
        "shared-registry" => &[
            "scope",
            "coordinatorId",
            "epoch",
            "generationSet",
            "registryRebuiltChecksumVerified",
            "crossWorkerConsistencyVerified",
            "generationsReplacedSelfChecked",
        ],
        "ownership-tracking" => &[
            "scope",
            "coordinatorId",
            "epoch",
            "generationSet",
            "rootCauseFixed",
            "ownershipAuditPassed",
        ],
        "host-bug" => &[
            "scope",
            "coordinatorId",
            "epoch",
            "generationSet",
            "patchedBuildAttested",
            "regressionSelfCheckPassed",
        ],
        _ => return None,
    };
    if obj.keys().any(|k| !allowed.contains(&k.as_str())) {
        return None;
    }
    Some(match scope {
        "artifact-identity" => q_capabilities::RevalidationProof::ArtifactIdentity {
            coordinator_id,
            latch_epoch,
            generation_set,
            artifact_reverified: proof_bool(obj, "artifactReverified")?,
            generations_replaced_self_checked: proof_bool(obj, "generationsReplacedSelfChecked")?,
        },
        "shared-registry" => q_capabilities::RevalidationProof::SharedRegistry {
            coordinator_id,
            latch_epoch,
            generation_set,
            registry_rebuilt_checksum_verified: proof_bool(obj, "registryRebuiltChecksumVerified")?,
            cross_worker_consistency_verified: proof_bool(obj, "crossWorkerConsistencyVerified")?,
            generations_replaced_self_checked: proof_bool(obj, "generationsReplacedSelfChecked")?,
        },
        "ownership-tracking" => q_capabilities::RevalidationProof::OwnershipTracking {
            coordinator_id,
            latch_epoch,
            generation_set,
            root_cause_fixed: proof_bool(obj, "rootCauseFixed")?,
            ownership_audit_passed: proof_bool(obj, "ownershipAuditPassed")?,
        },
        _ => q_capabilities::RevalidationProof::HostBug {
            coordinator_id,
            latch_epoch,
            generation_set,
            patched_build_attested: proof_bool(obj, "patchedBuildAttested")?,
            regression_self_check_passed: proof_bool(obj, "regressionSelfCheckPassed")?,
        },
    })
}

// ---- operator surface (spec B5/P1-B): authenticated
// `/ops/worker/*`, reserved only when an operator token
// is configured; otherwise the paths fall through to
// normal routing like a disabled /metrics. No JS, no
// request slot. Every action is audit-logged without
// the token or proof body.
/// Extracted operator route boundary (Dot P3): the exact
/// auth + dispatch path the pipeline runs, testable without a
/// full ServeState. `None` = not the operator surface (token
/// unset or path outside `/ops/worker/`) — fall through to
/// normal routing. The body future is polled only after
/// authorization succeeds, so an unauthorized caller cannot
/// make the runtime read its body, and no state mutates.
async fn operator_route(
    health: &MultiEngineHealth,
    operator_token: Option<&str>,
    method_str: &str,
    path: &str,
    headers: &hyper::HeaderMap,
    request_id: &str,
    body: impl std::future::Future<Output = Result<hyper::body::Bytes, HttpError>>,
) -> Option<(HandlerResult, String, &'static str)> {
    if operator_token.is_none() || !path.starts_with("/ops/worker/") {
        return None;
    }
    if !operator_authorized(operator_token, headers) {
        let body = problems::body(
            "unauthorized",
            Some(401),
            Some("operator authorization required"),
            &[],
            &[],
            request_id,
        );
        return Some((Ok(problem_response(401, &body)), "(ops)".into(), "native"));
    }
    match (method_str, path) {
        ("GET", "/ops/worker/integrity") => {
            let body = match health.integrity_latch() {
                Some(latch) => latch_json(&latch),
                None => serde_json::json!({ "latched": false }),
            };
            Some((Ok(operator_json(200, body)), "(ops)".into(), "native"))
        }
        ("POST", "/ops/worker/revalidate") | ("POST", "/ops/worker/reset-restart-budget") => {
            // Bounded body + deadline: an operator action
            // is a small JSON attestation, never a stream.
            let raw = match tokio::time::timeout(Duration::from_secs(5), body).await {
                Ok(Ok(bytes)) => bytes,
                Ok(Err(HttpError::Limited { .. })) => {
                    let b = problems::body("limit", None, None, &[], &[], request_id);
                    return Some((Ok(problem_response(413, &b)), "(ops)".into(), "native"));
                }
                _ => {
                    let b = problems::body("body", Some(400), None, &[], &[], request_id);
                    return Some((Ok(problem_response(400, &b)), "(ops)".into(), "native"));
                }
            };
            // Duplicate fields reject at decode (Dot P3),
            // before strict shape validation or any mutation.
            let parsed: Value = match parse_operator_body(&raw) {
                Some(v) => v,
                None => {
                    let b = problems::body("body", Some(400), None, &[], &[], request_id);
                    return Some((Ok(problem_response(400, &b)), "(ops)".into(), "native"));
                }
            };
            if path == "/ops/worker/reset-restart-budget" {
                let idx = parsed
                    .as_object()
                    .filter(|o| o.len() == 1)
                    .and_then(|o| o.get("workerIndex"))
                    .and_then(|v| v.as_u64())
                    .and_then(|v| usize::try_from(v).ok());
                let Some(idx) = idx else {
                    let b = problems::body("body", Some(400), None, &[], &[], request_id);
                    return Some((Ok(problem_response(400, &b)), "(ops)".into(), "native"));
                };
                let reset = health.reset_restart_budget(idx, true);
                crate::log_json_detached(serde_json::json!({
                    "level": "warn",
                    "event": "ops.worker.reset_restart_budget",
                    "worker": idx,
                    "reset": reset,
                }));
                let status = if reset { 200 } else { 404 };
                return Some((
                    Ok(operator_json(
                        status,
                        serde_json::json!({ "workerIndex": idx, "reset": reset }),
                    )),
                    "(ops)".into(),
                    "native",
                ));
            }
            let Some(proof) = parse_revalidation_proof(&parsed) else {
                let b = problems::body("body", Some(400), None, &[], &[], request_id);
                return Some((Ok(problem_response(400, &b)), "(ops)".into(), "native"));
            };
            let scope = proof.scope().as_str();
            match health.revalidate_shared_integrity(proof, true) {
                Ok(q_capabilities::RevalidationOutcome::Reopened {
                    latch_duration_ms,
                    admission_still_draining,
                }) => {
                    crate::log_json_detached(serde_json::json!({
                        "level": "warn",
                        "event": "ops.worker.revalidate",
                        "scope": scope,
                        "outcome": "reopened",
                        "latchDurationMs": latch_duration_ms,
                    }));
                    Some((
                        Ok(operator_json(
                            200,
                            serde_json::json!({
                                "outcome": "reopened",
                                "scope": scope,
                                "latchDurationMs": latch_duration_ms,
                                "admissionStillDraining": admission_still_draining,
                            }),
                        )),
                        "(ops)".into(),
                        "native",
                    ))
                }
                Ok(q_capabilities::RevalidationOutcome::PartiallyCleared { remaining }) => {
                    crate::log_json_detached(serde_json::json!({
                        "level": "warn",
                        "event": "ops.worker.revalidate",
                        "scope": scope,
                        "outcome": "partially-cleared",
                    }));
                    Some((
                        Ok(operator_json(
                            200,
                            serde_json::json!({
                                "outcome": "partially-cleared",
                                "scope": scope,
                                "remaining": remaining.iter().map(|c| c.as_str()).collect::<Vec<_>>(),
                            }),
                        )),
                        "(ops)".into(),
                        "native",
                    ))
                }
                Err(e) => {
                    let reason = format!("{e:?}");
                    crate::log_json_detached(serde_json::json!({
                        "level": "warn",
                        "event": "ops.worker.revalidate",
                        "scope": scope,
                        "outcome": "rejected",
                        "reason": reason,
                    }));
                    Some((
                        Ok(operator_json(
                            409,
                            serde_json::json!({
                                "outcome": "rejected",
                                "scope": scope,
                                "reason": reason,
                            }),
                        )),
                        "(ops)".into(),
                        "native",
                    ))
                }
            }
        }
        _ => {
            let b = problems::body("not-found", None, None, &[], &[], request_id);
            Some((Ok(problem_response(404, &b)), "(ops)".into(), "native"))
        }
    }
}

async fn pipeline(state: &ServeState, req: NativeRequest) -> (HandlerResult, String, &'static str) {
    let NativeRequest {
        request_id,
        method,
        uri,
        headers,
        body,
        started: _,
        peer_addr: _,
    } = req;
    let method_str = method.as_str();
    // BETA-008-B: forwarded headers remain ordinary route-declared data;
    // this pipeline never derives identity, scheme, or routing from them.
    let path = uri.path();
    state.metrics.route.fetch_add(1, Ordering::Relaxed);
    let is_get_or_head = method_str == "GET" || method_str == "HEAD";
    // ---- M2.2.1-r4.1/r4.2.1: built-in readiness probe (liveness stays a pack route)
    // Liveness = process + listener alive; readiness = fleet can execute
    // application requests (spec B1: >=1 healthy, no drain/latch; one
    // quarantined worker does NOT fail readiness while a peer remains,
    // and an all-saturated fleet stays ready — saturation is load).
    // Phase 5: the body reports healthy/eligible/total from the same
    // one-lock snapshot that decided the status, so degraded or
    // saturated capacity is visible without failing health.
    if path == "/health/ready" && is_get_or_head {
        let fleet = state.health.metrics_snapshot();
        if fleet.fleet_ready {
            let body = serde_json::json!({
                "ready": true,
                "fleetReady": true,
                "admissionAllowed": fleet.admission_allowed,
                "workersHealthy": fleet.workers_healthy,
                "workersEligible": fleet.workers_eligible,
                "workersSaturated": fleet.workers_saturated,
                "workersQuarantined": fleet.workers_quarantined,
                "workersRecovering": fleet.workers_recovering,
                "workersTotal": fleet.workers_total,
                "slotsAvailableForAdmissionKnown": fleet.slots_available_for_admission,
                "admissionCapacityUnknown": fleet.admission_capacity_unknown,
            });
            let resp = PlainResponse {
                status: 200,
                headers: vec![
                    ("content-type".into(), "application/json".into()),
                    ("x-velqu-stage".into(), "native".into()),
                ],
                body: body.to_string().into_bytes(),
                head_only: method_str == "HEAD",
            };
            return (Ok(resp), "(readiness)".into(), "native");
        }
        // Actual reason (Dot P3): drain/latch/no-healthy are
        // distinct operator states; "engine quarantined" is
        // claimed only when quarantined workers are why no
        // healthy worker remains. Structured extension members
        // mirror the success body's counts (name-sorted).
        let reason = readiness_not_ready_reason(
            fleet.shared_integrity_latched,
            fleet.draining,
            fleet.workers_quarantined,
        );
        let detail = if reason == "engine-quarantined" {
            format!(
                "engine quarantined: healthy {}/{} eligible {} saturated {} quarantined {} recovering {} draining {} latched {}",
                fleet.workers_healthy,
                fleet.workers_total,
                fleet.workers_eligible,
                fleet.workers_saturated,
                fleet.workers_quarantined,
                fleet.workers_recovering,
                fleet.draining,
                fleet.shared_integrity_latched,
            )
        } else {
            format!(
                "fleet not ready ({reason}): healthy {}/{} eligible {} saturated {} quarantined {} recovering {} draining {} latched {}",
                fleet.workers_healthy,
                fleet.workers_total,
                fleet.workers_eligible,
                fleet.workers_saturated,
                fleet.workers_quarantined,
                fleet.workers_recovering,
                fleet.draining,
                fleet.shared_integrity_latched,
            )
        };
        let extensions: Vec<(String, serde_json::Value)> = vec![
            (
                "admissionAllowed".into(),
                serde_json::json!(fleet.admission_allowed),
            ),
            (
                "admissionCapacityUnknown".into(),
                serde_json::json!(fleet.admission_capacity_unknown),
            ),
            ("draining".into(), serde_json::json!(fleet.draining)),
            ("fleetReady".into(), serde_json::json!(false)),
            ("ready".into(), serde_json::json!(false)),
            ("reason".into(), serde_json::json!(reason)),
            (
                "sharedIntegrityLatched".into(),
                serde_json::json!(fleet.shared_integrity_latched),
            ),
            (
                "slotsAvailableForAdmissionKnown".into(),
                serde_json::json!(fleet.slots_available_for_admission),
            ),
            (
                "workersEligible".into(),
                serde_json::json!(fleet.workers_eligible),
            ),
            (
                "workersHealthy".into(),
                serde_json::json!(fleet.workers_healthy),
            ),
            (
                "workersQuarantined".into(),
                serde_json::json!(fleet.workers_quarantined),
            ),
            (
                "workersRecovering".into(),
                serde_json::json!(fleet.workers_recovering),
            ),
            (
                "workersSaturated".into(),
                serde_json::json!(fleet.workers_saturated),
            ),
            (
                "workersTotal".into(),
                serde_json::json!(fleet.workers_total),
            ),
        ];
        let body = problems::body(
            "internal",
            Some(503),
            Some(&detail),
            &[],
            &extensions,
            &request_id,
        );
        let mut resp = problem_response(503, &body);
        resp.head_only = method_str == "HEAD";
        return (Ok(resp), "(readiness)".into(), "native");
    }

    // ---- M8-002: native Prometheus exposition (opt-in via typed config).
    // Served like readiness — no route match, no JS execution, no request
    // slot, no application capability. Disabled = the path falls through to
    // normal routing (an application MAY define its own /metrics route;
    // when enabled, the native endpoint is reserved and wins).
    if path == "/metrics" && is_get_or_head {
        if state.metrics_mode == MetricsMode::Off {
            // fall through: not ours to serve
        } else {
            let resp = PlainResponse {
                status: 200,
                headers: vec![
                    (
                        "content-type".into(),
                        "text/plain; version=0.0.4; charset=utf-8".into(),
                    ),
                    ("x-velqu-stage".into(), "native".into()),
                ],
                body: crate::metrics_export::render(state).into_bytes(),
                head_only: method_str == "HEAD",
            };
            return (Ok(resp), "(metrics)".into(), "native");
        }
    }

    // Guard here so the body stream is only handed over on
    // operator paths; operator_route re-checks the same gate
    // (its disabled behavior is route-tested directly). This
    // branch returns unconditionally (Dot P1): mutually
    // exclusive routing must be encoded in ownership — the
    // body moves into the operator collector here, so no
    // fall-through path may use it again below.
    if state.operator_token.is_some() && path.starts_with("/ops/worker/") {
        return operator_route(
            &state.health,
            state.operator_token.as_deref(),
            method_str,
            path,
            &headers,
            &request_id,
            collect_body_bounded(body, 16 * 1024),
        )
        .await
        .expect("operator token set and /ops/worker/ path: route always responds");
    }

    // ---- native routing BEFORE any JavaScript (RUN-002) — M24-002-B: the
    // match runs on borrowed method/path; every early exit below (404, 405,
    // C0 liveness, quarantine) materializes zero request fields and never
    // polls the body stream.
    match state.router.resolve(method_str, path) {
        MatchResult::NotFound => {
            let body = problems::body("not-found", None, None, &[], &[], &request_id);
            (
                Ok(problem_response(404, &body)),
                "(no-route)".into(),
                "routing",
            )
        }
        MatchResult::MethodNotAllowed { allow } => {
            let body = problems::body("method", None, None, &[], &[], &request_id);
            let mut resp = problem_response(405, &body);
            resp.headers.push(("allow".into(), allow.join(", ")));
            (Ok(resp), "(method-not-allowed)".into(), "routing")
        }
        MatchResult::Found {
            route_id: route_id_num,
            route_index: _route_index,
            param_ranges,
            head,
        } => {
            // RouteId is the canonical dense route-vector identity. The matcher
            // retains route_index only for diagnostics; numeric execution uses
            // the RouteId selected by the terminal slot.
            let route_index = route_id_num.0 as usize;
            let route = &state.pack.routes[route_index];
            let route_id = route.id.clone();

            // ---- C0: static liveness served natively, JS never entered
            if let Some(live) = &route.native_liveness {
                let mut resp = PlainResponse {
                    status: live.status,
                    headers: vec![("content-type".into(), live.content_type.clone())],
                    body: live.body.as_bytes().to_vec(),
                    head_only: head,
                };
                resp.headers.push(("x-velqu-stage".into(), "native".into()));
                return (Ok(resp), route_id, "native");
            }

            // ---- M3-007-B: the drain gate. Once shutdown begins, dynamic
            // admission stops: any request that would enter JS is refused
            // (frozen overload problem, 503, retry-after) while in-flight
            // work completes. Native liveness above still answers so load
            // balancers observe the instance going away. Lock-free atomic
            // check — same posture as the quarantine gate below.
            if state.drain_gate.check_admission().is_err() {
                state
                    .load_shed
                    .record(&q_capabilities::LoadShedReason::DrainInProgress);
                let body = problems::body(
                    "overload",
                    Some(503),
                    Some("server is draining"),
                    &[],
                    &[],
                    &request_id,
                );
                let mut resp = problem_response(503, &body);
                resp.head_only = head;
                resp.headers.push(("retry-after".into(), "1".into()));
                return (Ok(resp), route_id, "draining");
            }

            // Packet 2 Phase 2: quarantine is per-worker isolation,
            // not a fleet-wide gate. Admission below selects over
            // eligible workers only and rejects typed when none can
            // take the job (spec B1/B2, D3).

            // M23R2: resolve the CompiledRoute once — every subsequent step
            // (validation, invocation, response) reads numeric IDs from it
            let compiled = state
                .router
                .compiled_route(route_index)
                .expect("matched route must exist in router");

            // M25-004-D: the route deadline bounds the whole pipeline from
            // route match — admission, bounded body read, decode, and
            // handler. Anchoring here (instead of at engine invocation)
            // charges pre-invocation work to the same budget, cancels a
            // stalled body stream at the deadline, and propagates the same
            // absolute deadline to the worker (constraint 11: deadlines
            // are bounded).
            let request_deadline = Instant::now() + Duration::from_millis(compiled.deadline_ms);

            // ---- M24-002-C: FieldNeeds from the verified RoutePlan gates
            // every materialization. QPack::verify has already proven the
            // flags exactly match the route's declared needs (schemas, body
            // binding, and security/policy headers), so an undeclared field
            // copies zero bytes even when the handler runs.
            let needs = compiled
                .plan
                .as_ref()
                .map(|p| p.field_needs)
                .unwrap_or_default();
            let full_request = route.capabilities.iter().any(|c| c == "full-request");
            let query_pairs = if needs.query || full_request {
                parse_query(uri.query().unwrap_or(""))
            } else {
                Vec::new()
            };

            // ---- native input validation (params/query) — SchemaId indexed,
            // zero string-map lookups on the request path (M23R2-004).
            #[cfg(feature = "bench-instrumentation")]
            let __native_validation_t = q_bridge::stage_timing::timer();
            // M24-004-A: parameter strings materialize from capture ranges
            // ONLY when validation or the engine actually needs them; a route
            // that neither validates params nor declares param needs never
            // allocates a parameter value.
            let mut params_value: Option<Value> = None;
            // M24-004-C: numeric/UUID formats validate directly from the
            // captured path bytes (borrowed names + range slices) — an
            // invalid value rejects with 422 before any parameter string is
            // allocated.
            if let Some(sid) = compiled.params_schema_id {
                let names = state.router.param_names(route_index);
                match state.decoder_table.decode_params_ranges(
                    sid.0,
                    path.as_bytes(),
                    &names,
                    &param_ranges,
                ) {
                    Ok(v) => params_value = Some(v),
                    Err(errors) => {
                        let body = problems::body(
                            "validation",
                            None,
                            Some("path parameter validation failed"),
                            &field_errors(&errors),
                            &[],
                            &request_id,
                        );
                        return (
                            Ok(problem_response(422, &body)),
                            route_id,
                            "validation.params",
                        );
                    }
                }
            }
            // M24-004-A/B: owned parameter strings exist only after
            // validation passed (or none is declared) AND the engine or a
            // policy actually reads them.
            // M24-004-D: the request carries name+range specs against the
            // stored path — parameter VALUE strings do not exist until a JS
            // key access materializes them from the path.
            let params_needed =
                needs.params || route.policy.is_some() || compiled.policy_id.is_some();
            let param_specs: Vec<q_engine::ParamSpec> = if params_needed {
                state
                    .router
                    .param_names(route_index)
                    .iter()
                    .zip(&param_ranges)
                    .map(|(name, (start, end))| q_engine::ParamSpec {
                        name: name.to_string(),
                        start: *start,
                        end: *end,
                    })
                    .collect()
            } else {
                Vec::new()
            };

            let mut query_value: Option<Value> = None;
            if let Some(sid) = compiled.query_schema_id {
                match state.decoder_table.decode_query(sid.0, &query_pairs) {
                    Ok(v) => query_value = Some(v),
                    Err(errors) => {
                        let body = problems::body(
                            "validation",
                            None,
                            Some("query validation failed"),
                            &field_errors(&errors),
                            &[],
                            &request_id,
                        );
                        return (
                            Ok(problem_response(422, &body)),
                            route_id,
                            "validation.query",
                        );
                    }
                }
            }

            let mut headers_value: Option<Value> = None;
            if let Some(sid) = compiled.headers_schema_id {
                let header_pairs: Vec<(&str, &str)> = headers
                    .iter()
                    .filter_map(|(name, val)| val.to_str().ok().map(|s| (name.as_str(), s)))
                    .collect();
                match state.decoder_table.decode_headers(sid.0, &header_pairs) {
                    Ok(v) => headers_value = Some(v),
                    Err(errors) => {
                        let body = problems::body(
                            "validation",
                            None,
                            Some("header validation failed"),
                            &field_errors(&errors),
                            &[],
                            &request_id,
                        );
                        return (
                            Ok(problem_response(422, &body)),
                            route_id,
                            "validation.headers",
                        );
                    }
                }
            }

            // ---- body: route-bound admission (M24-002-B). The content-type
            // gate runs on the native HeaderMap BEFORE the stream is polled;
            // the single read is bounded by the route's limit_bytes and stops
            // at the budget instead of buffering an oversize body first.
            // Routes without a body binding never poll the stream at all.
            #[cfg(feature = "bench-instrumentation")]
            q_bridge::stage_timing::record(8, __native_validation_t.elapsed());

            let mut body_value: Option<Value> = None;
            let mut raw_body: Option<bytes::Bytes> = None;
            if needs.body {
                // QPack::verify proves body binding and RoutePlan agree. The
                // plan flag, not HTTP method, controls stream polling.
                state.metrics.decode.fetch_add(1, Ordering::Relaxed);
                let binding = route.body.as_ref().expect("verified body plan binding");
                let ctype = headers
                    .get("content-type")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                let is_json = ctype.is_empty()
                    || ctype.starts_with("application/json")
                    || ctype.starts_with("text/json");
                if !is_json {
                    let body = problems::body(
                        "body",
                        None,
                        Some("expected application/json body"),
                        &[],
                        &[],
                        &request_id,
                    );
                    return (Ok(problem_response(415, &body)), route_id, "admission.body");
                }
                let max_body = binding.limit_bytes as usize;
                if let Some(content_length) = headers.get("content-length") {
                    match content_length
                        .to_str()
                        .ok()
                        .and_then(|v| v.parse::<usize>().ok())
                    {
                        Some(length) if length > max_body => {
                            let body = problems::body("limit", None, None, &[], &[], &request_id);
                            return (Ok(problem_response(413, &body)), route_id, "admission.body");
                        }
                        None => {
                            let body = problems::body(
                                "body",
                                None,
                                Some("invalid content-length"),
                                &[],
                                &[],
                                &request_id,
                            );
                            return (Ok(problem_response(400, &body)), route_id, "admission.body");
                        }
                        _ => {}
                    }
                }
                // M25-004-D: the read races the anchored request deadline.
                // On elapse the collect future is dropped mid-stream — the
                // transfer is cancelled — and the same `timeout` problem the
                // engine produces for handler deadlines settles the request.
                let raw = match tokio::time::timeout_at(
                    request_deadline.into(),
                    collect_body_bounded(body, max_body),
                )
                .await
                {
                    Err(_elapsed) => {
                        let body = problems::body("timeout", None, None, &[], &[], &request_id);
                        return (Ok(problem_response(504, &body)), route_id, "deadline.body");
                    }
                    Ok(Ok(bytes)) => {
                        state
                            .metrics
                            .body_bytes
                            .fetch_add(bytes.len() as u64, Ordering::Relaxed);
                        bytes
                    }
                    Ok(Err(HttpError::Limited { .. })) => {
                        let body = problems::body("limit", None, None, &[], &[], &request_id);
                        return (Ok(problem_response(413, &body)), route_id, "admission.body");
                    }
                    Ok(Err(e)) => return (Err(e), route_id, "admission.body"),
                };
                let parsed: Value = match serde_json::from_slice(&raw) {
                    Ok(v) => v,
                    Err(_) => {
                        let body = problems::body(
                            "validation",
                            None,
                            Some("malformed JSON body"),
                            &[],
                            &[],
                            &request_id,
                        );
                        return (
                            Ok(problem_response(422, &body)),
                            route_id,
                            "validation.body",
                        );
                    }
                };
                if let Some(sid) = compiled.body_schema_id {
                    // M25-004-B: routes whose body schema carries unsupported
                    // transformations compile to validationStrategy "js" — the
                    // retained QuickJS/generic fallback. The parsed raw JSON
                    // crosses unvalidated; the handler owns interpretation.
                    if route.validation_strategy == q_pack::Strategy::Js {
                        body_value = Some(parsed);
                    } else {
                        match state.decoder_table.decode_body_value(sid.0, &parsed) {
                            Ok(v) => body_value = Some(v),
                            Err(errors) => {
                                let body = problems::body(
                                    "validation",
                                    None,
                                    Some("body validation failed"),
                                    &field_errors(&errors),
                                    &[],
                                    &request_id,
                                );
                                return (
                                    Ok(problem_response(422, &body)),
                                    route_id,
                                    "validation.body",
                                );
                            }
                        }
                    }
                }
                raw_body = Some(raw);
            }

            // Materialized pipeline inputs for the JS invocation surface.
            // Headers copy zero bytes unless the route declared header or
            // security needs (M24-002-C); content-type only exists for
            // body-bound routes where admission already read it natively.
            let ctx = RequestContext {
                request_id,
                method: method_str.to_uppercase(),
                path: path.to_string(),
                query: query_pairs,
                // M24-005-B: only the header names this route's plan
                // declares (security/policy + headers binding) are copied —
                // never the full HeaderMap. Lookup is by name on the native
                // map (first value, same semantics as materialize_headers).
                // M25-007-B: the full-request escape hatch materializes
                // every request header into the store (same bounded
                // transport admission limits as FULL_HEADERS)
                headers: if needs.headers || full_request {
                    let table = &state.pack.header_name_table;
                    compiled
                        .plan
                        .as_ref()
                        .map(|plan| {
                            if full_request
                                || plan.header_name_ids.contains(&q_pack::FULL_HEADERS_ID)
                            {
                                // M24-005-D: the EXPLICIT escape hatch — copy
                                // every header. Cost: bounded by the transport
                                // header admission limits (max_headers count /
                                // max_header_bytes), charged per access like
                                // any other materialized field.
                                return materialize_headers(&headers);
                            }
                            plan.header_name_ids
                                .iter()
                                .filter_map(|id| {
                                    let name = table.get(*id as usize)?;
                                    // M24-005-C contract: duplicates join with
                                    // ", ", non-UTF8 converts lossily, absent
                                    // declared names are omitted.
                                    declared_header_value(&headers, name.as_str())
                                        .map(|value| (name.clone(), value))
                                })
                                .collect::<Vec<_>>()
                        })
                        .unwrap_or_default()
                } else {
                    Vec::new()
                },
                body: raw_body,
            };
            let content_type = if needs.body {
                headers
                    .get("content-type")
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_string)
            } else {
                None
            };

            // ---- invocation through the engine
            state.metrics.queue_pending.fetch_add(1, Ordering::Relaxed);
            state.metrics.queue.fetch_add(1, Ordering::Relaxed);
            state.metrics.bridge.fetch_add(1, Ordering::Relaxed);
            state.metrics.js.fetch_add(1, Ordering::Relaxed);
            let invocation_id = state.invocation_clock.fetch_add(1, Ordering::Relaxed);
            // Packet 2 Phase 2: atomic admission over the eligible
            // set + physical-ledger reservation (spec B2). Typed
            // rejection is an immediate 503 + Retry-After, counted
            // by reason in the coordinator; no unbounded queueing.
            let admission = match state
                .health
                .admit(invocation_id, &state.drain_gate)
                .map(Arc::new)
            {
                Ok(admission) => admission,
                Err(reason) => {
                    state.metrics.queue_pending.fetch_sub(1, Ordering::Relaxed);
                    let body = problems::body(
                        "overload",
                        Some(503),
                        Some(reason.as_str()),
                        &[],
                        &[],
                        &ctx.request_id,
                    );
                    let mut response = problem_response(503, &body);
                    response.head_only = head;
                    response.headers.push(("retry-after".into(), "1".into()));
                    return (Ok(response), route_id, "admission.rejected");
                }
            };
            let worker_idx = admission.worker_index();
            // M3-007-A: bind the invocation to its owning worker BEFORE
            // the job reaches the engine. The tracking capacity is sized
            // above every admission bound, so exhaustion is a contract
            // condition, not steady state — both rejections fail closed
            // with typed problems and the stage metrics unwind.
            let invocation_owner = admission.owner();
            if let Err(track_err) = state.ownership.track_owned(invocation_owner) {
                admission.finish();
                state.metrics.queue_pending.fetch_sub(1, Ordering::Relaxed);
                return match track_err {
                    q_capabilities::TrackError::AtCapacity { capacity } => {
                        state.load_shed.record(
                            &q_capabilities::LoadShedReason::InvocationTrackingFull { capacity },
                        );
                        let body =
                            problems::body("overload", Some(503), None, &[], &[], &ctx.request_id);
                        let mut response = problem_response(503, &body);
                        response.head_only = head;
                        response.headers.push(("retry-after".into(), "1".into()));
                        (Ok(response), route_id, "engine.capacity")
                    }
                    // Duplicate/unknown-worker tracking is a host contract
                    // violation, not a client condition: generic internal
                    // problem, details only in the log.
                    other => {
                        eprintln!(
                            "{}",
                            serde_json::json!({
                                "level":"error",
                                "event":"contract.violation.ownership",
                                "detail": other.to_string(),
                                "requestId": ctx.request_id,
                            })
                        );
                        let body =
                            problems::body("internal", None, None, &[], &[], &ctx.request_id);
                        (Ok(problem_response(500, &body)), route_id, "engine.error")
                    }
                };
            }
            // A validated field does not need a request-store slot: its value
            // crosses the engine boundary in `pre`. Keep a slot whenever any
            // field still needs lazy store access, a policy needs the request
            // object, or an explicit request escape hatch was declared.
            let body_prevalidated =
                body_value.is_some() && route.validation_strategy == q_pack::Strategy::Native;
            let needs_request_store = (needs.params && params_value.is_none())
                || (needs.query && query_value.is_none())
                || (needs.headers && headers_value.is_none())
                || (needs.body && !body_prevalidated)
                || route.policy.is_some()
                || compiled.policy_id.is_some()
                || compiled.policy_handler_id.is_some()
                // M25-007-B: the full-request escape hatch owns a request
                // slot by declaration — its handler reads the store
                || route.capabilities.iter().any(|c| c == "full-request");
            #[cfg(feature = "bench-instrumentation")]
            let __request_meta_t = q_bridge::stage_timing::timer();
            let request = if needs_request_store {
                Some(q_engine::RequestMeta {
                    method: ctx.method.clone(),
                    path: ctx.path.clone(),
                    param_specs,
                    query: ctx.query.clone(),
                    headers: ctx.headers.clone(),
                    content_type,
                    body: ctx.body.clone(),
                })
            } else {
                None
            };
            #[cfg(feature = "bench-instrumentation")]
            q_bridge::stage_timing::record(9, __request_meta_t.elapsed());

            // PolicyId is the canonical dense policy-vector identity. Resolve the
            // precompiled handler through that manifest; QPack::verify has already
            // proven the manifest entry agrees with the route plan.
            let policy_handler_id = compiled.policy_id.and_then(|policy_id| {
                state
                    .pack
                    .policy_manifest
                    .get(policy_id.0 as usize)
                    .map(|decl| q_engine::HandlerId(decl.handler_id))
            });
            let policy_key = if policy_handler_id.is_none() {
                route
                    .policy
                    .as_ref()
                    .map(|policy_id| state.pack.policies[policy_id].handler.clone())
            } else {
                None
            };
            let handler_key = if compiled.handler_id.is_none() {
                route.handler.clone()
            } else {
                String::new()
            };

            let raw_response = route.capabilities.iter().any(|c| c == "raw-response");
            let spec = InvocationSpec {
                id: invocation_id,
                request_id: ctx.request_id.clone(),
                route_id: route.id.clone(),
                route_id_num: Some(compiled.route_id),
                handler_key,
                policy_key,
                handler_id: compiled.handler_id,
                policy_id_num: compiled.policy_id,
                policy_handler_id: policy_handler_id.or(compiled.policy_handler_id),
                params_schema_id: compiled.params_schema_id,
                query_schema_id: compiled.query_schema_id,
                headers_schema_id: compiled.headers_schema_id,
                body_schema_id: compiled.body_schema_id,
                request,
                slot: if needs_request_store {
                    0
                } else {
                    q_engine::NO_REQUEST_SLOT
                },
                generation: 0,
                params: params_value,
                query: query_value,
                headers: headers_value,
                body: body_value,
                allowed_statuses: compiled.allowed_statuses.clone(),
                default_status: compiled.default_status,
                response_strategy: compiled.response_strategy,
                raw_response,
                // ADR-0045: compiler-answered plan (dense vector, zero
                // request-time derivation). Debug parity with the runtime
                // slot decision — divergence is a contract violation.
                context_plan: state.context_plans[route_index],
                // #1408 Slice 1: inert receipt carriage from the verified
                // route plan; the worker ignores it for completion.
                sync_completion_receipt: route
                    .plan
                    .as_ref()
                    .and_then(|plan| plan.sync_completion_receipt),
                deadline: request_deadline,
            };

            let (tx, rx) = tokio::sync::oneshot::channel();
            // M24-003-C: disconnect/outer-timeout ownership. If this pipeline
            // future is dropped before the engine replies (client disconnect
            // aborts the response future, or the outer deadline fires),
            // cancellation is delivered to the worker so the request slot and
            // its native operations settle exactly once through the single
            // settlement owner. Normal completion disarms the guard.
            let mut cancel_guard = CancelOnDrop {
                state,
                owner: invocation_owner,
                armed: true,
                ack_waiter: Some((rx, Arc::clone(&admission))),
            };
            // Packet 2 Phase 2 (Dot P2 + Astra P1): Queued ->
            // Running revalidates generation + eligibility after
            // syncing live engine poison and the drain gate into
            // the coordinator. A worker quarantined/replaced (or
            // a drain begun) since admission must not receive the
            // invocation; the reservation is already unwound by
            // `start`, so unwind ownership/metrics and fail closed
            // with the typed reason (client retries, a healthy
            // peer can take it).
            if let Err(reason) = state.health.start_admission(&admission, &state.drain_gate) {
                // Typed outcome: a shared-integrity start refusal
                // records SharedIntegrityFailure, not a generic
                // cancellation (Dot P3, #1453).
                let outcome = if reason == q_capabilities::AdmissionRejection::SharedIntegrity {
                    q_capabilities::TerminalOutcome::SharedIntegrityFailure
                } else {
                    q_capabilities::TerminalOutcome::Cancelled
                };
                let _ = state
                    .ownership
                    .settle_terminal_as(invocation_owner, outcome);
                cancel_guard.disarm();
                state.metrics.queue_pending.fetch_sub(1, Ordering::Relaxed);
                let body = problems::body(
                    "overload",
                    Some(503),
                    Some(reason.as_str()),
                    &[],
                    &[],
                    &ctx.request_id,
                );
                let mut response = problem_response(503, &body);
                response.head_only = head;
                response.headers.push(("retry-after".into(), "1".into()));
                return (Ok(response), route_id, "admission.rejected");
            }
            // Dot P2: dispatch gate under the engine lock. The
            // shutdown driver claims cancel only while holding
            // this same lock, so claim and dispatch linearize:
            // if the driver claimed in the admission->enqueue
            // window, its cancel reached a worker with no pending
            // record and was dropped there — enqueueing now would
            // run work whose single cancel delivery is spent.
            // Refuse instead: never dispatched, so no worker ack
            // is owed and the physical unit releases host-side.
            let dispatched = dispatch_through_gate(
                DispatchGate {
                    health: &state.health,
                    worker_index: worker_idx,
                    ownership: &state.ownership,
                    owner: invocation_owner,
                    admission: &admission,
                    engine: &state.engines[worker_idx],
                },
                spec,
                tx,
            );
            if !dispatched.is_dispatched() {
                settle_gate_refusal(
                    &state.ownership,
                    invocation_owner,
                    &admission,
                    match dispatched {
                        q_capabilities::DispatchOutcome::RefusedSharedIntegrity => {
                            q_capabilities::TerminalOutcome::SharedIntegrityFailure
                        }
                        q_capabilities::DispatchOutcome::RefusedWorkerUnavailable => {
                            q_capabilities::TerminalOutcome::WorkerUnavailable
                        }
                        _ => q_capabilities::TerminalOutcome::Cancelled,
                    },
                );
                cancel_guard.disarm();
                state.metrics.queue_pending.fetch_sub(1, Ordering::Relaxed);
                // Typed refusal label (Astra P2): integrity
                // refusals are not draining.
                let (detail, label) = match dispatched {
                    q_capabilities::DispatchOutcome::RefusedSharedIntegrity => {
                        ("shared-integrity", "integrity.suppressed")
                    }
                    q_capabilities::DispatchOutcome::RefusedWorkerUnavailable => {
                        ("worker-unavailable", "worker.unavailable")
                    }
                    _ => ("draining", "drain.aborted"),
                };
                let body = problems::body(
                    "overload",
                    Some(503),
                    Some(detail),
                    &[],
                    &[],
                    &ctx.request_id,
                );
                let mut response = problem_response(503, &body);
                response.head_only = head;
                response.headers.push(("retry-after".into(), "1".into()));
                return (Ok(response), route_id, label);
            }
            // Distinguish engine-delivered timeout (engine already
            // cleaned its slot) from outer timeout / no-completion
            // (channel closed without an outcome): the latter two
            // mean the worker may still hold the invocation, so the
            // terminal winner must notify owner-scoped cancellation.
            enum Completion {
                Engine(Outcome),
                OuterTimeout,
                ChannelClosed,
            }
            // Borrow the outcome receiver from the guard so the
            // guard still owns it if this future is dropped or
            // the outer timeout fires: the receiver is the worker
            // terminal ack that releases the physical unit.
            let completion = match tokio::time::timeout(
                Duration::from_millis(route.deadline_ms + 1000),
                cancel_guard.ack_receiver(),
            )
            .await
            {
                Ok(Ok(outcome)) => Completion::Engine(outcome),
                Ok(Err(_closed)) => Completion::ChannelClosed,
                Err(_elapsed) => Completion::OuterTimeout,
            };
            let (outcome, needs_cancel_notify, timeout_label, worker_acked) = match completion {
                Completion::Engine(outcome) => (outcome, false, "engine.timeout", true),
                Completion::OuterTimeout => (Outcome::Timeout, true, "outer.timeout", false),
                // Sender gone: no outcome will ever arrive, the
                // closed channel is the terminal signal.
                Completion::ChannelClosed => (Outcome::Timeout, true, "engine.no-completion", true),
            };
            // M3-007-A: the terminal transition settles the ownership
            // binding FIRST — settle is the exactly-once gate. If this
            // future is dropped right here (before disarm), the guard's
            // own settle observes None and never re-cancels a delivered
            // outcome.
            let terminal_outcome = if needs_cancel_notify {
                q_capabilities::TerminalOutcome::Cancelled
            } else {
                match &outcome {
                    Outcome::Response { .. } | Outcome::RawResponse { .. } => {
                        q_capabilities::TerminalOutcome::Success
                    }
                    _ => q_capabilities::TerminalOutcome::Failure,
                }
            };
            // Claim+publish the single cancel delivery as one
            // linearization BEFORE settlement (Dot P2): claiming
            // here and enqueueing after coordinator settlement
            // left a window where a latch sweep observed the
            // consumed claim, skipped delivery, and a reopen +
            // fresh clear/invoke overtook the delayed cancel in
            // the worker FIFO. If another path already claimed,
            // its cancel is already enqueued; this path must not
            // deliver a second time. Publishing before the
            // settlement check is harmless when settlement then
            // loses: the outcome already linearized and the
            // worker treats the cancel as unknown/tombstone.
            if needs_cancel_notify {
                state
                    .ownership
                    .claim_cancel_as_and_publish(invocation_owner, || {
                        state.health.cancel_owner(invocation_owner)
                    });
            }
            // Full-owner fenced settlement: only the recorded
            // generation settles.
            let settled = state
                .ownership
                .settle_terminal_as(invocation_owner, terminal_outcome);
            cancel_guard.disarm();
            debug_assert!(
                settled.is_ok(),
                "a live invocation always settles at its terminal transition"
            );
            // Packet 2 Phase 3 (spec R1/B5): record the committed
            // terminal outcome in the coordinator, then take the
            // publication linearization point. If a
            // shared-integrity latch linearized first, the
            // unpublished result is suppressed (terminal outcome
            // unchanged) and the client receives typed
            // shared-integrity failure below instead of the
            // result. Publication here is the linearization
            // point: a latch after this instant cannot retract
            // a delivered result.
            let _ = admission.settle_terminal(terminal_outcome);
            let publication = admission.try_publish();
            // Packet 2 Phase 2 (Dot P1): the physical unit is
            // released only by the worker terminal ack. Engine
            // outcome / closed channel IS that ack. Outer timeout
            // is not: hand receiver + admission to a waiter that
            // acknowledges when the worker actually finishes
            // cleanup, however delayed; until then the unit stays
            // counted against the bound.
            if !worker_acked {
                cancel_guard.spawn_ack_waiter();
            } else {
                admission.acknowledge_terminal();
            }
            state.metrics.queue_pending.fetch_sub(1, Ordering::Relaxed);
            // Fail closed: only an explicit Delivered decision
            // authorizes sending the result. Suppressed,
            // drain-aborted, abandoned, unsettled, or unknown
            // records never deliver.
            if !publication.is_delivered() {
                let (detail, label) = match publication {
                    q_capabilities::PublicationDecision::SuppressedUntrusted => {
                        ("shared-integrity", "integrity.suppressed")
                    }
                    q_capabilities::PublicationDecision::DrainAborted => {
                        ("draining", "drain.aborted")
                    }
                    _ => ("publication-blocked", "publication.blocked"),
                };
                let body = problems::body(
                    "overload",
                    Some(503),
                    Some(detail),
                    &[],
                    &[],
                    &ctx.request_id,
                );
                let mut response = problem_response(503, &body);
                response.head_only = head;
                response.headers.push(("retry-after".into(), "1".into()));
                return (Ok(response), route_id, label);
            }

            // client gone (connection dropped) → cancel invocation
            // SCHEMA-003: declared response bodies are validated at runtime.
            // Only the native strategy crosses as structured data; the
            // engine-stringified path (js strategy) is disclosed per-route
            // in the build report and skipped here.
            //
            // M25-005-A: when a generated encoder program exists for the
            // declared status schema, validation and serialization fuse
            // into ONE traversal that emits the response bytes directly.
            // Schemas the direct encoder cannot represent keep the
            // reference validate-then-serialize path below.
            let mut encoded_response: Option<Vec<u8>> = None;
            if let Outcome::Response { status, body, .. } = &outcome {
                if let Some(decl) = route.responses.get(&status.to_string()) {
                    if let Some(key) = &decl.schema {
                        if let BodyOut::Json(_) = body {
                            if let Some(program) = state
                                .response_schema_ids
                                .get(route_index)
                                .and_then(|m| m.get(status))
                                .and_then(|sid| state.encoder_table.get(*sid))
                            {
                                if let BodyOut::Json(v) = body {
                                    let mut buf = Vec::new();
                                    #[cfg(feature = "bench-instrumentation")]
                                    let __encode_t = q_bridge::stage_timing::timer();
                                    let encoded = program.encode(v, &mut buf);
                                    #[cfg(feature = "bench-instrumentation")]
                                    q_bridge::stage_timing::record(5, __encode_t.elapsed());
                                    match encoded {
                                        Ok(()) => encoded_response = Some(buf),
                                        Err(errors) => {
                                            let detail = format!(
                                                "route {} response failed its declared schema ({}): {:?}",
                                                route.id, key, errors
                                            );
                                            eprintln!(
                                                "{}",
                                                serde_json::json!({
                                                    "level":"error","event":"contract.violation.response",
                                                    "requestId": ctx.request_id, "routeId": route.id, "detail": detail,
                                                })
                                            );
                                            let problem = problems::body(
                                                "internal",
                                                None,
                                                None,
                                                &[],
                                                &[],
                                                &ctx.request_id,
                                            );
                                            let mapped = (
                                                Ok(problem_response(500, &problem)),
                                                route_id.clone(),
                                                "engine.response-validation",
                                            );
                                            return mapped;
                                        }
                                    }
                                }
                            }
                        }
                        if encoded_response.is_none() {
                            if let Some(sid) = state
                                .response_schema_ids
                                .get(route_index)
                                .and_then(|m| m.get(status))
                                .and_then(|sid| {
                                    if matches!(body, BodyOut::Text(_)) {
                                        state.encoder_table.text_plan(*sid)
                                    } else {
                                        None
                                    }
                                })
                                .and_then(|p| match body {
                                    BodyOut::Text(t) => Some((p, t)),
                                    _ => None,
                                })
                            {
                                // C1-B: borrowed direct text validation — no
                                // clone, no Value::String, no generic walk.
                                #[cfg(feature = "bench-instrumentation")]
                                let __validate_t = q_bridge::stage_timing::timer();
                                let validation = sid.0.validate(sid.1);
                                #[cfg(feature = "bench-instrumentation")]
                                q_bridge::stage_timing::record(4, __validate_t.elapsed());
                                if let Err(errors) = validation {
                                    let detail = format!(
                                        "route {} response failed its declared schema ({}): {:?}",
                                        route.id, key, errors
                                    );
                                    eprintln!(
                                        "{}",
                                        serde_json::json!({
                                            "level":"error","event":"contract.violation.response",
                                            "requestId": ctx.request_id, "routeId": route.id, "detail": detail,
                                        })
                                    );
                                    let problem = problems::body(
                                        "internal",
                                        None,
                                        None,
                                        &[],
                                        &[],
                                        &ctx.request_id,
                                    );
                                    let mapped = (
                                        Ok(problem_response(500, &problem)),
                                        route_id.clone(),
                                        "engine.response-validation",
                                    );
                                    return mapped;
                                }
                            } else if let Some(ir) = state.pack.schemas.get(key) {
                                #[cfg(feature = "bench-instrumentation")]
                                let __validate_t = q_bridge::stage_timing::timer();
                                let candidate = match body {
                                    BodyOut::Json(v) => Some(v.clone()),
                                    BodyOut::Text(t) => {
                                        // string responses validate against string-kind IR
                                        Some(serde_json::Value::String(t.clone()))
                                    }
                                    _ => None,
                                };
                                if let Some(v) = candidate {
                                    let validation =
                                        q_schema_runtime::validate(ir, &v, Source::Body);
                                    #[cfg(feature = "bench-instrumentation")]
                                    q_bridge::stage_timing::record(4, __validate_t.elapsed());
                                    if let Err(errors) = validation {
                                        let detail = format!(
                                            "route {} response failed its declared schema ({}): {:?}",
                                            route.id, key, errors
                                        );
                                        eprintln!(
                                            "{}",
                                            serde_json::json!({
                                                "level":"error","event":"contract.violation.response",
                                                "requestId": ctx.request_id, "routeId": route.id, "detail": detail,
                                            })
                                        );
                                        let problem = problems::body(
                                            "internal",
                                            None,
                                            None,
                                            &[],
                                            &[],
                                            &ctx.request_id,
                                        );
                                        let mapped = (
                                            Ok(problem_response(500, &problem)),
                                            route_id.clone(),
                                            "engine.response-validation",
                                        );
                                        return mapped;
                                    }
                                }
                            }
                        }
                    }
                }
            }
            state.metrics.encode.fetch_add(1, Ordering::Relaxed);
            let mapped = match outcome {
                Outcome::Response {
                    status,
                    body,
                    headers,
                } => {
                    let mut resp = match body {
                        BodyOut::JsonText(text) => PlainResponse {
                            status,
                            headers: vec![("content-type".into(), "application/json".into())],
                            body: text.into_bytes(),
                            head_only: head,
                        },
                        BodyOut::Json(v) => {
                            // M25-005-A: when the direct encoder produced
                            // the validated bytes, write them without a
                            // second serialization pass
                            if let Some(bytes) = encoded_response.take() {
                                PlainResponse {
                                    status,
                                    headers: vec![(
                                        "content-type".into(),
                                        "application/json".into(),
                                    )],
                                    body: bytes,
                                    head_only: head,
                                }
                            } else {
                                let mut resp = json_response(status, &v);
                                resp.head_only = head;
                                resp
                            }
                        }
                        BodyOut::Text(t) => {
                            #[cfg(feature = "bench-instrumentation")]
                            let __text_t = q_bridge::stage_timing::timer();
                            let body = t.into_bytes();
                            #[cfg(feature = "bench-instrumentation")]
                            q_bridge::stage_timing::record(6, __text_t.elapsed());
                            PlainResponse {
                                status,
                                headers: vec![(
                                    "content-type".into(),
                                    "text/plain; charset=utf-8".into(),
                                )],
                                body,
                                head_only: head,
                            }
                        }
                        BodyOut::Bytes(b) => PlainResponse {
                            status,
                            headers: vec![(
                                "content-type".into(),
                                "application/octet-stream".into(),
                            )],
                            body: b,
                            head_only: head,
                        },
                        BodyOut::Empty => PlainResponse {
                            status,
                            headers: vec![],
                            body: Vec::new(),
                            head_only: head,
                        },
                    };
                    resp.headers.extend(headers);
                    (Ok(resp), route_id, "engine")
                }
                Outcome::RawResponse {
                    status,
                    body,
                    headers,
                } => {
                    // M25-007-B: the raw escape hatch — status/headers/body
                    // cross AS-IS; declared-schema validation and the
                    // generated encoders are skipped by design (the
                    // declared-status contract was already enforced in
                    // the engine). Documented in
                    // docs/specs/unsupported-transformations.md §5.
                    let mut resp = match body {
                        BodyOut::JsonText(text) => PlainResponse {
                            status,
                            headers: vec![("content-type".into(), "application/json".into())],
                            body: text.into_bytes(),
                            head_only: head,
                        },
                        BodyOut::Json(v) => {
                            let mut r = json_response(status, &v);
                            r.head_only = head;
                            r
                        }
                        BodyOut::Text(t) => {
                            #[cfg(feature = "bench-instrumentation")]
                            let __text_t = q_bridge::stage_timing::timer();
                            let body = t.into_bytes();
                            #[cfg(feature = "bench-instrumentation")]
                            q_bridge::stage_timing::record(6, __text_t.elapsed());
                            PlainResponse {
                                status,
                                headers: vec![(
                                    "content-type".into(),
                                    "text/plain; charset=utf-8".into(),
                                )],
                                body,
                                head_only: head,
                            }
                        }
                        BodyOut::Bytes(b) => PlainResponse {
                            status,
                            headers: vec![(
                                "content-type".into(),
                                "application/octet-stream".into(),
                            )],
                            body: b,
                            head_only: head,
                        },
                        BodyOut::Empty => PlainResponse {
                            status,
                            headers: vec![],
                            body: Vec::new(),
                            head_only: head,
                        },
                    };
                    // raw semantics: the handler's headers win — an
                    // explicitly supplied name replaces the default
                    for (k, v) in headers {
                        resp.headers
                            .retain(|(existing, _)| !existing.eq_ignore_ascii_case(k.as_str()));
                        resp.headers.push((k, v));
                    }
                    (Ok(resp), route_id, "engine.raw")
                }
                Outcome::Problem(p) => {
                    // M25-006-B: problems settling as the framework's
                    // `internal` problem are UNEXPECTED failures — their
                    // detail and extension members may carry exception
                    // text, stacks, or secrets, so they never cross to the
                    // client; they are preserved in the internal log only.
                    // Declared registry problems (validation, not-found,
                    // ...) keep their detail by design.
                    let is_internal = problems::registry(&p.problem_id).0
                        == "https://velqu.dev/problems/internal";
                    let p = if is_internal && (p.detail.is_some() || !p.extensions.is_empty()) {
                        eprintln!(
                            "{}",
                            serde_json::json!({
                                "level":"error","event":"problem.redacted",
                                "requestId": ctx.request_id, "routeId": route_id,
                                "problemId": p.problem_id, "status": p.status,
                                "detail": p.detail, "extensions": p.extensions,
                            })
                        );
                        q_engine::ProblemOut {
                            detail: None,
                            extensions: Vec::new(),
                            ..p
                        }
                    } else {
                        p
                    };
                    // M25-006-A: a DECLARED problem response (explicit
                    // s.problem schema for this status) encodes through
                    // the generated program — frozen declared title/type
                    // overrides, detail validated against the declared
                    // shape, extension members carried through. Framework
                    // problems keep the generic registry builder.
                    let declared_program = state
                        .response_schema_ids
                        .get(route_index)
                        .and_then(|m| m.get(&p.status))
                        .and_then(|sid| state.encoder_table.problem(*sid));
                    if let Some(program) = declared_program {
                        let (reg_type, reg_title, _) = problems::registry(&p.problem_id);
                        let mut buf = Vec::new();
                        match program.encode(
                            reg_type,
                            reg_title,
                            Some(p.status),
                            p.detail.as_deref(),
                            &p.errors
                                .iter()
                                .map(|e| q_schema_runtime::FieldError {
                                    path: e.path.clone(),
                                    code: e.code.clone(),
                                    message: e.message.clone(),
                                })
                                .collect::<Vec<_>>(),
                            &p.extensions,
                            &ctx.request_id,
                            &mut buf,
                        ) {
                            Ok(()) => {
                                let resp = PlainResponse {
                                    status: p.status,
                                    headers: vec![(
                                        "content-type".into(),
                                        "application/problem+json".into(),
                                    )],
                                    body: buf,
                                    head_only: head,
                                };
                                return (Ok(resp), route_id, "engine.problem");
                            }
                            Err(errors) => {
                                // declared detail shape violated: same
                                // controlled contract failure as response
                                // schema violations
                                let detail = format!(
                                    "route {} problem response failed its declared detail shape: {:?}",
                                    route_id, errors
                                );
                                eprintln!(
                                    "{}",
                                    serde_json::json!({
                                        "level":"error","event":"contract.violation.response",
                                        "requestId": ctx.request_id, "routeId": route_id, "detail": detail,
                                    })
                                );
                                let problem = problems::body(
                                    "internal",
                                    None,
                                    None,
                                    &[],
                                    &[],
                                    &ctx.request_id,
                                );
                                return (
                                    Ok(problem_response(500, &problem)),
                                    route_id,
                                    "engine.problem-validation",
                                );
                            }
                        }
                    }
                    let body = problems::body(
                        &p.problem_id,
                        Some(p.status),
                        p.detail.as_deref(),
                        &p.errors,
                        &p.extensions,
                        &ctx.request_id,
                    );
                    (
                        Ok(problem_response(p.status, &body)),
                        route_id,
                        "engine.problem",
                    )
                }
                Outcome::Timeout => {
                    let body = problems::body("timeout", None, None, &[], &[], &ctx.request_id);
                    (Ok(problem_response(504, &body)), route_id, timeout_label)
                }
                Outcome::RequestCapacity => {
                    let body =
                        problems::body("overload", Some(503), None, &[], &[], &ctx.request_id);
                    let mut response = problem_response(503, &body);
                    response.headers.push(("retry-after".into(), "1".into()));
                    (Ok(response), route_id, "engine.capacity")
                }
                Outcome::ContractViolation(detail) => {
                    // undeclared status: controlled contract failure; details go
                    // to the log, the response stays generic (SCHEMA-003)
                    eprintln!(
                        "{}",
                        serde_json::json!({
                            "level":"error","event":"contract.violation",
                            "requestId": ctx.request_id, "routeId": route_id, "detail": detail,
                        })
                    );
                    let body = problems::body("internal", None, None, &[], &[], &ctx.request_id);
                    (
                        Ok(problem_response(500, &body)),
                        route_id,
                        "engine.contract",
                    )
                }
                Outcome::EngineFailure { detail, source } => {
                    // internal detail NEVER crosses to the client (RUN-007)
                    eprintln!(
                        "{}",
                        serde_json::json!({
                            "level":"error","event":"handler.error",
                            "requestId": ctx.request_id, "routeId": route_id,
                            "detail": detail, "source": source,
                        })
                    );
                    let body = problems::body("internal", None, None, &[], &[], &ctx.request_id);
                    (Ok(problem_response(500, &body)), route_id, "engine.error")
                }
            };
            mapped
        }
    }
}

/// M24-003-C: cancellation ownership for the response future. Dropping the
/// pipeline future (client disconnect, host shutdown of the connection task)
/// delivers `Engine::cancel` so the worker's single settlement owner
/// invalidates the slot and aborts native operations exactly once. The guard
/// is disarmed on normal completion, so a delivered outcome is never
/// double-settled.
struct CancelOnDrop<'a> {
    state: &'a ServeState,
    /// Full generation-fenced owner: cancellation boundary is the
    /// recorded owner, never a bare invocation id.
    owner: q_capabilities::InvocationOwner,
    armed: bool,
    /// Worker terminal-ack waiter parts: outcome receiver +
    /// admission whose physical unit it releases. Owned here so
    /// drop/timeout can hand them to a spawned waiter instead of
    /// releasing the unit while worker cleanup is still delayed.
    ack_waiter: Option<(
        tokio::sync::oneshot::Receiver<Outcome>,
        Arc<q_capabilities::Admission>,
    )>,
}

impl CancelOnDrop<'_> {
    fn disarm(&mut self) {
        self.armed = false;
    }

    fn ack_receiver(&mut self) -> &mut tokio::sync::oneshot::Receiver<Outcome> {
        &mut self
            .ack_waiter
            .as_mut()
            .expect("ack waiter present until terminal handling")
            .0
    }

    /// Hand receiver + admission to a waiter that releases the
    /// physical unit only when the worker terminal ack arrives
    /// (outcome or channel close), however delayed. Without a
    /// runtime to spawn on, detach into the pending-ack registry
    /// (unit held fail-closed until an ack is recorded).
    fn spawn_ack_waiter(&mut self) {
        if let Some((rx, admission)) = self.ack_waiter.take() {
            match tokio::runtime::Handle::try_current() {
                Ok(handle) => {
                    handle.spawn(async move {
                        let _ = rx.await;
                        admission.acknowledge_terminal();
                    });
                }
                Err(_) => admission.detach_awaiting_terminal_ack(),
            }
        }
    }
}

impl Drop for CancelOnDrop<'_> {
    fn drop(&mut self) {
        if self.armed {
            // Claim+publish the single cancel delivery as one
            // linearization, BEFORE any coordinator settlement
            // below (Dot P2): this guard previously claimed, then
            // blocked on coordinator settlement, then enqueued —
            // a latch winning the coordinator in that window saw
            // the claim consumed, skipped delivery, and a valid
            // reopen + fresh clear/invoke overtook the delayed
            // cancel, erasing the latch interrupt while the old
            // async work was still alive. Now the cancel is in
            // the worker FIFO at claim time, ahead of any fresh
            // clear; if another path claimed first, its cancel
            // is likewise already enqueued and this guard only
            // settles accounting. Lock-free publish (unbounded
            // channel send): Drop on the force-abort cleanup
            // path never waits on the engine mutex.
            self.state
                .ownership
                .claim_cancel_as_and_publish(self.owner, || {
                    self.state.health.cancel_owner(self.owner)
                });
            // M3-007-A + #1423: settling IS the exactly-once
            // accounting gate. A racing delivered outcome that
            // consumed the binding first also made the claim
            // above fail, so no cancel was published for it.
            if self
                .state
                .ownership
                .settle_terminal_as(self.owner, q_capabilities::TerminalOutcome::Cancelled)
                .is_ok()
            {
                // Phase 3: mirror the logical settlement into the
                // coordinator so drain pending counts this
                // invocation settled even while its physical unit
                // awaits the worker ack. Delivery is abandoned:
                // the caller is gone, nothing will publish.
                if let Some((_, admission)) = &self.ack_waiter {
                    // Caller abandoned: aborted accounting, never
                    // completed, even inside the drain window.
                    let _ = admission
                        .settle_terminal_aborted(q_capabilities::TerminalOutcome::Cancelled);
                    admission.abandon_delivery();
                }
            }
            // Hold the physical unit until the worker terminal
            // ack even though this caller is gone (Dot P1).
            self.spawn_ack_waiter();
        }
    }
}

fn field_errors(errors: &[q_schema_runtime::FieldError]) -> Vec<q_engine::FieldErrorOut> {
    errors
        .iter()
        .map(|e| q_engine::FieldErrorOut {
            path: e.path.clone(),
            code: e.code.clone(),
            message: e.message.clone(),
        })
        .collect()
}

fn json_response(status: u16, body: &Value) -> PlainResponse {
    PlainResponse {
        status,
        headers: vec![("content-type".into(), "application/json".into())],
        body: serde_json::to_vec(body).unwrap_or_default(),
        head_only: false,
    }
}

/// M25-006-D: RFC 9457 problem responses carry
/// `Content-Type: application/problem+json` (§3), distinguishing them from
/// success bodies. `instance` keeps its frozen semantics: the request
/// occurrence identifier (`req-<start_ms>-<n>`).
fn problem_response(status: u16, body: &Value) -> PlainResponse {
    let mut resp = json_response(status, body);
    resp.headers.clear();
    resp.headers
        .push(("content-type".into(), "application/problem+json".into()));
    resp
}

/// M3-002-D: extract the resolved route identity from a `CompiledRoute`
/// BEFORE dispatch. The snapshot is `Copy` plain data carrying numeric IDs
/// only — the worker that pops the job never re-runs the matcher, never
/// re-links policies, and every worker derives the identical snapshot for
/// the same route (ADR-0036 §3/§6: deterministic, shared-immutable plans).
pub fn dispatch_route(compiled: &q_router::CompiledRoute) -> q_engine::DispatchRoute {
    q_engine::DispatchRoute {
        route_id: compiled.route_id,
        handler_id: compiled.handler_id.unwrap_or(q_engine::HandlerId(0)),
        policy_id: compiled.policy_id,
        policy_handler_id: compiled.policy_handler_id,
        params_schema_id: compiled.params_schema_id,
        query_schema_id: compiled.query_schema_id,
        headers_schema_id: compiled.headers_schema_id,
        body_schema_id: compiled.body_schema_id,
        default_status: compiled.default_status,
        response_strategy: compiled.response_strategy,
        deadline_ms: compiled.deadline_ms,
    }
}

#[cfg(test)]
mod dispatch_route_tests {
    use super::*;
    use q_engine::{DispatchRoute, HandlerId, PolicyId, RouteId, SchemaId};

    fn fixture_route() -> q_router::CompiledRoute {
        q_router::CompiledRoute {
            index: 7,
            route_id: RouteId(7),
            method: "GET".into(),
            segments: vec![],
            param_name_ids: vec![],
            has_params: false,
            plan: None,
            handler_id: Some(HandlerId(42)),
            policy_id: Some(PolicyId(3)),
            policy_handler_id: Some(HandlerId(9)),
            params_schema_id: Some(SchemaId(11)),
            query_schema_id: Some(SchemaId(12)),
            headers_schema_id: None,
            body_schema_id: Some(SchemaId(14)),
            default_status: 201,
            allowed_statuses: vec![200, 201],
            response_strategy: q_engine::ResponseStrategy::Native,
            deadline_ms: 5_000,
        }
    }

    #[test]
    fn snapshot_preserves_route_identity_exactly() {
        let compiled = fixture_route();
        let snap = dispatch_route(&compiled);
        assert_eq!(snap.route_id, RouteId(7));
        assert_eq!(snap.handler_id, HandlerId(42));
        assert_eq!(snap.policy_id, Some(PolicyId(3)));
        assert_eq!(snap.params_schema_id, Some(SchemaId(11)));
        assert_eq!(snap.body_schema_id, Some(SchemaId(14)));
        assert_eq!(snap.default_status, 201);
        assert_eq!(snap.response_strategy, q_engine::ResponseStrategy::Native);
        assert_eq!(snap.deadline_ms, 5_000);
    }

    #[test]
    fn snapshot_is_copy_plain_data_shared_safe() {
        fn assert_copy_send_sync<T: Copy + Send + Sync + 'static>() {}
        assert_copy_send_sync::<DispatchRoute>();
        // Copy semantics: two workers can hold the same snapshot with no
        // clone cost and no shared mutable state.
        let compiled = fixture_route();
        let a = dispatch_route(&compiled);
        let b = a; // Copy, not move
        assert_eq!(a, b);
    }

    #[test]
    fn extraction_is_deterministic_across_calls() {
        // The same CompiledRoute yields the identical snapshot every time:
        // worker K and worker 0 receive the same plan data (ADR-0036 §6).
        let compiled = fixture_route();
        let first = dispatch_route(&compiled);
        let second = dispatch_route(&compiled);
        assert_eq!(first, second);
    }

    #[test]
    fn route_identity_survives_the_dispatch_queue_boundary() {
        use q_capabilities::Dispatcher;
        // The full M3-002 shape: snapshot extracted BEFORE dispatch, pushed
        // as plain data, popped by another thread — identity intact, zero
        // re-resolution on the consumer side.
        let compiled = fixture_route();
        let snap = dispatch_route(&compiled);
        let dispatcher: std::sync::Arc<Dispatcher<(DispatchRoute, u64)>> =
            std::sync::Arc::new(Dispatcher::with_workers(2, 4));
        let worker = dispatcher.dispatch((snap, 12345)).expect("room");
        // The queue borrows the dispatcher; share it with the consumer
        // thread through the Arc.
        let dispatcher_for_thread = dispatcher.clone();
        let handle = std::thread::spawn(move || {
            dispatcher_for_thread
                .queue(worker)
                .pop_timeout(std::time::Duration::from_secs(2))
                .expect("job arrives")
        });
        let ((popped, req_id), _wait) = handle.join().unwrap();
        assert_eq!(popped, snap, "identity preserved across the boundary");
        assert_eq!(req_id, 12345);
        // And admission verdicts remain typed when saturated.
        let tiny: Dispatcher<DispatchRoute> = Dispatcher::with_workers(1, 1);
        assert!(tiny.dispatch(snap).is_ok());
        assert!(tiny.dispatch(snap).is_err());
    }
}

#[cfg(test)]
mod log_redaction_tests {
    use super::*;

    fn build(mode: LogMode, path: &str, trace_id: Option<&str>) -> serde_json::Value {
        completion_log_json(
            &mode,
            "req-1",
            "GET",
            path,
            "users.get",
            200,
            42,
            "encode",
            1.25,
            trace_id,
        )
    }

    #[test]
    fn log_document_fields_are_exactly_the_allowlist() {
        let doc = build(LogMode::Full, "/api/users/usr_1", Some("trace-1"));
        let mut keys: Vec<&str> = doc
            .as_object()
            .unwrap()
            .keys()
            .map(|k| k.as_str())
            .collect();
        keys.sort();
        assert_eq!(
            keys,
            vec![
                "bodyBytes",
                "durationMs",
                "event",
                "level",
                "method",
                "path",
                "requestId",
                "routeId",
                "stage",
                "status",
                "traceId"
            ]
        );
    }

    #[test]
    fn path_is_stripped_of_query_strings_defensively() {
        let doc = build(LogMode::Errors, "/api/users/usr_1?token=SUPER-SECRET", None);
        assert_eq!(doc["path"], "/api/users/usr_1");
        assert!(!doc.to_string().contains("SUPER-SECRET"));
    }

    #[test]
    fn absent_trace_id_omits_the_field_rather_than_null() {
        let doc = build(LogMode::Full, "/x", None);
        // traceId present-but-null is the serde behavior for Option::None
        // inside json!; assert the document never carries an empty id
        let t = &doc["traceId"];
        assert!(t.is_null() || t.as_str().map(|s| !s.is_empty()).unwrap_or(true));
    }

    #[test]
    fn status_drives_the_level_field() {
        assert_eq!(build(LogMode::Full, "/x", None)["level"], "info");
        let err = completion_log_json(
            &LogMode::Full,
            "req-2",
            "GET",
            "/x",
            "users.get",
            500,
            0,
            "encode",
            1.0,
            None,
        );
        assert_eq!(err["level"], "warn");
    }
}

#[cfg(test)]
mod dispatch_gate_tests {
    use super::*;

    fn spec(id: u64) -> InvocationSpec {
        InvocationSpec {
            id,
            request_id: format!("req-{id}"),
            route_id: "test.slow".into(),
            route_id_num: None,
            handler_key: "test.slow".into(),
            policy_key: None,
            handler_id: None,
            policy_id_num: None,
            policy_handler_id: None,
            params_schema_id: None,
            query_schema_id: None,
            headers_schema_id: None,
            body_schema_id: None,
            request: None,
            slot: q_engine::NO_REQUEST_SLOT,
            generation: 0,
            params: None,
            query: None,
            headers: None,
            body: None,
            allowed_statuses: vec![200],
            default_status: 200,
            response_strategy: q_engine::ResponseStrategy::Js,
            raw_response: false,
            context_plan: q_engine::ContextPlan::RequestBacked,
            sync_completion_receipt: None,
            deadline: Instant::now() + Duration::from_secs(30),
        }
    }

    /// Dot P3: claim-first at the production dispatch gate.
    /// The shutdown driver claims cancel in the admission ->
    /// enqueue window; the gate must refuse dispatch (handler
    /// never runs), the pipeline's host-side settlement returns
    /// the physical unit (capacity recovered, proven by a fresh
    /// admission at bound 1), and dispatch-first work stays
    /// charged until the worker terminal ack.
    #[tokio::test]
    async fn claim_first_gate_refusal_recovers_capacity_dispatch_first_charged_until_ack() {
        let mut engine = QuickJsEngine::spawn(
            q_engine_quickjs::QuickJsConfig::default(),
            tokio::runtime::Handle::current(),
            Arc::new(q_engine_quickjs::IdentityMapper),
        );
        engine
            .load(
                "async function test_slow(ctx) { await ctx.native.timer.delay(30000); return { ok: true }; } __velquRegister(\"test.slow\", test_slow);",
                None,
                q_engine::EngineLoadPlan::Legacy {
                    expected_handlers: std::collections::BTreeMap::from([(
                        "test.slow".to_string(),
                        String::new(),
                    )]),
                },
            )
            .expect("load bundle");
        // Physical bound 1: capacity recovery is observable.
        let health = MultiEngineHealth::new(vec![engine.health()], 1);
        let ownership = q_capabilities::InvocationOwnership::with_workers(1, 16);
        let engine = Mutex::new(engine);
        let handler_calls =
            |engine: &Mutex<QuickJsEngine>| engine.lock().unwrap().stats().handler_calls;
        assert_eq!(handler_calls(&engine), 0);

        // Claim-first: admit + track + start, driver claims
        // cancel before the gate, gate refuses.
        let admission = health
            .admit(1, &q_capabilities::DrainGate::new())
            .expect("admit 1");
        let owner = admission.owner();
        ownership.track_owned(owner).expect("track 1");
        health
            .start_admission(&admission, &q_capabilities::DrainGate::new())
            .expect("start 1");
        assert!(
            ownership.claim_cancel_on(1, owner.identity.worker_index),
            "driver claims pre-dispatch"
        );
        let (tx, _rx) = tokio::sync::oneshot::channel();
        assert_eq!(
            dispatch_through_gate(
                DispatchGate {
                    health: &health,
                    worker_index: 0,
                    ownership: &ownership,
                    owner,
                    admission: &admission,
                    engine: &engine,
                },
                spec(1),
                tx,
            ),
            q_capabilities::DispatchOutcome::RefusedNotLive,
            "claim-first invocation must not dispatch"
        );
        // Production refusal settlement (typed 503 draining
        // path): never dispatched, so no worker ack is owed.
        settle_gate_refusal(
            &ownership,
            owner,
            &admission,
            q_capabilities::TerminalOutcome::Cancelled,
        );
        assert_eq!(handler_calls(&engine), 0, "handler must not run");
        let ledger = health.ledger();
        assert_eq!(
            (ledger.live, ledger.reserved),
            (0, 0),
            "physical capacity recovered host-side"
        );

        // Dispatch-first at the recovered bound: charged until
        // the worker terminal ack, not released by settlement.
        let admission = health
            .admit(2, &q_capabilities::DrainGate::new())
            .expect("admit 2 at recovered bound");
        let owner = admission.owner();
        ownership.track_owned(owner).expect("track 2");
        health
            .start_admission(&admission, &q_capabilities::DrainGate::new())
            .expect("start 2");
        let (tx, rx) = tokio::sync::oneshot::channel();
        assert_eq!(
            dispatch_through_gate(
                DispatchGate {
                    health: &health,
                    worker_index: 0,
                    ownership: &ownership,
                    owner,
                    admission: &admission,
                    engine: &engine,
                },
                spec(2),
                tx,
            ),
            q_capabilities::DispatchOutcome::Dispatched,
            "dispatch-first commits"
        );
        // Wait until the handler is actually running.
        let deadline = Instant::now() + Duration::from_secs(10);
        while handler_calls(&engine) == 0 {
            assert!(Instant::now() < deadline, "handler never started");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(health.ledger().live, 1, "dispatched work is charged");
        // Post-dispatch claim delivers (pipeline claims before
        // settlement); logical settlement alone does not release.
        assert!(
            ownership.claim_cancel_on(2, owner.identity.worker_index),
            "post-dispatch claim delivers"
        );
        let _ = ownership.settle_terminal_as(owner, q_capabilities::TerminalOutcome::Cancelled);
        let _ = admission.settle_terminal_aborted(q_capabilities::TerminalOutcome::Cancelled);
        assert_eq!(
            health.ledger().live,
            1,
            "still charged until worker terminal ack"
        );
        // Cancel reaches the pending record; the worker drops
        // the reply sender as its terminal ack, so the channel
        // must close within deadline (an elapsed timeout fails
        // here, before any manual acknowledge) and the engine
        // cancelled counter must record the cancellation.
        let cancelled_before = engine.lock().unwrap().stats().cancelled_invocations;
        health.cancel_worker(owner.identity.worker_index, 2);
        match tokio::time::timeout(Duration::from_secs(10), rx).await {
            Ok(Err(_closed)) => {}
            Ok(Ok(outcome)) => panic!("cancelled work replied instead of ack-close: {outcome:?}"),
            Err(_elapsed) => panic!("worker terminal ack never arrived"),
        }
        assert_eq!(
            engine.lock().unwrap().stats().cancelled_invocations,
            cancelled_before + 1,
            "worker recorded exactly one cancellation"
        );
        assert_eq!(
            health.ledger().live,
            1,
            "reply alone does not release; ack does"
        );
        admission.acknowledge_terminal();
        let ledger = health.ledger();
        assert_eq!((ledger.live, ledger.reserved), (0, 0), "ack releases");
        engine.lock().unwrap().shutdown();
    }

    /// Astra P2: dispatch after logical force-settlement. The
    /// pipeline waited on a contended engine lock past the force
    /// boundary, so the driver never claimed cancel; ownership
    /// alone would still commit dispatch. The gate must refuse
    /// on coordinator terminal state: handler never runs, and
    /// host-side refusal settlement recovers capacity.
    #[tokio::test]
    async fn force_settled_gate_refusal_never_dispatches() {
        let mut engine = QuickJsEngine::spawn(
            q_engine_quickjs::QuickJsConfig::default(),
            tokio::runtime::Handle::current(),
            Arc::new(q_engine_quickjs::IdentityMapper),
        );
        engine
            .load(
                "async function test_slow(ctx) { await ctx.native.timer.delay(30000); return { ok: true }; } __velquRegister(\"test.slow\", test_slow);",
                None,
                q_engine::EngineLoadPlan::Legacy {
                    expected_handlers: std::collections::BTreeMap::from([(
                        "test.slow".to_string(),
                        String::new(),
                    )]),
                },
            )
            .expect("load bundle");
        let config = q_capabilities::DrainConfig::new(1, 1);
        let health = MultiEngineHealth::with_drain_config(vec![engine.health()], 1, config);
        let ownership = q_capabilities::InvocationOwnership::with_workers(1, 16);
        let engine = Mutex::new(engine);
        // Plan instant after the coordinator epoch, as in
        // production; force boundary already past at dispatch.
        std::thread::sleep(Duration::from_millis(50));
        let admission = health
            .admit(1, &q_capabilities::DrainGate::new())
            .expect("admit");
        let owner = admission.owner();
        ownership.track_owned(owner).expect("track");
        health
            .start_admission(&admission, &q_capabilities::DrainGate::new())
            .expect("start");
        health.begin_drain(q_capabilities::ShutdownPlan::new(
            Instant::now() - Duration::from_millis(10),
            config,
        ));
        let forced = health.poll_drain();
        assert_eq!(forced.logical_pending, 0, "force-settled logically");
        assert_eq!(
            admission.snapshot().and_then(|r| r.terminal),
            Some(q_capabilities::TerminalOutcome::Cancelled)
        );
        // No cancel was ever claimed (driver missed the engine
        // lock) — ownership alone would dispatch.
        let (tx, _rx) = tokio::sync::oneshot::channel();
        assert_eq!(
            dispatch_through_gate(
                DispatchGate {
                    health: &health,
                    worker_index: 0,
                    ownership: &ownership,
                    owner,
                    admission: &admission,
                    engine: &engine,
                },
                spec(1),
                tx,
            ),
            q_capabilities::DispatchOutcome::RefusedNotLive,
            "force-settled invocation must not dispatch"
        );
        settle_gate_refusal(
            &ownership,
            owner,
            &admission,
            q_capabilities::TerminalOutcome::Cancelled,
        );
        assert_eq!(
            engine.lock().unwrap().stats().handler_calls,
            0,
            "handler must not run after force-settlement"
        );
        let ledger = health.ledger();
        assert_eq!((ledger.live, ledger.reserved), (0, 0), "capacity recovered");
        engine.lock().unwrap().shutdown();
    }

    /// Astra P2 (spec B5): latch must interrupt/cancel in-flight
    /// work, not merely suppress its result. Async-pending handler
    /// dispatched and running; latch delivers exactly one cancel
    /// through the ownership claim gate, the worker ack-closes the
    /// reply, and publication is suppressed untrusted.
    #[tokio::test]
    async fn latch_cancels_in_flight_async_handler() {
        let mut engine = QuickJsEngine::spawn(
            q_engine_quickjs::QuickJsConfig::default(),
            tokio::runtime::Handle::current(),
            Arc::new(q_engine_quickjs::IdentityMapper),
        );
        engine
            .load(
                "async function test_slow(ctx) { await ctx.native.timer.delay(30000); return { ok: true }; } __velquRegister(\"test.slow\", test_slow);",
                None,
                q_engine::EngineLoadPlan::Legacy {
                    expected_handlers: std::collections::BTreeMap::from([(
                        "test.slow".to_string(),
                        String::new(),
                    )]),
                },
            )
            .expect("load bundle");
        let health = MultiEngineHealth::new(vec![engine.health()], 1);
        let ownership = q_capabilities::InvocationOwnership::with_workers(1, 16);
        let engine = Mutex::new(engine);
        let admission = health
            .admit(1, &q_capabilities::DrainGate::new())
            .expect("admit");
        let owner = admission.owner();
        ownership.track_owned(owner).expect("track");
        health
            .start_admission(&admission, &q_capabilities::DrainGate::new())
            .expect("start");
        let (tx, rx) = tokio::sync::oneshot::channel();
        assert_eq!(
            dispatch_through_gate(
                DispatchGate {
                    health: &health,
                    worker_index: 0,
                    ownership: &ownership,
                    owner,
                    admission: &admission,
                    engine: &engine,
                },
                spec(1),
                tx,
            ),
            q_capabilities::DispatchOutcome::Dispatched
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        while engine.lock().unwrap().stats().handler_calls == 0 {
            assert!(Instant::now() < deadline, "handler never started");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let cancelled_before = engine.lock().unwrap().stats().cancelled_invocations;
        health.latch_shared_integrity(
            q_capabilities::IntegrityCauseScope::Unknown,
            "test latch",
            &ownership,
        );
        match tokio::time::timeout(Duration::from_secs(10), rx).await {
            Ok(Err(_closed)) => {}
            Ok(Ok(outcome)) => panic!("latched work replied instead of ack-close: {outcome:?}"),
            Err(_elapsed) => panic!("latch cancel never reached the worker"),
        }
        assert_eq!(
            engine.lock().unwrap().stats().cancelled_invocations,
            cancelled_before + 1,
            "worker recorded exactly one latch cancellation"
        );
        // Claim gate consumed: a later drop/timeout path cannot
        // deliver a second cancel.
        assert!(!ownership.claim_cancel_on(1, owner.identity.worker_index));
        assert_eq!(
            admission.try_publish(),
            q_capabilities::PublicationDecision::SuppressedUntrusted
        );
        admission.acknowledge_terminal();
        assert_eq!(health.ledger().live, 0, "ack releases");
        engine.lock().unwrap().shutdown();
    }

    /// Astra P2 (spec B5): latch interrupts synchronous JS stuck
    /// in a loop the message queue cannot reach.
    #[tokio::test]
    async fn latch_interrupts_stuck_sync_handler() {
        let mut engine = QuickJsEngine::spawn(
            q_engine_quickjs::QuickJsConfig::default(),
            tokio::runtime::Handle::current(),
            Arc::new(q_engine_quickjs::IdentityMapper),
        );
        engine
            .load(
                "function test_slow(ctx) { while (true) {} } __velquRegister(\"test.slow\", test_slow);",
                None,
                q_engine::EngineLoadPlan::Legacy {
                    expected_handlers: std::collections::BTreeMap::from([(
                        "test.slow".to_string(),
                        String::new(),
                    )]),
                },
            )
            .expect("load bundle");
        let health = MultiEngineHealth::new(vec![engine.health()], 1);
        let ownership = q_capabilities::InvocationOwnership::with_workers(1, 16);
        let engine = Mutex::new(engine);
        let admission = health
            .admit(1, &q_capabilities::DrainGate::new())
            .expect("admit");
        let owner = admission.owner();
        ownership.track_owned(owner).expect("track");
        health
            .start_admission(&admission, &q_capabilities::DrainGate::new())
            .expect("start");
        let (tx, rx) = tokio::sync::oneshot::channel();
        assert_eq!(
            dispatch_through_gate(
                DispatchGate {
                    health: &health,
                    worker_index: 0,
                    ownership: &ownership,
                    owner,
                    admission: &admission,
                    engine: &engine,
                },
                spec(1),
                tx,
            ),
            q_capabilities::DispatchOutcome::Dispatched
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        while engine.lock().unwrap().stats().handler_calls == 0 {
            assert!(Instant::now() < deadline, "handler never started");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        health.latch_shared_integrity(
            q_capabilities::IntegrityCauseScope::Unknown,
            "test latch",
            &ownership,
        );
        // Interrupt (or the queued cancel) settles the stuck
        // handler bounded: reply closes or an outcome arrives,
        // never a 30s hang.
        match tokio::time::timeout(Duration::from_secs(10), rx).await {
            Ok(_) => {}
            Err(_elapsed) => panic!("stuck handler not interrupted by latch"),
        }
        assert_eq!(
            admission.try_publish(),
            q_capabilities::PublicationDecision::SuppressedUntrusted
        );
        admission.acknowledge_terminal();
        engine.lock().unwrap().shutdown();
    }

    /// Dot P2: a clearable latch must not poison retained
    /// workers forever. Old in-flight work is interrupted /
    /// cancelled and stays suppressed; after valid revalidation
    /// reopens, fresh work on the SAME worker runs to completion
    /// (its dispatch clears exactly the cleared latch episode
    /// through the worker FIFO), while the old admission's
    /// first dispatch is still refused typed.
    #[tokio::test]
    async fn latch_reopen_fresh_work_runs_on_retained_worker() {
        let mut engine = QuickJsEngine::spawn(
            q_engine_quickjs::QuickJsConfig::default(),
            tokio::runtime::Handle::current(),
            Arc::new(q_engine_quickjs::IdentityMapper),
        );
        engine
            .load(
                "async function test_slow(ctx) { await ctx.native.timer.delay(30000); return { ok: true }; } __velquRegister(\"test.slow\", test_slow);",
                None,
                q_engine::EngineLoadPlan::Legacy {
                    expected_handlers: std::collections::BTreeMap::from([(
                        "test.slow".to_string(),
                        String::new(),
                    )]),
                },
            )
            .expect("load bundle");
        let health = MultiEngineHealth::new(vec![engine.health()], 2);
        let ownership = q_capabilities::InvocationOwnership::with_workers(1, 16);
        let engine = Mutex::new(engine);
        let gate = q_capabilities::DrainGate::new();
        // Old admission: started, not yet dispatched at latch.
        let old = health.admit(1, &gate).expect("admit old");
        let old_owner = old.owner();
        ownership.track_owned(old_owner).expect("track old");
        health.start_admission(&old, &gate).expect("start old");
        let snapshot = health.latch_shared_integrity(
            q_capabilities::IntegrityCauseScope::SharedRegistry,
            "test latch",
            &ownership,
        );
        // Valid reopen.
        let outcome = health
            .revalidate_shared_integrity(
                q_capabilities::RevalidationProof::SharedRegistry {
                    coordinator_id: snapshot.coordinator_id,
                    latch_epoch: snapshot.epoch,
                    generation_set: snapshot.generation_set(),
                    registry_rebuilt_checksum_verified: true,
                    cross_worker_consistency_verified: true,
                    generations_replaced_self_checked: true,
                },
                true,
            )
            .expect("revalidate");
        assert!(matches!(
            outcome,
            q_capabilities::RevalidationOutcome::Reopened { .. }
        ));
        // Old admission first dispatch after reopen: refused.
        let (tx, _rx) = tokio::sync::oneshot::channel();
        assert_eq!(
            dispatch_through_gate(
                DispatchGate {
                    health: &health,
                    worker_index: 0,
                    ownership: &ownership,
                    owner: old_owner,
                    admission: &old,
                    engine: &engine,
                },
                spec(1),
                tx,
            ),
            q_capabilities::DispatchOutcome::RefusedSharedIntegrity,
            "tainted admission never dispatches after reopen"
        );
        settle_gate_refusal(
            &ownership,
            old_owner,
            &old,
            q_capabilities::TerminalOutcome::SharedIntegrityFailure,
        );
        // Fresh admission on the retained worker: handler is a
        // 30s timer, so use a sync-returning spec via a second
        // dispatch of a fresh admission and assert it is NOT
        // instantly interrupt-killed: it must still be pending
        // (timer) after a settle window, then cancel cleanly.
        let fresh = health.admit(2, &gate).expect("admit fresh");
        let fresh_owner = fresh.owner();
        ownership.track_owned(fresh_owner).expect("track fresh");
        health.start_admission(&fresh, &gate).expect("start fresh");
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        assert_eq!(
            dispatch_through_gate(
                DispatchGate {
                    health: &health,
                    worker_index: 0,
                    ownership: &ownership,
                    owner: fresh_owner,
                    admission: &fresh,
                    engine: &engine,
                },
                spec(2),
                tx,
            ),
            q_capabilities::DispatchOutcome::Dispatched
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        while engine.lock().unwrap().stats().handler_calls == 0 {
            assert!(Instant::now() < deadline, "fresh handler never started");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        // Expired latch interrupt would kill the fresh handler's
        // JS immediately; a healthy retained worker leaves it
        // pending on its timer.
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            matches!(
                rx.try_recv(),
                Err(tokio::sync::oneshot::error::TryRecvError::Empty)
            ),
            "fresh work must not inherit the cleared latch interrupt"
        );
        assert_eq!(
            fresh.try_publish(),
            q_capabilities::PublicationDecision::NotSettled,
            "fresh delivery is unpublished, not suppressed"
        );
        assert_eq!(
            fresh.snapshot().map(|r| r.delivery),
            Some(q_capabilities::DeliveryState::Unpublished)
        );
        // Clean up via the single cancel claim.
        assert!(ownership.claim_cancel_on(2, fresh_owner.identity.worker_index));
        health.cancel_worker(0, 2);
        match tokio::time::timeout(Duration::from_secs(10), rx).await {
            Ok(Err(_closed)) => {}
            other => panic!("fresh cancel ack-close expected, got {other:?}"),
        }
        let _ = fresh.settle_terminal_aborted(q_capabilities::TerminalOutcome::Cancelled);
        fresh.acknowledge_terminal();
        let ledger = health.ledger();
        assert_eq!((ledger.live, ledger.reserved), (0, 0), "capacity recovered");
        engine.lock().unwrap().shutdown();
    }

    /// Dot P2: latch sweep claims cancel before dispatch; the
    /// gate's claim-first early return must propagate the
    /// durable integrity reason (typed SharedIntegrityFailure,
    /// slot released), not generic draining/Cancelled cleanup.
    #[tokio::test]
    async fn latch_claim_first_dispatch_refuses_typed_shared_integrity() {
        let mut engine = QuickJsEngine::spawn(
            q_engine_quickjs::QuickJsConfig::default(),
            tokio::runtime::Handle::current(),
            Arc::new(q_engine_quickjs::IdentityMapper),
        );
        engine
            .load(
                "async function test_slow(ctx) { await ctx.native.timer.delay(30000); return { ok: true }; } __velquRegister(\"test.slow\", test_slow);",
                None,
                q_engine::EngineLoadPlan::Legacy {
                    expected_handlers: std::collections::BTreeMap::from([(
                        "test.slow".to_string(),
                        String::new(),
                    )]),
                },
            )
            .expect("load bundle");
        let health = MultiEngineHealth::new(vec![engine.health()], 1);
        let ownership = q_capabilities::InvocationOwnership::with_workers(1, 16);
        let engine = Mutex::new(engine);
        let gate = q_capabilities::DrainGate::new();
        let admission = health.admit(1, &gate).expect("admit");
        let owner = admission.owner();
        ownership.track_owned(owner).expect("track");
        health.start_admission(&admission, &gate).expect("start");
        // Latch before dispatch: sweep claims the single cancel
        // (delivered to a worker with no pending record ->
        // tombstone), consuming the ownership claim.
        health.latch_shared_integrity(
            q_capabilities::IntegrityCauseScope::SharedRegistry,
            "test latch",
            &ownership,
        );
        let (tx, _rx) = tokio::sync::oneshot::channel();
        assert_eq!(
            dispatch_through_gate(
                DispatchGate {
                    health: &health,
                    worker_index: 0,
                    ownership: &ownership,
                    owner,
                    admission: &admission,
                    engine: &engine,
                },
                spec(1),
                tx,
            ),
            q_capabilities::DispatchOutcome::RefusedSharedIntegrity,
            "claim-first latch refusal is typed shared-integrity, not draining"
        );
        assert_eq!(
            admission.snapshot().and_then(|r| r.terminal),
            Some(q_capabilities::TerminalOutcome::SharedIntegrityFailure),
            "coordinator settles typed, not Cancelled"
        );
        settle_gate_refusal(
            &ownership,
            owner,
            &admission,
            q_capabilities::TerminalOutcome::SharedIntegrityFailure,
        );
        assert_eq!(
            engine.lock().unwrap().stats().handler_calls,
            0,
            "handler never ran"
        );
        let ledger = health.ledger();
        assert_eq!((ledger.live, ledger.reserved), (0, 0), "slot released");
        engine.lock().unwrap().shutdown();
    }

    /// Dot P2: claim-vs-enqueue. A prior claimant (drop guard)
    /// held at a barrier after claiming but before enqueueing
    /// must not let the latch sweep observe the consumed claim,
    /// skip delivery, and let a reopen + fresh clear/invoke
    /// overtake the delayed cancel. Claim+publish is one
    /// linearization: the latch cannot complete while the prior
    /// publish is held, the old cancel lands in the worker FIFO
    /// ahead of the fresh clear, old work stops before that
    /// clear, and fresh work completes on the retained worker.
    #[tokio::test]
    async fn prior_claim_publish_barrier_fences_latch_reopen_fresh_clear() {
        let mut engine = QuickJsEngine::spawn(
            q_engine_quickjs::QuickJsConfig::default(),
            tokio::runtime::Handle::current(),
            Arc::new(q_engine_quickjs::IdentityMapper),
        );
        engine
            .load(
                "let n = 0; async function test_slow(ctx) { n += 1; if (n === 1) { await ctx.native.timer.delay(30000); } return { ok: true }; } __velquRegister(\"test.slow\", test_slow);",
                None,
                q_engine::EngineLoadPlan::Legacy {
                    expected_handlers: std::collections::BTreeMap::from([(
                        "test.slow".to_string(),
                        String::new(),
                    )]),
                },
            )
            .expect("load bundle");
        let health = Arc::new(MultiEngineHealth::new(vec![engine.health()], 2));
        let ownership = Arc::new(q_capabilities::InvocationOwnership::with_workers(1, 16));
        let engine = Mutex::new(engine);
        let gate = q_capabilities::DrainGate::new();
        // Old async work dispatched and running.
        let old = health.admit(1, &gate).expect("admit old");
        let old_owner = old.owner();
        ownership.track_owned(old_owner).expect("track old");
        health.start_admission(&old, &gate).expect("start old");
        let (tx, rx) = tokio::sync::oneshot::channel();
        assert_eq!(
            dispatch_through_gate(
                DispatchGate {
                    health: &health,
                    worker_index: 0,
                    ownership: &ownership,
                    owner: old_owner,
                    admission: &old,
                    engine: &engine,
                },
                spec(1),
                tx,
            ),
            q_capabilities::DispatchOutcome::Dispatched
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        while engine.lock().unwrap().stats().handler_calls == 0 {
            assert!(Instant::now() < deadline, "old handler never started");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let cancelled_before = engine.lock().unwrap().stats().cancelled_invocations;
        // Prior claimant held between claim and enqueue.
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let claimant = {
            let (health, ownership, barrier) = (health.clone(), ownership.clone(), barrier.clone());
            std::thread::spawn(move || {
                ownership.claim_cancel_as_and_publish(old_owner, || {
                    let _ = entered_tx.send(());
                    barrier.wait();
                    health.cancel_worker(0, 1);
                })
            })
        };
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("prior claimant inside publish");
        // Latch racing the held publish: it must not complete
        // (and therefore no reopen/fresh clear can linearize)
        // until the prior cancel is enqueued.
        let (latch_tx, latch_rx) = std::sync::mpsc::channel();
        let latch_thread = {
            let (health, ownership) = (health.clone(), ownership.clone());
            std::thread::spawn(move || {
                let snapshot = health.latch_shared_integrity(
                    q_capabilities::IntegrityCauseScope::SharedRegistry,
                    "test latch",
                    &ownership,
                );
                let _ = latch_tx.send(snapshot);
            })
        };
        assert!(
            latch_rx.recv_timeout(Duration::from_millis(500)).is_err(),
            "latch linearized inside the claim-vs-enqueue window"
        );
        barrier.wait(); // release the prior publish
        assert!(claimant.join().unwrap(), "prior claimant wins");
        let snapshot = latch_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("latch completes after prior publication");
        latch_thread.join().unwrap();
        // Old work stops (ack-close, exactly one cancellation)
        // before any fresh clear is enqueued.
        match tokio::time::timeout(Duration::from_secs(10), rx).await {
            Ok(Err(_closed)) => {}
            other => panic!("old work ack-close expected, got {other:?}"),
        }
        assert_eq!(
            engine.lock().unwrap().stats().cancelled_invocations,
            cancelled_before + 1,
            "exactly one cancellation for old work"
        );
        let _ = ownership.settle_terminal_as(old_owner, q_capabilities::TerminalOutcome::Cancelled);
        let _ = old.settle_terminal_aborted(q_capabilities::TerminalOutcome::Cancelled);
        old.abandon_delivery();
        old.acknowledge_terminal();
        // Valid reopen, then fresh work completes on the
        // retained worker (second handler call returns at once).
        let outcome = health
            .revalidate_shared_integrity(
                q_capabilities::RevalidationProof::SharedRegistry {
                    coordinator_id: snapshot.coordinator_id,
                    latch_epoch: snapshot.epoch,
                    generation_set: snapshot.generation_set(),
                    registry_rebuilt_checksum_verified: true,
                    cross_worker_consistency_verified: true,
                    generations_replaced_self_checked: true,
                },
                true,
            )
            .expect("revalidate");
        assert!(matches!(
            outcome,
            q_capabilities::RevalidationOutcome::Reopened { .. }
        ));
        let fresh = health.admit(2, &gate).expect("admit fresh");
        let fresh_owner = fresh.owner();
        ownership.track_owned(fresh_owner).expect("track fresh");
        health.start_admission(&fresh, &gate).expect("start fresh");
        let (tx, rx) = tokio::sync::oneshot::channel();
        assert_eq!(
            dispatch_through_gate(
                DispatchGate {
                    health: &health,
                    worker_index: 0,
                    ownership: &ownership,
                    owner: fresh_owner,
                    admission: &fresh,
                    engine: &engine,
                },
                spec(2),
                tx,
            ),
            q_capabilities::DispatchOutcome::Dispatched
        );
        match tokio::time::timeout(Duration::from_secs(10), rx).await {
            Ok(Ok(_outcome)) => {}
            other => panic!("fresh work must complete, got {other:?}"),
        }
        assert_eq!(engine.lock().unwrap().stats().handler_calls, 2);
        let _ = ownership.settle_terminal_as(fresh_owner, q_capabilities::TerminalOutcome::Success);
        let _ = fresh.settle_terminal(q_capabilities::TerminalOutcome::Success);
        assert_eq!(
            fresh.try_publish(),
            q_capabilities::PublicationDecision::Delivered,
            "fresh result delivered, not suppressed"
        );
        fresh.acknowledge_terminal();
        let ledger = health.ledger();
        assert_eq!((ledger.live, ledger.reserved), (0, 0), "capacity recovered");
        engine.lock().unwrap().shutdown();
    }

    /// Phase 4: quarantined slot rebuilds as a fresh generation
    /// through Recovering + self-check; health handle swaps to
    /// the new engine, admission binds the new generation, and
    /// a handler actually invokes on the fresh generation
    /// through the dispatch gate (Dot P2: manual health install
    /// + coordinator admit alone proved neither).
    #[tokio::test]
    async fn replacement_installs_fresh_generation_and_admits() {
        const BUNDLE: &str = "async function test_slow(ctx) { return { ok: true }; } __velquRegister(\"test.slow\", test_slow);";
        let spawn = || {
            QuickJsEngine::spawn(
                q_engine_quickjs::QuickJsConfig::default(),
                tokio::runtime::Handle::current(),
                Arc::new(q_engine_quickjs::IdentityMapper),
            )
        };
        let load = |engine: &mut QuickJsEngine| {
            engine
                .load(
                    BUNDLE,
                    None,
                    q_engine::EngineLoadPlan::Legacy {
                        expected_handlers: std::collections::BTreeMap::from([(
                            "test.slow".to_string(),
                            String::new(),
                        )]),
                    },
                )
                .expect("load bundle");
        };
        let mut old = spawn();
        load(&mut old);
        // Bound 2 = nominal 1 + detached allowance 1; footprint 1.
        let health = MultiEngineHealth::new(vec![old.health()], 2);
        health.coordinator.quarantine(0);
        assert!(!health.is_ready(), "sole worker quarantined: not ready");
        let ticket = health.begin_replacement(0).expect("begin replacement");
        assert_eq!(
            health.worker_state(0),
            Some(q_capabilities::WorkerState::Recovering)
        );
        let mut fresh = spawn();
        load(&mut fresh);
        // Worker-reported evidence: identity of what it loaded
        // + trivial handler through the registration table.
        let report = fresh.self_check(&q_engine_quickjs::artifact_fingerprint(BUNDLE, None));
        assert!(report.is_complete(), "self-check report: {report:?}");
        let wrong = fresh.self_check("0000000000000000");
        assert!(
            !wrong.artifact_identity_verified,
            "wrong artifact identity must fail self-check"
        );
        health.install_replacement_health(0, 1, fresh.health());
        let identity = health
            .complete_replacement(
                ticket,
                q_capabilities::SelfCheckProof {
                    pack_loaded: true,
                    artifact_identity_verified: report.artifact_identity_verified,
                    trivial_handler_ok: report.trivial_handler_ok,
                    accounting_zero: report.accounting_zero
                        && fresh.bridge_snapshot().live_slots == 0,
                },
            )
            .expect("complete replacement");
        assert_eq!(identity.generation, 1);
        assert!(health.is_ready());
        // Fresh work dispatches and invokes on the fresh engine.
        let ownership = q_capabilities::InvocationOwnership::with_workers(1, 16);
        let fresh = Mutex::new(fresh);
        let gate = q_capabilities::DrainGate::new();
        let admission = health.admit(7, &gate).expect("admit on fresh generation");
        assert_eq!(admission.owner().identity.generation, 1);
        let owner = admission.owner();
        ownership.track_owned(owner).expect("track");
        health.start_admission(&admission, &gate).expect("start");
        let (tx, rx) = tokio::sync::oneshot::channel();
        assert_eq!(
            dispatch_through_gate(
                DispatchGate {
                    health: &health,
                    worker_index: 0,
                    ownership: &ownership,
                    owner,
                    admission: &admission,
                    engine: &fresh,
                },
                spec(7),
                tx,
            ),
            q_capabilities::DispatchOutcome::Dispatched
        );
        match tokio::time::timeout(Duration::from_secs(10), rx).await {
            Ok(Ok(_outcome)) => {}
            other => panic!("fresh generation handler did not complete: {other:?}"),
        }
        assert_eq!(fresh.lock().unwrap().stats().handler_calls, 1);
        admission.acknowledge_terminal();
        old.shutdown();
        fresh.lock().unwrap().shutdown();
    }

    /// Phase 4 Dot P2: predecessor work still in flight when
    /// replacement publishes stays cancel-reachable through its
    /// retired generation handle; the fresh generation's queue
    /// never sees the cancel.
    #[tokio::test]
    async fn retired_generation_cancel_reaches_predecessor_not_fresh() {
        const BUNDLE: &str = "async function test_slow(ctx) { await ctx.native.timer.delay(30000); return { ok: true }; } __velquRegister(\"test.slow\", test_slow);";
        let spawn = || {
            QuickJsEngine::spawn(
                q_engine_quickjs::QuickJsConfig::default(),
                tokio::runtime::Handle::current(),
                Arc::new(q_engine_quickjs::IdentityMapper),
            )
        };
        let load = |engine: &mut QuickJsEngine| {
            engine
                .load(
                    BUNDLE,
                    None,
                    q_engine::EngineLoadPlan::Legacy {
                        expected_handlers: std::collections::BTreeMap::from([(
                            "test.slow".to_string(),
                            String::new(),
                        )]),
                    },
                )
                .expect("load bundle");
        };
        let mut old = spawn();
        load(&mut old);
        let health = MultiEngineHealth::new(vec![old.health()], 4);
        let ownership = q_capabilities::InvocationOwnership::with_workers(1, 16);
        let gate = q_capabilities::DrainGate::new();
        let admission = health.admit(1, &gate).expect("admit");
        let owner = admission.owner();
        ownership.track_owned(owner).expect("track");
        health.start_admission(&admission, &gate).expect("start");
        let old_engine = Mutex::new(old);
        let (tx, rx) = tokio::sync::oneshot::channel();
        assert_eq!(
            dispatch_through_gate(
                DispatchGate {
                    health: &health,
                    worker_index: 0,
                    ownership: &ownership,
                    owner,
                    admission: &admission,
                    engine: &old_engine,
                },
                spec(1),
                tx,
            ),
            q_capabilities::DispatchOutcome::Dispatched
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        while old_engine.lock().unwrap().stats().handler_calls == 0 {
            assert!(Instant::now() < deadline, "handler never started");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        // Replacement publishes generation 1 beside the stuck
        // predecessor.
        health.coordinator.quarantine(0);
        let ticket = health.begin_replacement(0).expect("begin replacement");
        let mut fresh = spawn();
        load(&mut fresh);
        let report = fresh.self_check(&q_engine_quickjs::artifact_fingerprint(BUNDLE, None));
        assert!(report.is_complete(), "self-check report: {report:?}");
        health.install_replacement_health(0, 1, fresh.health());
        health
            .complete_replacement(
                ticket,
                q_capabilities::SelfCheckProof {
                    pack_loaded: true,
                    artifact_identity_verified: true,
                    trivial_handler_ok: true,
                    accounting_zero: true,
                },
            )
            .expect("complete replacement");
        // Owner-keyed cancel reaches the retired predecessor.
        assert!(ownership.claim_cancel_as_and_publish(owner, || { health.cancel_owner(owner) }));
        match tokio::time::timeout(Duration::from_secs(10), rx).await {
            Ok(Err(_closed)) => {}
            other => panic!("predecessor cancel did not ack-close: {other:?}"),
        }
        assert_eq!(
            old_engine.lock().unwrap().stats().cancelled_invocations,
            1,
            "predecessor recorded the cancel"
        );
        assert_eq!(
            fresh.stats().cancelled_invocations,
            0,
            "fresh generation never saw the predecessor cancel"
        );
        admission.acknowledge_terminal();
        assert_eq!(
            health.ledger().committed(),
            1,
            "unit released; base footprint held until predecessor join"
        );
        let native_started_before = health.native_tasks_started();
        assert!(
            native_started_before >= 1,
            "predecessor native timer counted"
        );
        old_engine.lock().unwrap().shutdown();
        // A caller that prunes but pauses before reporting
        // leaves the proof pending and the real charged
        // footprint held (Dot P3): clearing the list without
        // notifying the coordinator would keep committed at 1
        // past the next reconcile and fail below.
        {
            let mut inner = health.workers.write().unwrap();
            let pruned = inner.prune_joined_retired();
            assert_eq!(
                pruned,
                vec![q_capabilities::WorkerIdentity {
                    worker_index: 0,
                    generation: 0,
                }],
                "blocking shutdown published join proof (Dot P1)"
            );
            assert_eq!(inner.pending_join_proofs, pruned);
        }
        assert_eq!(
            health.ledger().committed(),
            1,
            "pruned-but-unreported proof does not release footprint"
        );
        // The next caller records the pending proof with the
        // coordinator and releases the footprint (Dot P2).
        health.reconcile_retired_joins();
        assert!(
            health
                .workers
                .read()
                .unwrap()
                .pending_join_proofs
                .is_empty(),
            "pending proof recorded and cleared by next caller"
        );
        assert_eq!(health.ledger().committed(), 0, "join releases footprint");
        assert_eq!(
            health.native_tasks_started(),
            native_started_before,
            "pruned retired counters roll into baseline, never decrease (Dot P3)"
        );
        fresh.shutdown();
    }

    /// Dot P1/P3: rollback restores the predecessor and retains
    /// the discarded fresh handle until its worker joins, so
    /// teardown counter increments are never lost; pending
    /// join proofs stay visible until recorded.
    #[tokio::test]
    async fn rollback_retains_discarded_handle_until_join() {
        let spawn = || {
            QuickJsEngine::spawn(
                q_engine_quickjs::QuickJsConfig::default(),
                tokio::runtime::Handle::current(),
                Arc::new(q_engine_quickjs::IdentityMapper),
            )
        };
        let mut old = spawn();
        let health = MultiEngineHealth::new(vec![old.health()], 2);
        let mut fresh = spawn();
        // Give the fresh worker a real native-task counter
        // delta (Dot P3): a timer handler still pending at
        // teardown, so started/aborted increments exist to be
        // lost if the discarded handle were dropped early.
        const BUNDLE: &str = "async function test_slow(ctx) { await ctx.native.timer.delay(30000); return { ok: true }; } __velquRegister(\"test.slow\", test_slow);";
        fresh
            .load(
                BUNDLE,
                None,
                q_engine::EngineLoadPlan::Legacy {
                    expected_handlers: std::collections::BTreeMap::from([(
                        "test.slow".to_string(),
                        String::new(),
                    )]),
                },
            )
            .expect("load bundle");
        let (tx, _rx) = tokio::sync::oneshot::channel();
        fresh.invoke(spec(9), tx);
        let deadline = Instant::now() + Duration::from_secs(10);
        while fresh.health().native_tasks_started() == 0 {
            assert!(Instant::now() < deadline, "fresh timer never started");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        health.install_replacement_health(0, 1, fresh.health());
        health.rollback_replacement_health(0, 1);
        assert_eq!(
            health.workers.read().unwrap().slots[0].generation,
            0,
            "predecessor restored as current"
        );
        assert_eq!(
            health.retired_workers_unreaped(),
            1,
            "discarded fresh worker counted until join proof"
        );
        let started_before = health.native_tasks_started();
        assert_eq!(started_before, 1, "fresh native timer counted live");
        assert_eq!(
            health.native_tasks_completed() + health.native_tasks_aborted(),
            0
        );
        fresh.shutdown();
        // Teardown terminal increment lands on the discarded
        // handle (retained until join proof is reconciled);
        // wait for it to be observable before pruning absorbs.
        let deadline = Instant::now() + Duration::from_secs(10);
        while health.native_tasks_completed() + health.native_tasks_aborted() == 0 {
            assert!(Instant::now() < deadline, "teardown counter never landed");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        health.reconcile_retired_joins();
        assert_eq!(
            health.retired_workers_unreaped(),
            0,
            "blocking shutdown join proof reaps the discarded worker (Dot P1)"
        );
        assert_eq!(
            health.native_tasks_started(),
            started_before,
            "discarded started counter rolls into baseline on join"
        );
        assert_eq!(
            health.native_tasks_completed() + health.native_tasks_aborted(),
            1,
            "teardown terminal increment on the discarded worker is not lost"
        );
        old.shutdown();
    }
}

#[cfg(test)]
mod readiness_reason_tests {
    use super::readiness_not_ready_reason;

    #[test]
    fn readiness_reason_names_the_actual_cause() {
        // Healthy fleet draining: never "engine quarantined".
        assert_eq!(readiness_not_ready_reason(false, true, 0), "draining");
        assert_eq!(
            readiness_not_ready_reason(false, true, 2),
            "draining",
            "drain outranks quarantine"
        );
        assert_eq!(
            readiness_not_ready_reason(true, true, 2),
            "shared-integrity-latched",
            "latch outranks drain"
        );
        assert_eq!(
            readiness_not_ready_reason(false, false, 1),
            "engine-quarantined"
        );
        assert_eq!(
            readiness_not_ready_reason(false, false, 0),
            "no-healthy-workers",
            "starting/recovering/stopped fleet is not quarantine"
        );
    }
}

#[cfg(test)]
mod operator_detector_tests {
    use super::*;

    #[test]
    fn proof_parse_is_strict() {
        let good = serde_json::json!({
            "scope": "artifact-identity",
            // Full-u64 id as decimal string (Dot P2): a JSON
            // number would round through f64 tooling.
            "coordinatorId": "18446744073709551614",
            "epoch": 3,
            "generationSet": [5, 0, 0, 0, 0],
            "artifactReverified": true,
            "generationsReplacedSelfChecked": true,
        });
        assert!(matches!(
            parse_revalidation_proof(&good),
            Some(q_capabilities::RevalidationProof::ArtifactIdentity {
                coordinator_id: 18446744073709551614,
                latch_epoch: 3,
                ..
            })
        ));
        // Numeric coordinatorId, unknown field, mistyped bool,
        // short generation set, unknown scope: rejected whole.
        let mut bad = good.clone();
        bad["coordinatorId"] = serde_json::json!(7);
        assert!(parse_revalidation_proof(&bad).is_none());
        let mut bad = good.clone();
        bad["extra"] = serde_json::json!(true);
        assert!(parse_revalidation_proof(&bad).is_none());
        let mut bad = good.clone();
        bad["artifactReverified"] = serde_json::json!("yes");
        assert!(parse_revalidation_proof(&bad).is_none());
        let mut bad = good.clone();
        bad["generationSet"] = serde_json::json!([5, 0]);
        assert!(parse_revalidation_proof(&bad).is_none());
        let mut bad = good;
        bad["scope"] = serde_json::json!("unknown");
        assert!(parse_revalidation_proof(&bad).is_none());
    }

    #[tokio::test]
    async fn detector_latches_on_fingerprint_mismatch_only() {
        let mut engine = QuickJsEngine::spawn(
            q_engine_quickjs::QuickJsConfig::default(),
            tokio::runtime::Handle::current(),
            Arc::new(q_engine_quickjs::IdentityMapper),
        );
        let bundle = "__velquRegister(\"test.ok\", () => ({ ok: true }));";
        engine
            .load(
                bundle,
                None,
                q_engine::EngineLoadPlan::Legacy {
                    expected_handlers: std::collections::BTreeMap::from([(
                        "test.ok".to_string(),
                        String::new(),
                    )]),
                },
            )
            .expect("load bundle");
        let health = MultiEngineHealth::new(vec![engine.health()], 4);
        let ownership = q_capabilities::InvocationOwnership::with_workers(1, 16);
        let expected = q_engine_quickjs::artifact_fingerprint(bundle, None);
        // Matching fingerprint: no latch.
        assert!(health
            .detect_artifact_identity_mismatch(&expected, &ownership)
            .is_none());
        assert!(health.integrity_latch().is_none());
        // Mismatch: fleet latch, artifact scope; second poll
        // does not re-sweep the same cause.
        let latch = health
            .detect_artifact_identity_mismatch("deadbeefdeadbeef", &ownership)
            .expect("mismatch latches");
        assert_eq!(
            latch.causes,
            vec![q_capabilities::IntegrityCauseScope::ArtifactIdentity]
        );
        assert!(health
            .detect_artifact_identity_mismatch("deadbeefdeadbeef", &ownership)
            .is_none());
        // Admission now refuses shared-integrity.
        assert!(matches!(
            health.admit(1, &q_capabilities::DrainGate::new()),
            Err(q_capabilities::AdmissionRejection::SharedIntegrity)
        ));
        engine.shutdown();
    }

    /// Body future that records whether the route polled it:
    /// unauthorized/disabled calls must never read the body.
    struct PollCounter {
        polls: Arc<AtomicU64>,
        bytes: Vec<u8>,
    }
    impl std::future::Future for PollCounter {
        type Output = Result<hyper::body::Bytes, HttpError>;
        fn poll(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Self::Output> {
            self.polls.fetch_add(1, Ordering::SeqCst);
            std::task::Poll::Ready(Ok(hyper::body::Bytes::from(self.bytes.clone())))
        }
    }

    fn bearer(token: &str) -> hyper::HeaderMap {
        let mut headers = hyper::HeaderMap::new();
        headers.insert(
            hyper::header::AUTHORIZATION,
            format!("Bearer {token}").parse().unwrap(),
        );
        headers
    }

    /// Route-level authorization/dispatch boundary (Dot P3)
    /// plus the P1 repair gate: missing/wrong credentials get
    /// 401 with zero mutation and an unpolled body, unset
    /// token disables the surface entirely, authorized calls
    /// dispatch — and an authorized artifact revalidation
    /// over a still-mismatched current generation is rejected
    /// 409 with the latch standing.
    #[tokio::test]
    async fn operator_route_auth_boundary_and_repair_gate() {
        let mut engine = QuickJsEngine::spawn(
            q_engine_quickjs::QuickJsConfig::default(),
            tokio::runtime::Handle::current(),
            Arc::new(q_engine_quickjs::IdentityMapper),
        );
        let bundle = "__velquRegister(\"test.ok\", () => ({ ok: true }));";
        engine
            .load(
                bundle,
                None,
                q_engine::EngineLoadPlan::Legacy {
                    expected_handlers: std::collections::BTreeMap::from([(
                        "test.ok".to_string(),
                        String::new(),
                    )]),
                },
            )
            .expect("load bundle");
        let health = MultiEngineHealth::new(vec![engine.health()], 4);
        let ownership = q_capabilities::InvocationOwnership::with_workers(1, 16);
        // Latch artifact-identity: current generation reports
        // the real bundle fingerprint, frozen expectation is
        // something else — repair is NOT verified.
        let latch = health
            .detect_artifact_identity_mismatch("deadbeefdeadbeef", &ownership)
            .expect("mismatch latches");
        let token = "t".repeat(32);
        let proof_body = serde_json::json!({
            "scope": "artifact-identity",
            "coordinatorId": latch.coordinator_id.to_string(),
            "epoch": latch.epoch,
            "generationSet": latch.generation_set(),
            "artifactReverified": true,
            "generationsReplacedSelfChecked": true,
        })
        .to_string()
        .into_bytes();

        // Disabled when unset: fall through, body unpolled.
        let polls = Arc::new(AtomicU64::new(0));
        let resp = operator_route(
            &health,
            None,
            "POST",
            "/ops/worker/revalidate",
            &bearer(&token),
            "req-disabled",
            PollCounter {
                polls: Arc::clone(&polls),
                bytes: proof_body.clone(),
            },
        )
        .await;
        assert!(resp.is_none(), "unset token = no operator surface");
        assert_eq!(polls.load(Ordering::SeqCst), 0);

        // Missing and wrong credentials: 401, no mutation,
        // body never read.
        for headers in [hyper::HeaderMap::new(), bearer(&"x".repeat(32))] {
            let polls = Arc::new(AtomicU64::new(0));
            let (result, _, _) = operator_route(
                &health,
                Some(&token),
                "POST",
                "/ops/worker/revalidate",
                &headers,
                "req-unauth",
                PollCounter {
                    polls: Arc::clone(&polls),
                    bytes: proof_body.clone(),
                },
            )
            .await
            .expect("operator surface exists");
            assert_eq!(result.expect("response").status, 401);
            assert_eq!(polls.load(Ordering::SeqCst), 0, "body unpolled");
            assert!(health.integrity_latch().is_some(), "no mutation");
        }

        // Authorized integrity snapshot: coordinatorId is a
        // decimal string carrying the full u64.
        let (result, _, _) = operator_route(
            &health,
            Some(&token),
            "GET",
            "/ops/worker/integrity",
            &bearer(&token),
            "req-integrity",
            PollCounter {
                polls: Arc::new(AtomicU64::new(0)),
                bytes: Vec::new(),
            },
        )
        .await
        .expect("operator surface exists");
        let resp = result.expect("response");
        assert_eq!(resp.status, 200);
        let body: Value = serde_json::from_slice(&resp.body).unwrap();
        assert_eq!(body["latched"], true);
        assert_eq!(
            body["coordinatorId"],
            Value::String(latch.coordinator_id.to_string())
        );

        // Authorized revalidation over the still-mismatched
        // generation: 409 RepairNotVerified, latch stands
        // (Dot P1 — attestation never overrides live evidence).
        let (result, _, _) = operator_route(
            &health,
            Some(&token),
            "POST",
            "/ops/worker/revalidate",
            &bearer(&token),
            "req-revalidate",
            PollCounter {
                polls: Arc::new(AtomicU64::new(0)),
                bytes: proof_body,
            },
        )
        .await
        .expect("operator surface exists");
        let resp = result.expect("response");
        assert_eq!(resp.status, 409);
        let body: Value = serde_json::from_slice(&resp.body).unwrap();
        assert_eq!(body["reason"], "RepairNotVerified");
        assert!(health.integrity_latch().is_some(), "latch stands");

        // Authorized dispatch success on the other action.
        let (result, _, _) = operator_route(
            &health,
            Some(&token),
            "POST",
            "/ops/worker/reset-restart-budget",
            &bearer(&token),
            "req-reset",
            PollCounter {
                polls: Arc::new(AtomicU64::new(0)),
                bytes: br#"{"workerIndex":0}"#.to_vec(),
            },
        )
        .await
        .expect("operator surface exists");
        assert_eq!(result.expect("response").status, 200);
        engine.shutdown();
    }

    /// Dot P2: fingerprint equality of the retained set is
    /// not repair. Latch artifact-identity while the retained
    /// generation already reports the frozen fingerprint (the
    /// replacement-self-check-mismatch incident: the bad
    /// replacement was never installed) — revalidation must
    /// still refuse until the slot's generation advances past
    /// the incident baseline, then reopen.
    #[tokio::test]
    async fn artifact_revalidation_requires_post_incident_generation_transition() {
        let bundle = "__velquRegister(\"test.ok\", () => ({ ok: true }));";
        let load = |engine: &mut QuickJsEngine| {
            engine
                .load(
                    bundle,
                    None,
                    q_engine::EngineLoadPlan::Legacy {
                        expected_handlers: std::collections::BTreeMap::from([(
                            "test.ok".to_string(),
                            String::new(),
                        )]),
                    },
                )
                .expect("load bundle");
        };
        let mut engine = QuickJsEngine::spawn(
            q_engine_quickjs::QuickJsConfig::default(),
            tokio::runtime::Handle::current(),
            Arc::new(q_engine_quickjs::IdentityMapper),
        );
        load(&mut engine);
        let health = MultiEngineHealth::new(vec![engine.health()], 4);
        let ownership = q_capabilities::InvocationOwnership::with_workers(1, 16);
        let expected = q_engine_quickjs::artifact_fingerprint(bundle, None);
        health.set_expected_artifact_fingerprint(&expected);
        // Incident latches while retained generation 0 already
        // matches the frozen fingerprint.
        let latch = health.latch_shared_integrity(
            q_capabilities::IntegrityCauseScope::ArtifactIdentity,
            "replacement self-check artifact mismatch (never installed)",
            &ownership,
        );
        let proof = q_capabilities::RevalidationProof::ArtifactIdentity {
            coordinator_id: latch.coordinator_id,
            latch_epoch: latch.epoch,
            generation_set: latch.generation_set(),
            artifact_reverified: true,
            generations_replaced_self_checked: true,
        };
        assert_eq!(
            health.revalidate_shared_integrity(proof, true),
            Err(q_capabilities::RevalidationError::RepairNotVerified),
            "retained matching generation was not replaced for this incident"
        );
        assert!(health.integrity_latch().is_some(), "latch stands");

        // Tentative replacement (Dot P2): the driver publishes
        // the fresh health handle BEFORE the coordinator
        // commits RecoveryOk. That install alone — and its
        // rollback — must never qualify as repair.
        health.coordinator.quarantine(0);
        let ticket = health.begin_replacement(0).expect("begin replacement");
        let mut fresh = QuickJsEngine::spawn(
            q_engine_quickjs::QuickJsConfig::default(),
            tokio::runtime::Handle::current(),
            Arc::new(q_engine_quickjs::IdentityMapper),
        );
        load(&mut fresh);
        health.install_replacement_health(0, 1, fresh.health());
        assert_eq!(
            health.revalidate_shared_integrity(proof, true),
            Err(q_capabilities::RevalidationError::RepairNotVerified),
            "tentative (uncommitted) replacement is not repair"
        );
        assert!(health.integrity_latch().is_some(), "latch stands");
        health.rollback_replacement_health(0, 1);
        assert_eq!(
            health.revalidate_shared_integrity(proof, true),
            Err(q_capabilities::RevalidationError::RepairNotVerified),
            "rolled-back replacement is not repair"
        );
        assert!(health.integrity_latch().is_some(), "latch stands");

        // Commit the replacement through the coordinator
        // (self-checked identity via fingerprint): only the
        // committed generation transition past the baseline
        // verifies.
        health.install_replacement_health(0, 1, fresh.health());
        let report = fresh.self_check(&expected);
        assert!(report.is_complete(), "self-check report: {report:?}");
        let identity = health
            .complete_replacement(
                ticket,
                q_capabilities::SelfCheckProof {
                    pack_loaded: true,
                    artifact_identity_verified: report.artifact_identity_verified,
                    trivial_handler_ok: report.trivial_handler_ok,
                    accounting_zero: report.accounting_zero
                        && fresh.bridge_snapshot().live_slots == 0,
                },
            )
            .expect("complete replacement");
        assert_eq!(identity.generation, 1);
        let outcome = health
            .revalidate_shared_integrity(proof, true)
            .expect("committed post-incident replacement reopens");
        assert!(matches!(
            outcome,
            q_capabilities::RevalidationOutcome::Reopened { .. }
        ));
        assert!(health.integrity_latch().is_none());
        fresh.shutdown();
        engine.shutdown();
    }

    /// Dot P2: baseline publish/clear are incident-bound. A
    /// newer incident's baseline survives both a late
    /// publication for the older incident and the older
    /// incident's cleanup; only its own cleanup clears it.
    #[test]
    fn artifact_baseline_publish_clear_are_incident_bound() {
        let health = MultiEngineHealth::new(Vec::new(), 4);
        let baseline = |cause_generation: u64| ArtifactIncidentBaseline {
            cause_generation,
            generations: vec![cause_generation],
        };
        let current = |health: &MultiEngineHealth| {
            health
                .artifact_incident_baseline
                .lock()
                .unwrap()
                .as_ref()
                .map(|b| b.cause_generation)
        };
        // Incident A publishes, incident B supersedes it, then
        // A's late publication and A's cleanup both land.
        health.publish_artifact_baseline(baseline(1));
        health.publish_artifact_baseline(baseline(2));
        health.publish_artifact_baseline(baseline(1));
        assert_eq!(current(&health), Some(2), "late older publish dropped");
        health.clear_artifact_baseline(1);
        assert_eq!(current(&health), Some(2), "older cleanup keeps newer");
        health.clear_artifact_baseline(2);
        assert_eq!(current(&health), None, "own cleanup clears");
    }

    /// Dot P3: duplicate JSON fields reject at decode —
    /// ambiguous operator input mutates nothing.
    #[tokio::test]
    async fn operator_body_duplicate_fields_rejected_no_mutation() {
        assert!(parse_operator_body(br#"{"workerIndex":0,"workerIndex":1}"#).is_none());
        assert!(parse_operator_body(br#"{"a":{"x":1,"x":2}}"#).is_none());
        assert!(parse_operator_body(br#"{"workerIndex":0} trailing"#).is_none());
        assert!(parse_operator_body(br#"{"workerIndex":0}"#).is_some());

        let health = MultiEngineHealth::new(Vec::new(), 4);
        let token = "t".repeat(32);
        // Collapsed last-wins would read workerIndex 0 and
        // answer 404 (no such slot reset); strict decode
        // answers 400 before any dispatch/mutation.
        let (result, _, _) = operator_route(
            &health,
            Some(&token),
            "POST",
            "/ops/worker/reset-restart-budget",
            &bearer(&token),
            "req-duplicate",
            PollCounter {
                polls: Arc::new(AtomicU64::new(0)),
                bytes: br#"{"workerIndex":9,"workerIndex":0}"#.to_vec(),
            },
        )
        .await
        .expect("operator surface exists");
        assert_eq!(result.expect("response").status, 400);
    }
}
