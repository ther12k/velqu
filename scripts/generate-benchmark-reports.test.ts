import { describe, expect, test } from "bun:test";
import { copyFileSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";

const repo = join(import.meta.dir, "..");

function warmReport(format: string, failedRepetitions: number[] = []) {
  const dir = mkdtempSync(join(tmpdir(), "velqu-warm-report-"));
  try {
    for (const path of [
      "scripts/generate-benchmark-reports.py",
      "benchmarks/raw/cold-start/summary.json",
      "benchmarks/raw/route-count/summary.json",
      "benchmarks/raw/profiles/startup-10000.json",
    ]) {
      mkdirSync(dirname(join(dir, path)), { recursive: true });
      copyFileSync(join(repo, path), join(dir, path));
    }
    mkdirSync(join(dir, "benchmarks/raw/warm"), { recursive: true });
    mkdirSync(join(dir, "docs/reports"), { recursive: true });
    writeFileSync(join(dir, "benchmarks/manifest.json"), JSON.stringify({
      environment: { cpu: "Test CPU", platform: "Linux", kernel: "test-kernel" },
    }));
    const base = { candidate: "velqu", routeId: "C0", concurrency: 1, errors: 0, rps: 1000 };
    const results = [
      { ...base, p50Us: 10, p95Us: 10, p99Us: 10, successfulRequests: 1, latencySumUs: 10, meanUs: 10 },
      { ...base, p50Us: 20, p95Us: 20, p99Us: 20, successfulRequests: 9, latencySumUs: 180, meanUs: 20 },
    ].map((row, index) => failedRepetitions.includes(index)
      ? { ...row, p50Us: null, p95Us: null, p99Us: null, successfulRequests: 0,
        latencySumUs: 0, meanUs: null, errors: 50 }
      : row);
    writeFileSync(join(dir, "benchmarks/raw/warm/summary.json"), JSON.stringify({
      format, raw: "benchmarks/raw/warm/test.jsonl", durationSec: 1, repetitions: 2,
      concurrencyLevels: [1], results,
    }));
    const proc = Bun.spawnSync(["python3", "-I", "scripts/generate-benchmark-reports.py"], {
      cwd: dir, stdout: "pipe", stderr: "pipe",
    });
    expect(proc.stderr.toString()).toBe("");
    expect(proc.exitCode).toBe(0);
    return readFileSync(join(dir, "docs/reports/warm-performance-report.md"), "utf8");
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}

describe("warm report generation", () => {
  test("v5 weights the pooled mean by successful requests, not repetitions", () => {
    const report = warmReport("velqu-warm-load-v5-latency-mean");
    expect(report).toContain("Environment: Test CPU, Linux (kernel test-kernel)");
    expect(report).toContain("the timed loop does not consume or check response bodies");
    expect(report).toContain("| velqu | C0 | 1 | 10 | 2/2 | 19.0 | 15.0 | 15.0 | 15.0 | 0 |");
    expect(report).toContain("median of the corresponding repetition percentiles");
  });

  test("v5 warns and marks statistics unavailable when every repetition fails", () => {
    const report = warmReport("velqu-warm-load-v5-latency-mean", [0, 1]);
    expect(report).toContain("WARNING: 2 repetitions have no successful response; this run is not valid benchmark evidence.");
    expect(report).toContain("| velqu | C0 | 1 | 0 | 0/2 | n/a | n/a | n/a | n/a | 100 |");
  });

  test("v5 excludes failed repetitions from percentiles and reports their errors", () => {
    const report = warmReport("velqu-warm-load-v5-latency-mean", [0]);
    expect(report).toContain("WARNING: 1 repetition has no successful response; this run is not valid benchmark evidence.");
    expect(report).toContain("| velqu | C0 | 1 | 9 | 1/2 | 20.0 | 20.0 | 20.0 | 20.0 | 50 |");
  });

  test("v4 retains the previous percentile-only report layout", () => {
    const report = warmReport("velqu-warm-load-v4-randomized-repetitions");
    expect(report).not.toContain("pooled mean");
    expect(report).toContain("| velqu | C0 | 1 | 15.0 | 15.0 | 15.0 | 0 |");
  });
});
