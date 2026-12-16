//! M8-002: native Prometheus text exposition over lock-free bounded counters.
//!
//! Design constraints (owner-reviewed):
//! - NO engine mutex on the scrape path: every value here is an atomic
//!   read from `ServeState` atomics, `EngineHealth` (worker-shared block +
//!   bridge counters), or the drain/load-shed/drain counters. The only
//!   lock taken is `InvocationOwnership::stats()`'s short bookkeeping
//!   mutex — never the engine mutex.
//! - NO invented latency histograms: `RouteStatusMetrics` keeps totals +
//!   µs max, not buckets; runtime p95 stays proxy-side until a bounded
//!   histogram is added deliberately.
//! - NO dynamic labels: the only label sets are the fixed `status_class`
//!   (4 values) and the closed load-shed reason set (7 values). No URL
//!   path, request id, error message, or header-derived labels.
//! - Excluded (documented choice): QuickJS `heapUsedBytes` requires the
//!   engine mutex; it stays in the drain-time `ops.worker.status` event
//!   until a lock-free cached snapshot is justified.

use std::fmt::Write as _;
use std::sync::atomic::Ordering;

use crate::serve::ServeState;
use q_capabilities::LOAD_SHED_KINDS;

/// Closed load-shed reason label set — index order matches
/// `LoadShedCounters::snapshot_counts` (`kind()` strings).
pub const LOAD_SHED_REASONS: [&str; LOAD_SHED_KINDS] = [
    "worker_queue_full",
    "all_workers_full",
    "global_admission_full",
    "class_ceiling",
    "long_running_slots",
    "draining",
    "tracking_full",
];

