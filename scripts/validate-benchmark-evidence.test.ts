import { describe, expect, test } from "bun:test";
import { copyFileSync, mkdirSync, mkdtempSync, readFileSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { summarizeWarmLatencies } from "../benchmarks/harness/warm-stats";

const candidates = ["velqu", "raw-rust", "raw-bun", "elysia2", "lugas"];
const routes = { C0: "/health/live", C1: "/js-text", C2: "/js-json", C3: "/hello/Rafi" };
const v3 = "velqu-warm-load-v3-randomized-repetitions";
const v4 = "velqu-warm-load-v4-randomized-repetitions";
const v5 = "velqu-warm-load-v5-latency-mean";
const repo = join(import.meta.dir, "..");

function fullCapture(concurrencyLevels = [1, 10, 50], repetitions = 5) {
  const runId = "warm-full-test";
  const results = Array.from({ length: repetitions }, (_, index) => index + 1).flatMap((repetition) =>
    candidates.flatMap((candidate) => Object.entries(routes).flatMap(([routeId, path]) =>
      concurrencyLevels.map((concurrency) => ({
        runId, candidate, routeId, path, concurrency, repetition,
        durationSec: 10, totalRequests: 1000, rps: 100, p50Us: 10, p95Us: 15, p99Us: 20, errors: 0,
      })),
    )),
  ).map((row, executionOrder) => ({ ...row, executionOrder }));
  return {
    format: v4, runId, repetitions, durationSec: 10, randomizedCandidateOrder: true,
    candidateIds: [...candidates], routeIds: Object.keys(routes), concurrencyLevels,
    raw: `benchmarks/raw/warm/${runId}.jsonl`, results,
  };
}

function fullCaptureWithMeans() {
  const summary = fullCapture();
  return {
    ...summary,
    format: v5,
    results: summary.results.map((row) => ({
      ...row, successfulRequests: 1000, latencySumUs: 12500, meanUs: 12.5,
    })),
  };
}

function jsonl(path: string) {
  return readFileSync(path, "utf8").trim().split("\n").map((line) => JSON.parse(line));
}

function validationErrors(
  summary: Record<string, unknown> & { raw: string }, rows: unknown[], manifest?: Record<string, unknown>,
) {
  const dir = mkdtempSync(join(tmpdir(), "velqu-warm-validation-"));
  try {
    mkdirSync(join(dir, "scripts"));
    const script = join(dir, "scripts", "validate-benchmark-evidence.py");
    copyFileSync(join(import.meta.dir, "validate-benchmark-evidence.py"), script);
    const rawPath = join(dir, summary.raw);
    const summaryPath = join(dir, "benchmarks/raw/warm/summary.json");
    mkdirSync(dirname(rawPath), { recursive: true });
    mkdirSync(dirname(summaryPath), { recursive: true });
    writeFileSync(rawPath, rows.map((row) => JSON.stringify(row)).join("\n") + "\n");
    writeFileSync(summaryPath, JSON.stringify(summary));
    if (manifest) {
      symlinkSync(join(repo, ".git"), join(dir, ".git"));
      writeFileSync(join(dir, "benchmarks/manifest.json"), JSON.stringify(manifest));
    }

    const proc = Bun.spawnSync(["python3", "-I", script], { cwd: dir, stderr: "pipe" });
    // Validator contract (#1429): stdout is JSON-only; human notes go to stderr.
    expect(proc.stderr.toString().split("\n").filter((l) => l && !l.startsWith("note: "))).toEqual([]);
    const { errors }: { errors: string[] } = JSON.parse(proc.stdout.toString());
    return errors;
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}

function warmErrors(summary: Record<string, unknown> & { raw: string }, rows: unknown[]) {
  // This isolated fixture intentionally omits the non-warm inputs.
  return validationErrors(summary, rows).filter((error) => error.startsWith("warm:"));
}

function manifestForWarm(summary: ReturnType<typeof fullCapture>) {
  const git = Bun.spawnSync(["git", "-C", repo, "rev-parse", "HEAD"], { stdout: "pipe", stderr: "pipe" });
  expect(git.exitCode).toBe(0);
  return {
    format: "velqu-benchmark-manifest-v3", commit: git.stdout.toString().trim(), artifacts: {},
    runs: {
      startup: { profile: "benchmarks/raw/profiles/startup-10000.json", allocation: { status: "captured" } },
      warm: {
        runId: summary.runId, raw: summary.raw, repetitions: summary.repetitions,
        rows: summary.results.length, fixture: "warmColdFixturePack",
      },
    },
  };
}

function legacySummary(summary: ReturnType<typeof fullCapture>) {
  const { candidateIds, routeIds, ...legacy } = summary;
  return { ...legacy, format: v3 };
}

describe("canonical warm evidence validation", () => {
  test("accepts a full v4 matrix using the declared concurrency levels and repetitions", () => {
    const summary = fullCapture([2, 17], 6);
    expect(warmErrors(summary, summary.results)).toEqual([]);
  });

  test("accepts a full v5 matrix with consistent successful latency aggregates", () => {
    const summary = fullCaptureWithMeans();
    expect(warmErrors(summary, summary.results)).toEqual([]);
  });

  test("binds both v4 and v5 matrices to manifest-v3 runs", () => {
    for (const summary of [fullCapture(), fullCaptureWithMeans()]) {
      const manifest = manifestForWarm(summary);
      const valid = validationErrors(summary, summary.results, manifest);
      expect(valid.join("\n")).not.toContain("manifest: validation failed");
      expect(valid).not.toContain("manifest: warm run does not match validated evidence");
      const damaged = { ...manifest, runs: { ...manifest.runs, warm: { ...manifest.runs.warm, rows: 0 } } };
      expect(validationErrors(summary, summary.results, damaged))
        .toContain("manifest: warm run does not match validated evidence");
    }
  });

  test("checks the raw sample hash for a v5 manifest", () => {
    const summary = fullCaptureWithMeans();
    const manifest = { ...manifestForWarm(summary), artifacts: { warmSamples: { path: summary.raw, sha256: "wrong" } } };
    expect(validationErrors(summary, summary.results, manifest)).toContain("manifest: hash mismatch for warmSamples");
  });

  test("rejects an all-error v5 cell as official evidence", () => {
    const summary = fullCaptureWithMeans();
    const results = summary.results.map((row, index) => index === 0
      ? { ...row, errors: 1000, successfulRequests: 0, latencySumUs: 0, meanUs: null,
        p50Us: null, p95Us: null, p99Us: null }
      : row);
    expect(warmErrors({ ...summary, results }, results).join("\n")).toContain("lacks a valid timed request measurement");
  });

  test("accepts varied distributions produced by the v5 statistics helper", () => {
    const summary = fullCaptureWithMeans();
    let seed = 42;
    const results = summary.results.map((row, index) => {
      const samples = Array.from({ length: index % 101 + 1 }, () => {
        seed = (Math.imul(seed, 1664525) + 1013904223) >>> 0;
        return (seed % 10001) / 1000;
      });
      return { ...row, ...summarizeWarmLatencies(samples), totalRequests: samples.length };
    });
    expect(warmErrors({ ...summary, results }, results)).toEqual([]);
  });

  test("allows the rounding error from summing a large valid distribution", () => {
    const summary = fullCaptureWithMeans();
    const samples = [...Array(499999).fill(0), ...Array(500000).fill(0.05)];
    const stats = summarizeWarmLatencies(samples);
    expect(stats.p50Us).toBe(0.1);
    expect(stats.latencySumUs).toBeLessThan(25000);
    const results = summary.results.map((row, index) => index === 0
      ? { ...row, ...stats, totalRequests: samples.length }
      : row);
    expect(warmErrors({ ...summary, results }, results)).toEqual([]);
  });

  test("accepts a sum at the percentile rounding lower bound", () => {
    const summary = fullCaptureWithMeans();
    const results = summary.results.map((row, index) => index === 0
      ? { ...row, latencySumUs: 4975, meanUs: 4.975, p50Us: 10, p95Us: 10, p99Us: 10 }
      : row);
    expect(warmErrors({ ...summary, results }, results)).toEqual([]);
  });

  test("accepts a singleton at a percentile rounding boundary", () => {
    const summary = fullCaptureWithMeans();
    const results = summary.results.map((row, index) => index === 0
      ? { ...row, totalRequests: 1, successfulRequests: 1, latencySumUs: 1.25, meanUs: 1.25,
        p50Us: 1.3, p95Us: 1.3, p99Us: 1.3 }
      : row);
    expect(warmErrors({ ...summary, results }, results)).toEqual([]);
  });

  test("allows failed requests when the successful count and latency mean are consistent", () => {
    const summary = fullCaptureWithMeans();
    const results = summary.results.map((row, index) => index === 0
      ? { ...row, errors: 3, successfulRequests: 997, latencySumUs: 12462.5 }
      : row);
    expect(warmErrors({ ...summary, results }, results)).toEqual([]);
  });

  for (const field of ["meanUs", "latencySumUs", "successfulRequests"] as const) {
    test(`rejects a v5 row missing ${field} in both evidence files`, () => {
      const summary = fullCaptureWithMeans();
      const results = summary.results.map((row, index) => index === 0 ? { ...row, [field]: undefined } : row);
      expect(warmErrors({ ...summary, results }, results).join("\n")).toContain("lacks a valid mean latency measurement");
    });
  }

  for (const invalid of [
    { successfulRequests: 0 }, { successfulRequests: 999 }, { successfulRequests: true },
    { latencySumUs: -1 }, { latencySumUs: null }, { meanUs: -1 }, { meanUs: null }, { meanUs: 13 },
    { latencySumUs: 0, meanUs: 0 }, { latencySumUs: 4900, meanUs: 4.9 },
    { latencySumUs: 5100, meanUs: 5.1 }, { p50Us: 16, p95Us: 15 },
    { totalRequests: 1, successfulRequests: 1, latencySumUs: 10, meanUs: 10, p50Us: 10, p95Us: 11, p99Us: 11 },
    { totalRequests: 1, successfulRequests: 1, latencySumUs: 1000, meanUs: 1000, p50Us: 10, p95Us: 10, p99Us: 10 },
    { totalRequests: 51, successfulRequests: 51, latencySumUs: 1000, meanUs: 1000 / 51, p50Us: 10, p95Us: 15, p99Us: 20 },
    { totalRequests: 2 ** 32, successfulRequests: 2 ** 32, latencySumUs: 2 ** 32, meanUs: 1 },
  ]) {
    test(`rejects inconsistent v5 latency aggregates: ${JSON.stringify(invalid)}`, () => {
      const summary = fullCaptureWithMeans();
      const results = summary.results.map((row, index) => index === 0 ? { ...row, ...invalid } : row);
      expect(warmErrors({ ...summary, results }, results).join("\n")).toContain("lacks a valid mean latency measurement");
    });
  }

  test("rejects different but internally consistent v5 aggregates in raw and summary", () => {
    const summary = fullCaptureWithMeans();
    const rows = summary.results.map((row, index) => index === 0
      ? { ...row, latencySumUs: 10000, meanUs: 10 }
      : row);
    expect(warmErrors(summary, rows).join("\n")).toContain("summary/raw mismatch");
  });

  test("replays the retained four-candidate G0 v3 samples", () => {
    const runId = "g0-warm-1787214167";
    const raw = `benchmarks/raw/warm/${runId}.jsonl`;
    const results = jsonl(join(repo, raw));
    const summary = { ...legacySummary(fullCapture()), runId, raw, results };
    expect(warmErrors(summary, results)).toEqual([]);
    expect(warmErrors({ ...summary, format: v4, candidateIds: candidates.slice(0, -1), routeIds: Object.keys(routes) }, results))
      .not.toEqual([]);
  });

  test("replays the five-candidate v3 multihost summary and its retained samples", () => {
    const runDir = join(repo, "benchmarks/raw/multihost/multihost-local-20260917T092118Z");
    const summary = JSON.parse(readFileSync(join(runDir, "summary.json"), "utf8"));
    const rows = jsonl(join(runDir, `${summary.runId}.jsonl`));
    expect(warmErrors(summary, rows)).toEqual([]);
  });

  test("does not grandfather an unrecognized v3 run missing all Lugas cells", () => {
    const summary = legacySummary(fullCapture());
    summary.results = summary.results.filter((row) => row.candidate !== "lugas");
    expect(warmErrors(summary, summary.results).join("\n")).toContain("missing");
  });

  test("rejects a new v4 run missing all Lugas cells in both sources", () => {
    const summary = fullCapture();
    summary.results = summary.results.filter((row) => row.candidate !== "lugas");
    expect(warmErrors(summary, summary.results).join("\n")).toContain("missing");
  });

  for (const source of ["raw", "summary"] as const) {
    test(`rejects a duplicate ${source} cell replacing a different cell at the same row count`, () => {
      const summary = fullCapture();
      const rows = [...summary.results];
      const damaged = source === "raw" ? rows : summary.results;
      damaged[1] = { ...damaged[1]!, concurrency: damaged[0]!.concurrency };
      const errors = warmErrors(summary, rows).join("\n");
      expect(errors).toContain("duplicate");
      expect(errors).toContain("missing");
    });
  }

  for (const cell of [
    { candidate: "other-framework" }, { routeId: "C4" }, { concurrency: 2 },
    { repetition: 0 }, { repetition: 6 }, { concurrency: true }, { repetition: null },
  ]) {
    test(`rejects an undeclared raw cell at the same row count: ${JSON.stringify(cell)}`, () => {
      const summary = fullCapture();
      const rows = summary.results.map((row, index) => index === 0 ? { ...row, ...cell } : row);
      expect(warmErrors(summary, rows).join("\n")).toContain("undeclared");
    });
  }

  for (const [field, value] of Object.entries({
    candidateIds: ["velqu", "raw-rust", "raw-bun", "elysia2", "elysia2"],
    routeIds: ["C0", "C1", "C2", "C4"],
    concurrencyLevels: [1, 1, 50],
    repetitions: 4,
    durationSec: 0,
    randomizedCandidateOrder: "true",
    format: "unknown",
  })) {
    test(`rejects a malformed ${field} declaration`, () => {
      const summary = fullCapture();
      expect(warmErrors({ ...summary, [field]: value }, summary.results).join("\n")).toContain(field);
    });
  }

  test("rejects empty concurrency and results rather than accepting an empty matrix", () => {
    const summary = { ...fullCapture(), concurrencyLevels: [], results: [] };
    expect(warmErrors(summary, []).join("\n")).toContain("concurrencyLevels");
  });

  for (const cell of [
    { totalRequests: 0 }, { totalRequests: 1, errors: 1 }, { durationSec: 1 }, { p99Us: null },
  ]) {
    test(`rejects a cell that lacks a valid timing sample: ${JSON.stringify(cell)}`, () => {
      const summary = fullCapture();
      const results = summary.results.map((row, index) => index === 0 ? { ...row, ...cell } : row);
      expect(warmErrors({ ...summary, results }, results).join("\n")).toContain("lacks a valid timed request measurement");
    });
  }

  test("rejects a summary that changes a retained measurement despite identical cell keys", () => {
    const summary = fullCapture();
    const rows = summary.results.map((row, index) => index === 0 ? { ...row, rps: 101 } : row);
    expect(warmErrors(summary, rows).join("\n")).toContain("summary/raw mismatch");
  });
});
