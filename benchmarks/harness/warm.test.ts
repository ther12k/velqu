import { expect, test } from "bun:test";
import { copyFileSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

test("retains all-error cells without inventing latency statistics", async () => {
  const root = mkdtempSync(join(tmpdir(), "velqu-warm-errors-"));
  try {
    const harness = join(root, "benchmarks/harness");
    const baseline = join(root, "baselines/raw-bun");
    mkdirSync(harness, { recursive: true });
    mkdirSync(baseline, { recursive: true });
    for (const name of ["warm.ts", "warm-stats.ts", "warm-measure.ts"]) {
      copyFileSync(join(import.meta.dir, name), join(harness, name));
    }
    writeFileSync(join(baseline, "server.ts"), `
      Bun.serve({
        hostname: "127.0.0.1", port: Number(process.env.PORT),
        fetch: () => new Response("unavailable", { status: 503 }),
      });
    `);
    const proc = Bun.spawn(["bun", join(harness, "warm.ts")], {
      cwd: root,
      env: {
        ...process.env, WARM_CANDIDATES: "raw-bun", WARM_DURATION: "1", WARM_REPETITIONS: "1",
        WARM_CONCURRENCY: "1", WARM_RUN_ID: "all-errors", WARM_SEED: "42",
      },
      stdout: "pipe", stderr: "pipe",
    });
    const timeout = setTimeout(() => proc.kill(), 25_000);
    const [exit, stdout, stderr] = await Promise.all([
      proc.exited, new Response(proc.stdout).text(), new Response(proc.stderr).text(),
    ]);
    clearTimeout(timeout);
    expect({ exit, stdout, stderr }).toMatchObject({ exit: 0, stderr: "" });

    const summary = JSON.parse(readFileSync(join(root, "benchmarks/raw/warm/summary.json"), "utf8"));
    const rows = readFileSync(join(root, summary.raw), "utf8").trim().split("\n").map((line) => JSON.parse(line));
    expect(rows).toEqual(summary.results);
    expect(summary.methodologyVersion).toBe("warm-v6-goodput-accounting");
    expect(summary.config.requestTimeoutMs).toBe(5000);
    expect(summary.environment.bunVersion).toBe(Bun.version);
    expect(rows).toHaveLength(4);
    for (const row of rows) {
      expect(row.totalRequests).toBeGreaterThan(0);
      expect(row.errors).toBe(row.totalRequests);
      expect(row).toMatchObject({
        successfulRequests: 0, latencySumUs: 0, meanUs: null, p50Us: null, p95Us: null, p99Us: null,
        methodologyVersion: "warm-v6-goodput-accounting", goodputRps: 0, outstanding: 0,
      });
      // At most one in-flight request per worker is window-cancelled.
      expect(row.terminal.httpError + row.terminal.cancelled).toBe(row.totalRequests);
      expect(row.terminal.cancelled).toBeLessThanOrEqual(row.concurrency);
      expect(row.started).toBe(row.terminalTotal);
    }
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
}, 30_000);
