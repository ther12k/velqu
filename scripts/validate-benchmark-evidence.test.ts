import { describe, expect, test } from "bun:test";
import { copyFileSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";

const candidates = ["velqu", "raw-rust", "raw-bun", "elysia2", "lugas"];
const routes = { C0: "/health/live", C1: "/js-text", C2: "/js-json", C3: "/hello/Rafi" };
const v3 = "velqu-warm-load-v3-randomized-repetitions";
const v4 = "velqu-warm-load-v4-randomized-repetitions";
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

function jsonl(path: string) {
  return readFileSync(path, "utf8").trim().split("\n").map((line) => JSON.parse(line));
}

function warmErrors(summary: Record<string, unknown> & { raw: string }, rows: unknown[]) {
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

    const proc = Bun.spawnSync(["python3", "-I", script], { cwd: dir, stderr: "pipe" });
    expect(proc.stderr.toString()).toBe("");
    const { errors }: { errors: string[] } = JSON.parse(proc.stdout.toString());
    // This isolated fixture intentionally omits the non-warm inputs.
    return errors.filter((error) => error.startsWith("warm:"));
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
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
