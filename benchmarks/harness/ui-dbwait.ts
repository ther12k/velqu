/**
 * Packet 4 remaining path contracts: UI e2e and TS DB-wait.
 *
 * UI e2e is a separate protocol from warm HTTP measurement: cold and warm
 * browser runs are never pooled, the timer definition (navigation start ->
 * settle) and the settle definition (network idle + DOM stable for a fixed
 * quiet window) are part of the methodology identity, and every started
 * navigation ends in exactly one terminal category.
 *
 * DB-wait: the handler waits on a database, so state is part of the
 * measurement. Seed data is generated deterministically from a recorded
 * seed, reset restores the exact seeded state (verified by digest), and
 * each repetition starts from that digest or the run is invalid — never
 * silently measured against drifted state.
 */

import { canonicalJson, sha256Hex } from "./evidence";

export const UI_E2E_METHODOLOGY_VERSION = "ui-e2e-v1-nav-to-settle";
export const DB_WAIT_METHODOLOGY_VERSION = "db-wait-v1-seeded-reset";

// ---------------------------------------------------------------- UI e2e

export type UiTerminalCategory = "success" | "httpError" | "transportError" | "settleTimeout" | "cancelled";

export interface UiE2eConfig {
  /** Cold = fresh browser profile/context per run; warm = reused context. */
  mode: "cold" | "warm";
  /** DOM/network quiet window that defines settle. Part of methodology. */
  settleQuietMs: number;
  /** Per-navigation deadline from navigation start. */
  navigationTimeoutMs: number;
  repetitions: number;
}

export interface UiNavigationSample {
  /**
   * Browser-profile mode this navigation actually ran under. Bound into
   * every sample so a mixed cold/warm group can never be summarized as
   * one mode — pooling is rejected, not just discouraged.
   */
  mode: "cold" | "warm";
  category: UiTerminalCategory;
  /** navigation start -> settle, only meaningful for success. */
  navToSettleMs: number | null;
  /** navigation start -> first contentful paint, when observed. */
  navToFcpMs: number | null;
}

export interface UiE2eSummary {
  methodologyVersion: string;
  mode: "cold" | "warm";
  settleQuietMs: number;
  started: number;
  terminal: Record<UiTerminalCategory, number>;
  terminalTotal: number;
  /** Median nav-to-settle over successes only; null when none succeeded. */
  medianNavToSettleMs: number | null;
}

export function validateUiE2eConfig(cfg: UiE2eConfig): void {
  if (cfg.mode !== "cold" && cfg.mode !== "warm") throw new Error("ui-e2e: mode must be cold|warm");
  for (const [name, v] of [
    ["settleQuietMs", cfg.settleQuietMs],
    ["navigationTimeoutMs", cfg.navigationTimeoutMs],
  ] as const) {
    if (!Number.isFinite(v) || v <= 0) throw new Error(`ui-e2e: ${name} must be positive finite`);
  }
  if (cfg.settleQuietMs >= cfg.navigationTimeoutMs)
    throw new Error("ui-e2e: settleQuietMs must be below navigationTimeoutMs");
  if (!Number.isSafeInteger(cfg.repetitions) || cfg.repetitions < 1)
    throw new Error("ui-e2e: repetitions must be a positive integer");
}

