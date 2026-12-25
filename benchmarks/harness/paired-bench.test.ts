/**
 * Paired-bench harness characterization — scripted samples, no server,
 * no clock. Pins the schedule/warmup/raw-order/percentile contract that
 * bench consumers (examples/cloudflare-worker/bench.ts) rely on, so a
 * measured run's methodology is reproducible from its output alone.
 */
import { describe, expect, test } from "bun:test";
import { pairedBenchSchedule, runPairedBench } from "./paired-bench";

describe("paired bench schedule", () => {
  test("alternates AB/BA deterministically", () => {
    expect(pairedBenchSchedule(["generated", "hono"], 4)).toEqual([
      { round: 0, order: ["generated", "hono"] },
      { round: 1, order: ["hono", "generated"] },
      { round: 2, order: ["generated", "hono"] },
      { round: 3, order: ["hono", "generated"] },
    ]);
  });

  test("single arm keeps its order every round", () => {
    expect(pairedBenchSchedule(["only"], 2)).toEqual([
      { round: 0, order: ["only"] },
      { round: 1, order: ["only"] },
    ]);
  });

  test("rejects invalid labels and round counts", () => {
    expect(() => pairedBenchSchedule(["a", "a"], 1)).toThrow("distinct");
    expect(() => pairedBenchSchedule([""], 1)).toThrow("non-empty");
    expect(() => pairedBenchSchedule(["a"], 0)).toThrow("rounds");
    expect(() => pairedBenchSchedule(["a"], 1.5)).toThrow("rounds");
  });
});

describe("runPairedBench", () => {
  test("warmup is interleaved and excluded; samples follow the schedule", async () => {
    const calls: string[] = [];
    const scripted: Record<string, number[]> = {
      a: [999, 10, 30, 20, 40], // first value is warmup, never sampled
      b: [888, 5, 15, 25, 35],
    };
    const result = await runPairedBench({
      labels: ["a", "b"],
      warmupPerArm: 1,
      rounds: 2,
      perRound: 2,
      measure: async (label, ctx) => {
        calls.push(`${ctx.phase}:${label}:${ctx.round}:${ctx.index}`);
        return scripted[label]!.shift()!;
      },
    });

    expect(calls).toEqual([
      "warmup:a:null:0",
      "warmup:b:null:0",
      "sample:a:0:0",
      "sample:a:0:1",
      "sample:b:0:0",
      "sample:b:0:1",
      "sample:b:1:0",
      "sample:b:1:1",
      "sample:a:1:0",
      "sample:a:1:1",
    ]);
    // Raw samples stay in execution order (summary sorting must not
    // rewrite them), and warmup values appear nowhere.
    expect(result.samplesUs).toEqual({ a: [10, 30, 20, 40], b: [5, 15, 25, 35] });
    // Percentiles are the shared warm-stats definition:
    // sorted a = [10,20,30,40], p50 rank round(0.5*3)=2 -> 30.
    expect(result.summary.a).toMatchObject({
      meanUs: 25,
      successfulRequests: 4,
      p50Us: 30,
      p95Us: 40,
      p99Us: 40,
    });
    expect(result.summary.b).toMatchObject({ meanUs: 20, p50Us: 25 });
    expect(result.methodology).toEqual({
      labels: ["a", "b"],
      warmupPerArm: 1,
      rounds: 2,
      perRound: 2,
      order: "alternating-ab-ba",
      percentileDefinition: "warm-stats summarizeWarmLatencies",
      claimScope:
        "shared-machine measured samples only; no perf claim beyond this run",
    });
  });

  test("single-arm run reports single-arm methodology", async () => {
    let n = 0;
    const result = await runPairedBench({
      labels: ["generated"],
      warmupPerArm: 0,
      rounds: 3,
      perRound: 1,
      measure: async () => ++n,
    });
    expect(result.samplesUs).toEqual({ generated: [1, 2, 3] });
    expect(result.methodology.order).toBe("single-arm");
    expect(result.summary.generated?.p50Us).toBe(2);
  });

  test("rejects invalid counts before measuring anything", async () => {
    let measured = 0;
    const measure = async () => {
      measured++;
      return 1;
    };
    await expect(
      runPairedBench({ labels: ["a"], warmupPerArm: -1, rounds: 1, perRound: 1, measure }),
    ).rejects.toThrow("warmupPerArm");
    await expect(
      runPairedBench({ labels: ["a"], warmupPerArm: 0, rounds: 1, perRound: 0, measure }),
    ).rejects.toThrow("perRound");
    expect(measured).toBe(0);
  });

  test("rejects non-finite or negative latencies, warmup included", async () => {
    await expect(
      runPairedBench({
        labels: ["a"],
        warmupPerArm: 1,
        rounds: 1,
        perRound: 1,
        measure: async () => NaN,
      }),
    ).rejects.toThrow("non-finite or negative");
    await expect(
      runPairedBench({
        labels: ["a"],
        warmupPerArm: 0,
        rounds: 1,
        perRound: 1,
        measure: async () => -1,
      }),
    ).rejects.toThrow("non-finite or negative");
  });
});
