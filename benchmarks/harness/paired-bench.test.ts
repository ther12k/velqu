/**
 * Paired-bench harness characterization — scripted samples, no server,
 * no clock. Pins the schedule/warmup/raw-order/percentile contract that
 * bench consumers (examples/cloudflare-worker/bench.ts) rely on, so a
 * measured run's methodology is reproducible from its output alone.
 */
import { describe, expect, test } from "bun:test";
import {
  assertBenchHttpOutcome,
  pairedBenchSchedule,
  runBenchPreflight,
  runPairedBench,
} from "./paired-bench";
import { summarizeWarmLatencies } from "./warm-stats";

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

  test("raw samples are exact doubles the summary recomputes from", async () => {
    const exact = [10.123456789, 20.987654321, 30.555555555];
    const result = await runPairedBench({
      labels: ["a"],
      warmupPerArm: 0,
      rounds: 1,
      perRound: 3,
      measure: async (_label, ctx) => exact[ctx.index]!,
    });
    expect(result.samplesUs.a).toEqual(exact);
    expect(summarizeWarmLatencies([...result.samplesUs.a!])).toEqual(result.summary.a!);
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

describe("fail-closed HTTP outcome gate (Dot R1 P2)", () => {
  const ok = { status: 200, body: '{"greeting":"hi rizky","age":30}' };
  const invalid = {
    status: 422,
    body: '{"error":"validation_failed","detail":"$.name: minLength 1"}',
  };

  test("preflight passes exact expected valid and invalid outcomes", async () => {
    const outcomes = await runBenchPreflight([
      { label: "generated valid payload", expected: ok, run: async () => ok },
      { label: "generated invalid payload", expected: invalid, run: async () => invalid },
    ]);
    expect(outcomes).toEqual([ok, invalid]);
  });

  test("preflight rejects a fast 422 on the valid payload before sampling", async () => {
    await expect(
      runBenchPreflight([
        { label: "generated valid payload", expected: ok, run: async () => invalid },
      ]),
    ).rejects.toThrow("outcome mismatch for generated valid payload: expected 200");
  });

  test("preflight rejects both arms wrong the same way (500), first check wins", async () => {
    let ran = 0;
    const boom = async () => {
      ran++;
      return { status: 500, body: '{"error":"internal"}' };
    };
    await expect(
      runBenchPreflight([
        { label: "generated valid payload", expected: ok, run: boom },
        { label: "hono valid payload", expected: ok, run: boom },
      ]),
    ).rejects.toThrow("got 500");
    expect(ran).toBe(1);
  });

  test("preflight rejects right status with the wrong body", async () => {
    await expect(
      runBenchPreflight([
        {
          label: "hono valid payload",
          expected: ok,
          run: async () => ({ status: 200, body: '{"greeting":"hi nobody","age":30}' }),
        },
      ]),
    ).rejects.toThrow("outcome mismatch for hono valid payload");
  });

  test("a measured 500 invalidates the run instead of counting as success", async () => {
    const outcomes = [ok, { status: 500, body: '{"error":"internal"}' }];
    await expect(
      runPairedBench({
        labels: ["generated"],
        warmupPerArm: 0,
        rounds: 1,
        perRound: 2,
        measure: async (label, ctx) => {
          assertBenchHttpOutcome(label, outcomes[ctx.index]!, ok);
          return 5; // fast, but the second sample never reaches counting
        },
      }),
    ).rejects.toThrow("outcome mismatch for generated: expected 200");
  });

  test("a warmup 422 fails before any sample is measured", async () => {
    let measured = 0;
    await expect(
      runPairedBench({
        labels: ["generated"],
        warmupPerArm: 1,
        rounds: 1,
        perRound: 1,
        measure: async (label) => {
          measured++;
          assertBenchHttpOutcome(label, invalid, ok);
          return 5;
        },
      }),
    ).rejects.toThrow("got 422");
    expect(measured).toBe(1);
  });
});
