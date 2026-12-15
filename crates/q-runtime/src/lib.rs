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

/// Run the server to completion; returns the process exit code.
#[allow(clippy::needless_return)]
pub fn run(source: PackSource, cfg: RunConfig) -> i32 {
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

    rt.block_on(async move {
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
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);

        // SIGTERM/SIGINT → graceful shutdown (RUN-008)
        let sig_tx = shutdown_tx.clone();
        tokio::spawn(async move {
            #[cfg(unix)]
            {
                let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                    .expect("SIGTERM handler");
                let mut int = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
                    .expect("SIGINT handler");
                tokio::select! {
                    _ = term.recv() => {}
                    _ = int.recv() => {}
                }
            }
            let _ = sig_tx.send(true);
        });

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
            "startupMs": t0.elapsed().as_secs_f64() * 1000.0,
            "stages": stages.iter()
                .map(|(k, v)| serde_json::json!({"stage": k, "ms": v}))
                .collect::<Vec<_>>(),
            "bundleEvalMs": load_stats.eval_ms,
        });
        println!("{startup_line}");

        let health = serve::MultiEngineHealth::new(
            engines.iter().map(|e| e.health()).collect(),
            // Aggregate physical bound: per-engine slot capacity x fleet.
            (limits.max_queue.max(1) as u64).saturating_mul(startup_workers.max(1) as u64),
        );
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
            // M3-007-B: starts Serving; flipped once by the signal task below.
            drain_gate: q_capabilities::DrainGate::new(),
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
        });
        let handler = serve::make_handler(Arc::clone(&state));
        // M3-007-B: the drain gate flips the INSTANT the shutdown signal
        // fires — new admissions are refused from that moment (the accept
        // loop also stops, but established keep-alive connections keep
        // being served, and every request they carry re-checks the gate).
        let mut drain_rx = shutdown_rx.clone();
        let drain_state = Arc::clone(&state);
        tokio::spawn(async move {
            let _ = drain_rx.changed().await;
            if *drain_rx.borrow() && drain_state.drain_gate.begin() {
                // Packet 2 Phase 2 (Astra P1): latch draining into
                // the admission coordinator at the same instant, so
                // admit/start revalidation and fleet readiness
                // observe the drain immediately.
                drain_state.health.begin_drain();
                let ownership = drain_state.ownership.stats();
                println!(
                    "{}",
                    serde_json::json!({
                        "level": "info",
                        "event": "drain.begin",
                        "pending": ownership.pending,
                    })
                );
                // BETA-006-B: bounded worker operations status at drain
                println!(
                    "{}",
                    serde_json::json!({
                        "level": "info",
                        "event": "ops.worker.status",
                        "status": serve::worker_ops_status(&drain_state),
                    })
                );
            }
        });
        // M3-007-C + Packet 2 Phase 3 (spec B3): in-flight
        // connections are ALLOWED to complete within the bounded
        // drain window (default 10s) + interrupt budget
        // (default 2s); stragglers are then force-aborted at the
        // host layer and force-settled logically in the
        // coordinator. This supersedes the former flat ADR-0031
        // 5s host budget for worker drain; the fetch-pool
        // quiescence below keeps its own 5s bound. Operators
        // must keep drain + interrupt + cleanup inside the
        // external supervisor's termination grace.
        let serve_drain = host
            .serve(
                listener,
                handler,
                shutdown_rx,
                std::time::Duration::from_millis(state.health.drain_config().total_ms()),
            )
            .await;
        let (drain_completed, drain_reaped, mut drain_aborted) = match serve_drain {
            Ok(d) => (d.completed, d.reaped_while_serving, d.aborted),
            Err(_) => (0, 0, 0),
        };
        // M3-007-D: defensive ownership sweep. Every aborted connection's
        // CancelOnDrop guard already settled its binding during the
        // abort; anything still live here would be a leaked cancel path.
        // Settle it and count it as a forced abort — the report never
        // hides an invocation and never shows a phantom orphan.
        for (id, _worker) in state.ownership.snapshot() {
            state.ownership.settle(id);
            drain_aborted += 1;
        }
        // Phase 3: advance the coordinator drain; if its
        // logical deadline has been reached, any invocation
        // still pending (stuck handler whose connection abort
        // did not settle it) is force-settled and counted.
        // The coordinator deadline starts when the drain task
        // observes the signal, so it can trail the host budget
        // by scheduling skew — the snapshot reports the phase
        // honestly either way. Physical units stay charged
        // until their worker ack.
        let coordinator_drain = state.health.poll_drain();
        let integrity_latch = state.health.integrity_latch();

        // M28-009-C: quiescence includes the outbound pool. Drain the
        // shared fetch pool within the shutdown budget (ADR-0031
        // 5s budget, q_capabilities::SHUTDOWN_BUDGET_MS); an app that
        // never fetched drains as an immediate no-op.
        let fetch_pool = fetch_stack::shared_pool();
        let fetch_pool_drained = fetch_pool
            .drain_shutdown(std::time::Duration::from_millis(5_000))
            .await
            .is_ok();

        // deterministic engine teardown after connections drain
        {
            let mut combined_stats = q_engine::EngineStats::default();
            for eng in &state.engines {
                let mut e = eng.lock().unwrap();
                e.shutdown();
                // #1423 review hardening: stats are snapshotted AFTER
                // shutdown — WorkerShared counters are plain atomics
                // (readable without the worker thread), and the join in
                // shutdown() gives the happens-before edge, so the report
                // includes the shutdown-induced updates (cancellations,
                // task aborts, defers dropped at shutdown) that a
                // pre-shutdown snapshot would miss.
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
            let done = serde_json::json!({
                "level": "info",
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
                    // Packet 2 Phase 3 coordinator accounting:
                    // logical settlement vs physical charge are
                    // separate facts (spec B3).
                    "coordinatorPhase": coordinator_drain.phase.as_str(),
                    "logicalPending": coordinator_drain.logical_pending,
                    "physicalLive": coordinator_drain.physical_live,
                    "coordinatorCompleted": coordinator_drain.completed,
                    "coordinatorAborted": coordinator_drain.aborted,
                    "stuckGenerations": coordinator_drain.stuck_generations,
                },
                "sharedIntegrity": integrity_latch.as_ref().map(|latch| serde_json::json!({
                    "causes": latch.causes.iter().map(|c| c.as_str()).collect::<Vec<_>>(),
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
            });
            println!("{done}");
        }
        0
    })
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