/// Render the full Prometheus 0.0.4 text exposition for one scrape.
pub fn render(state: &ServeState) -> String {
    let mut out = String::with_capacity(2048);

    // ---- runtime request/status counters (always-on aggregation)
    let agg = state.route_metrics.aggregate_status_snapshot();
    out.push_str("# HELP velqu_http_requests_total HTTP requests completed, aggregated by response status class.\n");
    out.push_str("# TYPE velqu_http_requests_total counter\n");
    for (class, n) in [
        ("2xx", agg.ok_2xx),
        ("3xx", agg.redirect_3xx),
        ("4xx", agg.client_error_4xx),
        ("5xx", agg.server_error_5xx),
    ] {
        let _ = writeln!(
            out,
            "velqu_http_requests_total{{status_class=\"{class}\"}} {n}"
        );
    }

    // ---- pressure: dispatcher queue + request slots
    let queue_pending = state.metrics.queue_pending.load(Ordering::Relaxed);
    out.push_str("# HELP velqu_dispatcher_queue_length Dispatched invocations currently pending across worker queues.\n");
    out.push_str("# TYPE velqu_dispatcher_queue_length gauge\n");
    let _ = writeln!(out, "velqu_dispatcher_queue_length {queue_pending}");
    out.push_str(
        "# HELP velqu_dispatcher_queue_capacity Configured admission queue bound (--max-queue).\n",
    );
    out.push_str("# TYPE velqu_dispatcher_queue_capacity gauge\n");
    let _ = writeln!(
        out,
        "velqu_dispatcher_queue_capacity {}",
        state.dispatcher_queue_capacity
    );
    // Phase 5 same-population fleet snapshot (one coordinator
    // lock; still no engine mutex on the scrape path).
    let fleet = state.health.metrics_snapshot();
    out.push_str("# HELP velqu_request_slots_live Committed invocation units bound to current worker generations (reserved queued + started unacked).\n");
    out.push_str("# TYPE velqu_request_slots_live gauge\n");
    let _ = writeln!(out, "velqu_request_slots_live {}", fleet.slots_live_total);
    out.push_str("# HELP velqu_request_slots_capacity Fleet-summed configured slot capacity (same population as velqu_request_slots_live).\n");
    out.push_str("# TYPE velqu_request_slots_capacity gauge\n");
    let _ = writeln!(
        out,
        "velqu_request_slots_capacity {}",
        fleet.slots_capacity_total
    );
    out.push_str("# HELP velqu_fleet_ready Fleet readiness (1 = at least one healthy worker, no drain/latch).\n");
    out.push_str("# TYPE velqu_fleet_ready gauge\n");
    let _ = writeln!(out, "velqu_fleet_ready {}", u8::from(fleet.fleet_ready));
    out.push_str("# HELP velqu_admission_allowed Admission allowed (1 = fleet ready and at least one eligible worker).\n");
    out.push_str("# TYPE velqu_admission_allowed gauge\n");
    let _ = writeln!(
        out,
        "velqu_admission_allowed {}",
        u8::from(fleet.admission_allowed)
    );
    out.push_str("# HELP velqu_workers Workers by state (closed label set).\n");
    out.push_str("# TYPE velqu_workers gauge\n");
    for (label, n) in [
        ("healthy", fleet.workers_healthy),
        ("eligible", fleet.workers_eligible),
        ("saturated", fleet.workers_saturated),
        ("quarantined", fleet.workers_quarantined),
        ("recovering", fleet.workers_recovering),
        ("draining", fleet.workers_draining),
        ("total", fleet.workers_total),
    ] {
        let _ = writeln!(out, "velqu_workers{{state=\"{label}\"}} {n}");
    }
    out.push_str("# HELP velqu_slots_capacity Slot capacity by population.\n");
    out.push_str("# TYPE velqu_slots_capacity gauge\n");
    for (label, n) in [
        ("healthy", fleet.slots_capacity_healthy),
        ("eligible", fleet.slots_capacity_eligible),
    ] {
        let _ = writeln!(out, "velqu_slots_capacity{{population=\"{label}\"}} {n}");
    }
    out.push_str("# HELP velqu_slots_live Committed units by population.\n");
    out.push_str("# TYPE velqu_slots_live gauge\n");
    for (label, n) in [
        ("eligible", fleet.slots_live_eligible),
        ("noneligible", fleet.slots_live_noneligible),
    ] {
        let _ = writeln!(out, "velqu_slots_live{{population=\"{label}\"}} {n}");
    }
    out.push_str("# HELP velqu_slots_available_for_admission Eligible-population admission headroom, bounded by aggregate physical headroom.\n");
    out.push_str("# TYPE velqu_slots_available_for_admission gauge\n");
    let _ = writeln!(
        out,
        "velqu_slots_available_for_admission {}",
        fleet.slots_available_for_admission
    );
    out.push_str("# HELP velqu_physical_ledger Aggregate physical ledger units.\n");
    out.push_str("# TYPE velqu_physical_ledger gauge\n");
    for (label, n) in [
        ("live", fleet.ledger.live),
        ("reserved", fleet.ledger.reserved),
        ("awaiting_ack", fleet.ledger.awaiting_ack),
        ("bound", fleet.ledger.bound),
        ("headroom", fleet.aggregate_physical_headroom),
        ("retired_footprint", fleet.retired_footprint_units),
        ("detached_footprint", fleet.detached_footprint_units),
    ] {
        let _ = writeln!(out, "velqu_physical_ledger{{kind=\"{label}\"}} {n}");
    }
    out.push_str("# HELP velqu_logical_pending Invocations without a terminal outcome.\n");
    out.push_str("# TYPE velqu_logical_pending gauge\n");
    let _ = writeln!(out, "velqu_logical_pending {}", fleet.logical_pending);
    out.push_str("# HELP velqu_admission_rejections_total Admission rejections by typed reason (closed label set).\n");
    out.push_str("# TYPE velqu_admission_rejections_total counter\n");
    for (label, n) in [
        ("shared-integrity", fleet.rejections[0]),
        ("draining", fleet.rejections[1]),
        ("physical-capacity", fleet.rejections[2]),
        ("saturated", fleet.rejections[3]),
        ("no-eligible-worker", fleet.rejections[4]),
        ("worker-ineligible", fleet.rejections[5]),
    ] {
        let _ = writeln!(
            out,
            "velqu_admission_rejections_total{{reason=\"{label}\"}} {n}"
        );
    }
    out.push_str("# HELP velqu_delivery_total Result delivery by outcome.\n");
    out.push_str("# TYPE velqu_delivery_total counter\n");
    let _ = writeln!(
        out,
        "velqu_delivery_total{{outcome=\"delivered\"}} {}",
        fleet.delivered
    );
    let _ = writeln!(
        out,
        "velqu_delivery_total{{outcome=\"suppressed_untrusted\"}} {}",
        fleet.suppressed_untrusted
    );
    out.push_str(
        "# HELP velqu_saturation_transitions_total Ready/Saturated hysteresis transitions.\n",
    );
    out.push_str("# TYPE velqu_saturation_transitions_total counter\n");
    let _ = writeln!(
        out,
        "velqu_saturation_transitions_total {}",
        fleet.saturation_transitions
    );
    out.push_str("# HELP velqu_replacement_deferred_physical_capacity_total Replacement attempts deferred at the physical bound.\n");
    out.push_str("# TYPE velqu_replacement_deferred_physical_capacity_total counter\n");
    let _ = writeln!(
        out,
        "velqu_replacement_deferred_physical_capacity_total {}",
        fleet.replacement_deferred_physical_capacity
    );
    out.push_str("# HELP velqu_shared_integrity_latched Shared-integrity latch state (1 = latched, admission fail-closed).\n");
    out.push_str("# TYPE velqu_shared_integrity_latched gauge\n");
    let _ = writeln!(
        out,
        "velqu_shared_integrity_latched {}",
        u8::from(fleet.shared_integrity_latched)
    );

    // ---- invocations pending (short bookkeeping mutex, never the engine mutex)
    let ownership = state.ownership.stats();
    out.push_str("# HELP velqu_invocations_pending Invocations awaiting settlement.\n");
    out.push_str("# TYPE velqu_invocations_pending gauge\n");
    let _ = writeln!(out, "velqu_invocations_pending {}", ownership.pending);

    // ---- load shedding: closed reason set
    let shed = state.load_shed.snapshot_counts();
    out.push_str("# HELP velqu_load_shed_total Requests refused by bounded admission, by closed reason set.\n");
    out.push_str("# TYPE velqu_load_shed_total counter\n");
    for (reason, n) in LOAD_SHED_REASONS.iter().zip(shed.iter()) {
        let _ = writeln!(out, "velqu_load_shed_total{{reason=\"{reason}\"}} {n}");
    }
    let drain_refused = state.drain_gate.refused();
    out.push_str(
        "# HELP velqu_drain_refused_total Requests refused because the instance is draining.\n",
    );
    out.push_str("# TYPE velqu_drain_refused_total counter\n");
    let _ = writeln!(out, "velqu_drain_refused_total {drain_refused}");

    // ---- worker lifecycle / health (lock-free worker-shared atomics)
    let quarantined = u8::from(state.health.is_quarantined());
    out.push_str("# HELP velqu_engine_quarantined Whether the QuickJS worker is quarantined (1 = dynamic JS routes fail closed).\n");
    out.push_str("# TYPE velqu_engine_quarantined gauge\n");
    let _ = writeln!(out, "velqu_engine_quarantined {quarantined}");
    let poison = state.health.poison_events();
    out.push_str(
        "# HELP velqu_worker_poison_events_total Cumulative worker quarantine/poison events.\n",
    );
    out.push_str("# TYPE velqu_worker_poison_events_total counter\n");
    let _ = writeln!(out, "velqu_worker_poison_events_total {poison}");
    let started = state.health.native_tasks_started();
    let completed = state.health.native_tasks_completed();
    let aborted = state.health.native_tasks_aborted();
    out.push_str("# HELP velqu_native_tasks_total Native operations by terminal state (started is cumulative; completed/aborted are terminal).\n");
    out.push_str("# TYPE velqu_native_tasks_total counter\n");
    let _ = writeln!(
        out,
        "velqu_native_tasks_total{{state=\"started\"}} {started}"
    );
    let _ = writeln!(
        out,
        "velqu_native_tasks_total{{state=\"completed\"}} {completed}"
    );
    let _ = writeln!(
        out,
        "velqu_native_tasks_total{{state=\"aborted\"}} {aborted}"
    );

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn load_shed_reason_labels_match_the_closed_set() {
        assert_eq!(LOAD_SHED_REASONS.len(), LOAD_SHED_KINDS);
        for r in LOAD_SHED_REASONS {
            assert!(!r.is_empty());
            assert_eq!(r, r.to_ascii_lowercase());
        }
    }
}