export function summarizeUiE2e(cfg: UiE2eConfig, samples: readonly UiNavigationSample[]): UiE2eSummary {
  validateUiE2eConfig(cfg);
  if (samples.length !== cfg.repetitions)
    throw new Error(`ui-e2e: expected ${cfg.repetitions} samples, got ${samples.length} (started must equal repetitions)`);
  const terminal: Record<UiTerminalCategory, number> = {
    success: 0,
    httpError: 0,
    transportError: 0,
    settleTimeout: 0,
    cancelled: 0,
  };
  const settles: number[] = [];
  for (const s of samples) {
    if (s.mode !== cfg.mode)
      throw new Error(
        `ui-e2e: sample mode ${String(s.mode)} does not match run mode ${cfg.mode} (cold/warm are never pooled)`,
      );
    if (!(s.category in terminal)) throw new Error(`ui-e2e: unknown terminal category ${String(s.category)}`);
    terminal[s.category] += 1;
    if (s.category === "success") {
      if (s.navToSettleMs == null || !Number.isFinite(s.navToSettleMs) || s.navToSettleMs < 0)
        throw new Error("ui-e2e: success sample must carry navToSettleMs");
      // Settle is defined as quiet for settleQuietMs, so nav->settle
      // shorter than the quiet window is impossible evidence.
      if (s.navToSettleMs < cfg.settleQuietMs)
        throw new Error("ui-e2e: success settle is faster than the settle quiet window (impossible)");
      if (s.navToSettleMs > cfg.navigationTimeoutMs)
        throw new Error("ui-e2e: success settle exceeds navigation deadline (must be settleTimeout)");
      if (s.navToFcpMs != null && s.navToFcpMs > s.navToSettleMs)
        throw new Error("ui-e2e: navToFcpMs after settle is impossible");
      settles.push(s.navToSettleMs);
    } else if (s.navToSettleMs != null) {
      throw new Error("ui-e2e: non-success sample must not carry navToSettleMs");
    }
    if (s.navToFcpMs != null && (!Number.isFinite(s.navToFcpMs) || s.navToFcpMs < 0))
      throw new Error("ui-e2e: navToFcpMs invalid");
  }
  settles.sort((a, b) => a - b);
  const median = settles.length
    ? settles.length % 2
      ? settles[(settles.length - 1) / 2]
      : (settles[settles.length / 2 - 1] + settles[settles.length / 2]) / 2
    : null;
  return {
    methodologyVersion: UI_E2E_METHODOLOGY_VERSION,
    mode: cfg.mode,
    settleQuietMs: cfg.settleQuietMs,
    started: samples.length,
    terminal,
    terminalTotal: samples.length,
    medianNavToSettleMs: median,
  };
}

// ---------------------------------------------------------------- DB-wait

export interface DbSeedRow {
  id: string;
  payload: string;
}

/** Deterministic seed rows from a recorded numeric seed (LCG, no Date/Math.random). */
export function generateSeedRows(seed: number, count: number): DbSeedRow[] {
  if (!Number.isSafeInteger(seed)) throw new Error("db-wait: seed must be an integer");
  if (!Number.isSafeInteger(count) || count < 1) throw new Error("db-wait: count must be a positive integer");
  let state = seed >>> 0;
  const next = () => {
    state = (state * 1664525 + 1013904223) >>> 0;
    return state;
  };
  return Array.from({ length: count }, (_, i) => ({
    id: `row_${i + 1}`,
    payload: next().toString(16).padStart(8, "0"),
  }));
}

export function seedDigest(rows: readonly DbSeedRow[]): string {
  const sorted = [...rows].sort((a, b) => (a.id < b.id ? -1 : a.id > b.id ? 1 : 0));
  return sha256Hex(canonicalJson(sorted));
}

/**
 * Reference in-memory DB-wait store implementing the seed/reset contract.
 * A real DB adapter must provide the same guarantees: reset restores the
 * exact seeded digest, and `assertSeeded` fails closed on drifted state.
 * `SqliteSeededStore` (dbwait-sqlite.ts) is that adapter over a real
 * SQLite file; its digest must match this reference for the same seed.
 */
export class SeededStore {
  private rows = new Map<string, string>();
  readonly expectedDigest: string;

  constructor(
    readonly seed: number,
    readonly count: number,
  ) {
    this.expectedDigest = seedDigest(generateSeedRows(seed, count));
    this.reset();
  }

  reset(): void {
    this.rows = new Map(generateSeedRows(this.seed, this.count).map((r) => [r.id, r.payload]));
    this.assertSeeded();
  }

  digest(): string {
    const rows = [...this.rows.entries()]
      .sort(([a], [b]) => (a < b ? -1 : 1))
      .map(([id, payload]) => ({ id, payload }));
    return seedDigest(rows);
  }

  assertSeeded(): void {
    if (this.digest() !== this.expectedDigest)
      throw new Error("db-wait: state drifted from seeded digest; reset required before measuring");
  }

  get(id: string): string | undefined {
    return this.rows.get(id);
  }

  put(id: string, payload: string): void {
    this.rows.set(id, payload);
  }
}
