/**
 * Reproducible paired-benchmark core: deterministic alternating schedule,
 * warmup excluded from samples, raw samples kept in execution order, and
 * percentiles from the one shared definition in warm-stats.ts (the CF
 * spike bench previously carried its own floor(q*n) stats, so its p50
 * was not comparable with the warm harness).
 *
 * The caller owns timing: `measure` performs one unit of work for an arm
 * and returns its latency in microseconds. This module never times,
 * spawns, or fetches anything itself, which keeps the schedule and the
 * statistics unit-testable with scripted samples and no server.
 *
 * Results are shared-machine measurements only: they support no perf
 * claim beyond the run that produced them (quiet-host capture is the
 * benchmark manifest's job, not this harness's).
 */
import { summarizeWarmLatencies } from "./warm-stats";

export type PairedBenchLabels = readonly [string] | readonly [string, string];

export interface PairedBenchRound {
  round: number;
  /** Arm order for this round; reverses every round (AB, BA, AB, ...). */
  order: string[];
}

export interface PairedBenchMeasureContext {
  phase: "warmup" | "sample";
  /** Round index for samples; null during warmup. */
  round: number | null;
  /** Index within the phase/arm block being measured. */
  index: number;
}

export interface PairedBenchResult {
  schedule: PairedBenchRound[];
  /** Raw latencies (µs) per arm, in execution order (never sorted). */
  samplesUs: Record<string, number[]>;
  summary: Record<string, ReturnType<typeof summarizeWarmLatencies>>;
  methodology: {
    labels: string[];
    warmupPerArm: number;
    rounds: number;
    perRound: number;
    order: "alternating-ab-ba" | "single-arm";
    percentileDefinition: "warm-stats summarizeWarmLatencies";
    claimScope: "shared-machine measured samples only; no perf claim beyond this run";
  };
}

function validateLabels(labels: PairedBenchLabels): string[] {
  if (labels.length < 1 || labels.length > 2) {
    throw new Error("paired bench needs one or two arm labels");
  }
  for (const label of labels) {
    if (typeof label !== "string" || label.length === 0) {
      throw new Error("paired bench arm labels must be non-empty strings");
    }
  }
  if (new Set(labels).size !== labels.length) {
    throw new Error("paired bench arm labels must be distinct");
  }
  return [...labels];
}

function validateCount(name: string, value: number, min: number): void {
  if (!Number.isSafeInteger(value) || value < min) {
    throw new Error(`paired bench ${name} must be a safe integer >= ${min}`);
  }
}

/** Deterministic arm order per round: AB on even rounds, BA on odd. */
export function pairedBenchSchedule(
  labels: PairedBenchLabels,
  rounds: number,
): PairedBenchRound[] {
  const arms = validateLabels(labels);
  validateCount("rounds", rounds, 1);
  return Array.from({ length: rounds }, (_, round) => ({
    round,
    order: round % 2 === 0 ? [...arms] : [...arms].reverse(),
  }));
}

export async function runPairedBench(options: {
  labels: PairedBenchLabels;
  warmupPerArm: number;
  rounds: number;
  perRound: number;
  measure: (label: string, context: PairedBenchMeasureContext) => Promise<number>;
}): Promise<PairedBenchResult> {
  const arms = validateLabels(options.labels);
  validateCount("warmupPerArm", options.warmupPerArm, 0);
  validateCount("perRound", options.perRound, 1);
  const schedule = pairedBenchSchedule(options.labels, options.rounds);

  const checked = async (
    label: string,
    context: PairedBenchMeasureContext,
  ): Promise<number> => {
    const us = await options.measure(label, context);
    if (!Number.isFinite(us) || us < 0) {
      throw new Error(
        `paired bench measure(${label}) returned a non-finite or negative latency`,
      );
    }
    return us;
  };

  // Warmup interleaves arms (a, b, a, b, ...) so neither arm warms up
  // entirely before the other; warmup latencies are never sampled.
  for (let index = 0; index < options.warmupPerArm; index++) {
    for (const label of arms) {
      await checked(label, { phase: "warmup", round: null, index });
    }
  }

  const samplesUs: Record<string, number[]> = {};
  for (const label of arms) samplesUs[label] = [];
  for (const { round, order } of schedule) {
    for (const label of order) {
      for (let index = 0; index < options.perRound; index++) {
        samplesUs[label]!.push(
          await checked(label, { phase: "sample", round, index }),
        );
      }
    }
  }

  const summary: PairedBenchResult["summary"] = {};
  for (const label of arms) {
    // Copy: summarizeWarmLatencies sorts in place, and raw samples must
    // stay in execution order for drift inspection.
    summary[label] = summarizeWarmLatencies([...samplesUs[label]!]);
  }

  return {
    schedule,
    samplesUs,
    summary,
    methodology: {
      labels: arms,
      warmupPerArm: options.warmupPerArm,
      rounds: options.rounds,
      perRound: options.perRound,
      order: arms.length === 2 ? "alternating-ab-ba" : "single-arm",
      percentileDefinition: "warm-stats summarizeWarmLatencies",
      claimScope:
        "shared-machine measured samples only; no perf claim beyond this run",
    },
  };
}
