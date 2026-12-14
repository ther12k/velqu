import { expect, test } from "bun:test";
import { copyFileSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { measureWarmLoad } from "./warm-measure";
import { terminateProcess, type TerminableProcess } from "./warm-process";
import { WARM_ROUTES } from "./warm-routes";

test("retains all-error cells without inventing latency statistics", async () => {
  const root = mkdtempSync(join(tmpdir(), "velqu-warm-errors-"));
  try {
    const harness = join(root, "benchmarks/harness");
    const baseline = join(root, "baselines/raw-bun");
    mkdirSync(harness, { recursive: true });
    mkdirSync(baseline, { recursive: true });
    for (const name of ["warm.ts", "warm-stats.ts", "warm-measure.ts", "warm-routes.ts", "warm-process.ts"]) {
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
        WARM_CONCURRENCY: "1", WARM_RUN_ID: "all-errors", WARM_SEED: "42", WARM_SUBJECT_SHA: "",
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
    expect(typeof summary.environment.cpuModel).toBe("string");
    expect(summary.environment.logicalCores).toBeGreaterThan(0);
    expect(summary.environment.osType.length).toBeGreaterThan(0);
    expect(summary.environment.osRelease.length).toBeGreaterThan(0);
    // Temp root is not a git checkout: revision is honestly unverified.
    expect(summary.environment.candidateRevision).toBeNull();
    expect(summary.environment.revisionVerified).toBe(false);
    expect(summary.candidates).toHaveLength(1);
    expect(summary.candidates[0]).toMatchObject({ id: "raw-bun", buildMode: "bun-runtime" });
    expect(summary.candidates[0].artifactSha256).toMatch(/^[0-9a-f]{64}$/);
    expect(summary.validCells).toBe(4);
    expect(summary.failedCells).toBe(0);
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
      expect(row).toMatchObject({ buildMode: "bun-runtime", expectedStatus: 200, valid: true });
      expect(row.teardown.exited).toBe(true);
      expect(row.expectedBody.length).toBeGreaterThan(0);
    }
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
}, 30_000);

test("route validators reject wrong-but-wellformed payloads on every route", () => {
  const enc = new TextEncoder();
  const wrong: Record<string, string> = {
    C0: '{"status":"down"}',
    C1: "wrong",
    C2: '{"ok":false}',
    C3: '{"message":"Hello World"}',
  };
  for (const route of WARM_ROUTES) {
    expect(route.validateBody(enc.encode(route.expectedBody))).toBe(true);
    expect(route.validateBody(enc.encode(wrong[route.id]))).toBe(false);
    // Extra keys / trailing content are not the expected payload either.
    expect(route.validateBody(enc.encode(route.expectedBody + " "))).toBe(route.id !== "C1");
  }
  const c2 = WARM_ROUTES.find((r) => r.id === "C2")!;
  expect(c2.validateBody(enc.encode('{"ok":true,"extra":1}'))).toBe(false);
  expect(c2.validateBody(enc.encode('{ "ok" : true }'))).toBe(true);
});

test("wrong-but-wellformed payload is validationError, never goodput", async () => {
  const c2 = WARM_ROUTES.find((r) => r.id === "C2")!;
  const res = await measureWarmLoad({
    url: "http://127.0.0.1/js-json", concurrency: 1, durationMs: 60,
    requestTimeoutMs: 1000, warmupRequests: 0,
    validateBody: c2.validateBody, expectedStatus: c2.expectedStatus,
    fetchFn: async () => new Response('{"ok":false}', { status: 200 }),
  });
  expect(res.successfulRequests).toBe(0);
  expect(res.goodputRps).toBe(0);
  expect(res.terminal.validationError).toBeGreaterThan(0);
  expect(res.terminal.validationError + res.terminal.cancelled).toBe(res.started);
});

test("expected status mismatch is httpError even with the right payload", async () => {
  const res = await measureWarmLoad({
    url: "http://127.0.0.1/js-json", concurrency: 1, durationMs: 60,
    requestTimeoutMs: 1000, warmupRequests: 0, expectedStatus: 201,
    fetchFn: async () => new Response('{"ok":true}', { status: 200 }),
  });
  expect(res.successfulRequests).toBe(0);
  expect(res.terminal.httpError).toBeGreaterThan(0);
});

function fakeProc(onKill: (signal: string, exit: (code: number) => void) => void): TerminableProcess {
  let resolveExit!: (code: number) => void;
  const proc: TerminableProcess = {
    exitCode: null,
    exited: new Promise<number>((resolve) => { resolveExit = resolve; }),
    kill: (signal = "SIGTERM") => onKill(signal, (code) => { proc.exitCode = code; resolveExit(code); }),
  };
  return proc;
}

test("teardown escalates SIGTERM to SIGKILL within bounded grace", async () => {
  const proc = fakeProc((signal, exit) => { if (signal === "SIGKILL") exit(137); });
  const start = performance.now();
  const res = await terminateProcess(proc, { graceMs: 30 });
  expect(res).toMatchObject({ exited: true, signal: "SIGKILL", escalated: true, exitCode: 137 });
  expect(performance.now() - start).toBeLessThan(1000);
});

test("teardown of a never-exiting process returns a failure result, bounded", async () => {
  const proc = fakeProc(() => {});
  const start = performance.now();
  const res = await terminateProcess(proc, { graceMs: 20, killWaitMs: 20 });
  expect(res).toMatchObject({ exited: false, signal: null, escalated: true, exitCode: null });
  expect(performance.now() - start).toBeLessThan(1000);
});

test("wrong payload + SIGTERM-ignoring candidate: measured failure rows, bounded teardown", async () => {
  const root = mkdtempSync(join(tmpdir(), "velqu-warm-wrong-"));
  try {
    const harness = join(root, "benchmarks/harness");
    const baseline = join(root, "baselines/raw-bun");
    mkdirSync(harness, { recursive: true });
    mkdirSync(baseline, { recursive: true });
    for (const name of ["warm.ts", "warm-stats.ts", "warm-measure.ts", "warm-routes.ts", "warm-process.ts"]) {
      copyFileSync(join(import.meta.dir, name), join(harness, name));
    }
    writeFileSync(join(baseline, "server.ts"), `
      process.on("SIGTERM", () => {});
      const wrong = {
        "/health/live": '{"status":"down"}',
        "/js-text": "wrong",
        "/js-json": '{"ok":false}',
        "/hello/Rafi": '{"message":"Hello World"}',
      };
      Bun.serve({
        hostname: "127.0.0.1", port: Number(process.env.PORT),
        fetch: (req) => new Response(wrong[new URL(req.url).pathname] ?? "wrong", { status: 200 }),
      });
    `);
    const start = performance.now();
    const proc = Bun.spawn(["bun", join(harness, "warm.ts")], {
      cwd: root,
      env: {
        ...process.env, WARM_CANDIDATES: "raw-bun", WARM_DURATION: "1", WARM_REPETITIONS: "1",
        WARM_CONCURRENCY: "1", WARM_RUN_ID: "wrong-payload", WARM_SEED: "42",
        WARM_SUBJECT_SHA: "", WARM_TEARDOWN_GRACE_MS: "100", WARM_WARMUP_REQUESTS: "2",
      },
      stdout: "pipe", stderr: "pipe",
    });
    const timeout = setTimeout(() => proc.kill("SIGKILL"), 25_000);
    const [exit, , stderr] = await Promise.all([
      proc.exited, new Response(proc.stdout).text(), new Response(proc.stderr).text(),
    ]);
    clearTimeout(timeout);
    expect({ exit, stderr }).toMatchObject({ exit: 0, stderr: "" });
    // 4 cells x 1s window + bounded teardown escalation, never a hang.
    expect(performance.now() - start).toBeLessThan(15_000);

    const summary = JSON.parse(readFileSync(join(root, "benchmarks/raw/warm/summary.json"), "utf8"));
    expect(summary.results).toHaveLength(4);
    for (const row of summary.results) {
      expect(row.successfulRequests).toBe(0);
      expect(row.goodputRps).toBe(0);
      expect(row.terminal.validationError).toBeGreaterThan(0);
      expect(row.terminal.validationError + row.terminal.cancelled).toBe(row.started);
      expect(row.teardown).toMatchObject({ exited: true, signal: "SIGKILL", escalated: true });
      expect(row.valid).toBe(true);
    }
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
}, 30_000);
