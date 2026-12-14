/**
 * Warm-load measurement core (Packet 4 harness contract).
 *
 * Accounting invariants:
 * - Every started request ends in exactly one terminal category:
 *   success | httpError | transportError | validationError | timeout | cancelled.
 * - At any snapshot: started = terminalTotal + outstanding.
 * - goodput counts only validated successes (expected status, body fully read
 *   and accepted by the validator), never failed attempts.
 * - Latency percentiles describe full-body latency of successes;
 *   time-to-headers is reported separately and is not labelled TTFB.
 * - Each request has a per-request deadline. The AbortController timer is
 *   only the cancellation mechanism; accounting uses the absolute deadline
 *   timestamp, so a body completing after the deadline/window end is
 *   timeout/cancelled even if the timer callback has not run yet.
 *   Requests in flight at window end are `cancelled` (distinct from
 *   `timeout`); a settlement guard at window end bounds shutdown even if
 *   fetch ignores abort (late completion is ignored, never double-counted;
 *   the worker stays occupied until then, so physical concurrency is not
 *   exceeded). No hard real-time guarantee if the event loop is blocked.
 * - Full-body latency ends when the body is fully read, before validation;
 *   validator time/exceptions never change latency or transport category.
 * - completionRps counts every terminal settlement (incl. cancelled), so
 *   it equals attemptRps once outstanding reaches zero; goodput is primary.
 * - Warm-up runs before the window and is counted separately; each warm-up
 *   request has the same absolute deadline, and one that ignores abort
 *   past a bounded grace fails the whole measurement fast (never run the
 *   window alongside a still-active warm-up).
 */

import { summarizeWarmLatencies } from "./warm-stats";

export const WARM_METHODOLOGY_VERSION = "warm-v6-goodput-accounting";

export type TerminalCategory =
  | "success"
  | "httpError"
  | "transportError"
  | "validationError"
  | "timeout"
  | "cancelled";

export interface WarmMeasureConfig {
  url: string;
  concurrency: number;
  durationMs: number;
  /** Per-request deadline; abort fires at start + requestTimeoutMs. */
  requestTimeoutMs: number;
  /** Sequential warm-up requests before the window (excluded from rates). */
  warmupRequests: number;
  /** Accept/reject a fully-read expected-status body. Default: accept any body. */
  validateBody?: (body: Uint8Array) => boolean;
  /** Expected HTTP status for goodput. Default 200. */
  expectedStatus?: number;
  fetchFn?: (url: string, init: { signal: AbortSignal }) => Promise<Response>;
  now?: () => number;
  /** Test seam for timer behaviour; defaults to global timers. */
  timers?: {
    setTimeout: (fn: () => void, ms: number) => unknown;
    clearTimeout: (handle: unknown) => void;
  };
}

export interface WarmMeasureResult {
  methodologyVersion: string;
  scheduled: number;
  started: number;
  outstanding: number;
  terminal: Record<TerminalCategory, number>;
  terminalTotal: number;
  /** Validated successes per measurement-window second. */
  goodputRps: number;
  attemptRps: number;
  completionRps: number;
  /** Back-compat alias: rps is goodput, not attempts. */
  rps: number;
  errors: number;
  totalRequests: number;
  successfulRequests: number;
  /** Full-body latency of successes (microseconds). */
  meanUs: number | null;
  latencySumUs: number;
  p50Us: number | null;
  p95Us: number | null;
  p99Us: number | null;
  /** Time from request start until response headers (successes). */
  headersMeanUs: number | null;
  headersP50Us: number | null;
  headersP95Us: number | null;
  headersP99Us: number | null;
  warmup: { scheduled: number; started: number; success: number; errors: number };
  windowMs: number;
  elapsedMs: number;
}

const MAX_TIMER_MS = 2_147_483_647;
const WARMUP_SETTLE_GRACE_MS = 250;

/**
 * Fire `fn` no earlier than the absolute `target` timestamp. A timer that
 * wakes early (millisecond rounding) is rescheduled for the remaining
 * time; the timestamp, never the timer, decides expiry. Returns cancel.
 */
function scheduleAt(
  cfg: WarmMeasureConfig,
  now: () => number,
  target: number,
  fn: () => void,
): () => void {
  const setT = cfg.timers?.setTimeout ?? ((f: () => void, ms: number) => setTimeout(f, ms));
  const clearT = cfg.timers?.clearTimeout ?? ((h: unknown) => clearTimeout(h as ReturnType<typeof setTimeout>));
  let handle: unknown;
  let cancelled = false;
  const tick = () => {
    if (cancelled) return;
    const remaining = target - now();
    if (remaining <= 0) { fn(); return; }
    handle = setT(tick, Math.min(remaining, MAX_TIMER_MS));
  };
  handle = setT(tick, Math.min(Math.max(0, target - now()), MAX_TIMER_MS));
  return () => { cancelled = true; clearT(handle); };
}

type Outcome = { category: TerminalCategory; headersUs: number | null; fullBodyUs: number | null };

async function runOne(
  cfg: WarmMeasureConfig,
  windowEnd: number,
  now: () => number,
): Promise<Outcome> {
  const fetchFn = cfg.fetchFn ?? ((url: string, init: { signal: AbortSignal }) => fetch(url, init));
  const start = now();
  const controller = new AbortController();
  const timeoutAt = start + cfg.requestTimeoutMs;
  const abortAt = Math.min(timeoutAt, windowEnd);
  const deadlineCategory: TerminalCategory = timeoutAt <= windowEnd ? "timeout" : "cancelled";
  const expired = (at: number) => at >= abortAt;
  let headersUs: number | null = null;

  const operation = (async (): Promise<Outcome> => {
    try {
      const res = await fetchFn(cfg.url, { signal: controller.signal });
      headersUs = (now() - start) * 1000;
      if (expired(now())) {
        try { await res.body?.cancel(); } catch { /* best effort */ }
        return { category: deadlineCategory, headersUs, fullBodyUs: null };
      }
      const body = new Uint8Array(await res.arrayBuffer());
      const bodyEnd = now();
      if (expired(bodyEnd)) return { category: deadlineCategory, headersUs, fullBodyUs: null };
      if (res.status !== (cfg.expectedStatus ?? 200)) return { category: "httpError", headersUs, fullBodyUs: null };
      if (cfg.validateBody) {
        let valid: boolean;
        try {
          valid = cfg.validateBody(body);
        } catch {
          return { category: "validationError", headersUs, fullBodyUs: null };
        }
        if (!valid) return { category: "validationError", headersUs, fullBodyUs: null };
      }
      return { category: "success", headersUs, fullBodyUs: (bodyEnd - start) * 1000 };
    } catch {
      if (expired(now())) return { category: deadlineCategory, headersUs, fullBodyUs: null };
      return { category: "transportError", headersUs, fullBodyUs: null };
    }
  })();
  // Late settlement after the guard must not surface as unhandled rejection.
  operation.catch(() => {});

  const cancelAbort = scheduleAt(cfg, now, abortAt, () => controller.abort());
  // Settlement guard at window end: bounds shutdown if fetch ignores
  // abort. Worker remains occupied until then (concurrency preserved).
  // The guard aborts directly before resolving: if it wins the race
  // against a lagging abort timer, the finally-block must not cancel
  // the only abort and leave the request physically active.
  let cancelGuard: () => void = () => {};
  try {
    return await Promise.race([
      operation,
      new Promise<Outcome>((resolve) => {
        cancelGuard = scheduleAt(cfg, now, windowEnd, () => {
          controller.abort();
          resolve({ category: deadlineCategory, headersUs, fullBodyUs: null });
        });
      }),
    ]);
  } finally {
    cancelAbort();
    cancelGuard();
  }
}

function validateConfig(cfg: WarmMeasureConfig): void {
  const posInt = (v: number) => Number.isSafeInteger(v) && v > 0;
  const posFinite = (v: number) => Number.isFinite(v) && v > 0;
  if (!posInt(cfg.concurrency)) throw new Error("concurrency must be a positive integer");
  if (!posFinite(cfg.durationMs) || cfg.durationMs <= 2) {
    throw new Error("durationMs must be finite and greater than 2");
  }
  if (!posInt(cfg.requestTimeoutMs)) throw new Error("requestTimeoutMs must be a positive integer");
  if (cfg.expectedStatus !== undefined
      && !(Number.isSafeInteger(cfg.expectedStatus) && cfg.expectedStatus >= 100 && cfg.expectedStatus <= 599)) {
    throw new Error("expectedStatus must be an integer HTTP status");
  }
  if (!(Number.isSafeInteger(cfg.warmupRequests) && cfg.warmupRequests >= 0)) {
    throw new Error("warmupRequests must be a non-negative integer");
  }
}

export async function measureWarmLoad(cfg: WarmMeasureConfig): Promise<WarmMeasureResult> {
  validateConfig(cfg);
  const now = cfg.now ?? (() => performance.now());
  const fetchFn = cfg.fetchFn ?? ((url: string, init: { signal: AbortSignal }) => fetch(url, init));

  // Warm-up: sequential, bodies fully read, counted separately. Each
  // request is bounded by its absolute deadline; one ignoring abort past
  // the settle grace fails the whole measurement fast.
  const warmup = { scheduled: cfg.warmupRequests, started: 0, success: 0, errors: 0 };
  for (let i = 0; i < cfg.warmupRequests; i++) {
    warmup.started++;
    const wStart = now();
    const wDeadline = wStart + cfg.requestTimeoutMs;
    const controller = new AbortController();
    const cancelAbort = scheduleAt(cfg, now, wDeadline, () => controller.abort());
    const operation = (async (): Promise<boolean> => {
      const res = await fetchFn(cfg.url, { signal: controller.signal });
      const body = new Uint8Array(await res.arrayBuffer());
      const bodyEnd = now();
      if (bodyEnd >= wDeadline) return false;
      return res.status === (cfg.expectedStatus ?? 200) && (!cfg.validateBody || cfg.validateBody(body));
    })();
    operation.catch(() => {});
    let cancelGuard: () => void = () => {};
    try {
      const settled = await Promise.race([
        operation.then((ok) => ({ ok }), () => ({ ok: false })),
        new Promise<null>((resolve) => {
          // Abort directly before resolving, same guard-first race as
          // runOne: finally must not cancel the only abort.
          cancelGuard = scheduleAt(cfg, now, wDeadline + WARMUP_SETTLE_GRACE_MS, () => {
            controller.abort();
            resolve(null);
          });
        }),
      ]);
      if (settled === null) {
        throw new Error("warm-up request did not settle after abort; measurement aborted");
      }
      if (settled.ok) warmup.success++; else warmup.errors++;
    } finally {
      cancelAbort();
      cancelGuard();
    }
  }

  const terminal: Record<TerminalCategory, number> = {
    success: 0, httpError: 0, transportError: 0, validationError: 0, timeout: 0, cancelled: 0,
  };
  const fullBodyUs: number[] = [];
  const headersUs: number[] = [];
  let scheduled = 0;
  let started = 0;

  const t0 = now();
  const windowEnd = t0 + cfg.durationMs;
  const workers = Array.from({ length: cfg.concurrency }, async () => {
    // Do not schedule inside the final 2 ms: abort timers can fire ~1 ms
    // early, which would otherwise spawn a spurious boundary request.
    while (windowEnd - now() > 2) {
      scheduled++;
      started++;
      const outcome = await runOne(cfg, windowEnd, now);
      terminal[outcome.category]++;
      if (outcome.category === "success" && outcome.fullBodyUs !== null) {
        fullBodyUs.push(outcome.fullBodyUs);
        if (outcome.headersUs !== null) headersUs.push(outcome.headersUs);
      }
    }
  });
  await Promise.all(workers);
  const elapsedMs = now() - t0;

  const terminalTotal = Object.values(terminal).reduce((a, b) => a + b, 0);
  const outstanding = started - terminalTotal;
  if (outstanding !== 0) {
    throw new Error(`warm accounting broken: started=${started} terminal=${terminalTotal}`);
  }
  const windowSec = cfg.durationMs / 1000;
  const full = summarizeWarmLatencies(fullBodyUs);
  const headers = summarizeWarmLatencies(headersUs);
  const errors = terminalTotal - terminal.success;

  return {
    methodologyVersion: WARM_METHODOLOGY_VERSION,
    scheduled,
    started,
    outstanding,
    terminal,
    terminalTotal,
    goodputRps: Math.round(terminal.success / windowSec),
    attemptRps: Math.round(started / windowSec),
    completionRps: Math.round(terminalTotal / windowSec),
    rps: Math.round(terminal.success / windowSec),
    errors,
    totalRequests: started,
    successfulRequests: terminal.success,
    meanUs: full.meanUs,
    latencySumUs: full.latencySumUs,
    p50Us: full.p50Us,
    p95Us: full.p95Us,
    p99Us: full.p99Us,
    headersMeanUs: headers.meanUs,
    headersP50Us: headers.p50Us,
    headersP95Us: headers.p95Us,
    headersP99Us: headers.p99Us,
    warmup,
    windowMs: cfg.durationMs,
    elapsedMs: Math.round(elapsedMs * 10) / 10,
  };
}
