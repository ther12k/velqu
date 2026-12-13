/**
 * Warm-load benchmark harness (benchmark-methodology.md §Warm-load protocol).
 *
 * Runs throughput & latency measurements across five candidates with fixed
 * concurrency (c=1, c=10, c=50) after a warm-up phase.
 * Produces benchmarks/raw/warm/summary.json and raw JSONL records.
 */

import { mkdirSync, writeFileSync } from "node:fs";
import { summarizeWarmLatencies } from "./warm-stats";

const ROOT = import.meta.dir + "/../..";

interface Candidate {
  id: string;
  spawn: (port: number) => { cmd: string; args: string[]; env: Record<string, string>; cwd?: string };
}

const CANDIDATES: Candidate[] = [
  {
    id: "velqu",
    spawn: (port) => ({
      cmd: `${ROOT}/target/release/velqu-runtime`,
      args: ["--pack", `${ROOT}/examples/proof/dist/app.qpack`, "--port", String(port), "--log", "off"],
      env: {},
    }),
  },
  {
    id: "raw-rust",
    spawn: (port) => ({
      cmd: `${ROOT}/baselines/raw-rust/target/release/velqu-baseline-raw-rust`,
      args: [],
      env: { PORT: String(port) },
    }),
  },
  {
    id: "raw-bun",
    spawn: (port) => ({
      cmd: "bun",
      args: [`${ROOT}/baselines/raw-bun/server.ts`],
      env: { PORT: String(port) },
    }),
  },
  {
    id: "elysia2",
    spawn: (port) => ({
      cmd: "bun",
      args: [`server.ts`],
      cwd: `${ROOT}/baselines/elysia2`,
      env: { PORT: String(port) },
    }),
  },
  {
    id: "lugas",
    spawn: (port) => ({
      cmd: "bun",
      args: [`${ROOT}/baselines/lugas/server.ts`],
      env: { PORT: String(port) },
    }),
  },
];

const ROUTES = [
  { id: "C0", path: "/health/live" },
  { id: "C1", path: "/js-text" },
  { id: "C2", path: "/js-json" },
  { id: "C3", path: "/hello/Rafi" },
];

function freePort(): number {
  const l = Bun.listen({ hostname: "127.0.0.1", port: 0, socket: { data() {}, open() {} } });
  const port = l.port;
  l.stop(true);
  return port;
}

async function runWarmLoad(
  cand: Candidate,
  route: { id: string; path: string },
  concurrency: number,
  durationSec: number,
): Promise<ReturnType<typeof summarizeWarmLatencies> & { rps: number; errors: number; rssKb: number; totalRequests: number }> {
  const port = freePort();
  const { cmd, args, env, cwd } = cand.spawn(port);
  const proc = Bun.spawn([cmd, ...args], { env: { ...process.env, ...env }, cwd, stdout: "ignore", stderr: "ignore" });

  try {
    // Wait ready
    const deadline = performance.now() + 10_000;
    let ready = false;
    while (performance.now() < deadline && proc.exitCode === null) {
      try {
        const c = await Bun.connect({ hostname: "127.0.0.1", port, socket: { data() {}, open() {} } });
        c.end?.();
        c.terminate?.();
        ready = true;
        break;
      } catch {
        await Bun.sleep(5);
      }
    }
    if (!ready) {
      throw new Error(`${cand.id} did not become ready for ${route.id} (exit=${proc.exitCode ?? "running"})`);
    }

    const url = `http://127.0.0.1:${port}${route.path}`;

    // Warmup (100 requests)
    for (let i = 0; i < 100; i++) {
      try { await fetch(url); } catch {}
    }

    // Fixed-duration measurement: workers run until deadline
    const latenciesUs: number[] = [];
    let errors = 0;
    let completed = 0;
    const deadlineMs = performance.now() + durationSec * 1000;

    const t0 = performance.now();
    const workers = Array.from({ length: concurrency }, async () => {
      while (performance.now() < deadlineMs) {
        const start = performance.now();
        try {
          const res = await fetch(url);
          if (res.status === 200) {
            latenciesUs.push((performance.now() - start) * 1000);
          } else {
            errors++;
          }
        } catch {
          errors++;
        }
        completed++;
      }
    });

    await Promise.all(workers);
    const totalElapsedSec = (performance.now() - t0) / 1000;
    const rps = Math.round(completed / totalElapsedSec);

    const { meanUs, latencySumUs, successfulRequests, p50Us, p95Us, p99Us } = summarizeWarmLatencies(latenciesUs);

    let rssKb = 0;
    try {
      const st = await Bun.file(`/proc/${proc.pid}/status`).text();
      rssKb = parseInt(st.match(/VmRSS:\s+(\d+) kB/)?.[1] ?? "0", 10);
    } catch {}

    proc.kill();
    await proc.exited;

    return {
      rps,
      p50Us,
      p95Us,
      p99Us,
      errors,
      rssKb,
      totalRequests: completed,
      meanUs,
      latencySumUs,
      successfulRequests,
    };
  } catch (e) {
    proc.kill();
    await proc.exited;
    throw e;
  }
}

function shuffle<T>(items: T[], seed: number): { items: T[]; seed: number } {
  const out = [...items];
  let next = seed >>> 0;
  for (let i = out.length - 1; i > 0; i--) {
    next = (next * 1664525 + 1013904223) >>> 0;
    const j = next % (i + 1);
    [out[i], out[j]] = [out[j], out[i]];
  }
  return { items: out, seed: next };
}

async function main() {
  const outDir = `${ROOT}/benchmarks/raw/warm`;
  mkdirSync(outDir, { recursive: true });

  const durationSec = Number(process.env.WARM_DURATION ?? "10");
  const repetitions = Number(process.env.WARM_REPETITIONS ?? "5");
  const concurrencyLevels = (process.env.WARM_CONCURRENCY ?? "1,10,50").split(",").map(Number);
  const positiveInteger = (value: number) => Number.isSafeInteger(value) && value > 0;
  if (!positiveInteger(durationSec) || !positiveInteger(repetitions)
      || !concurrencyLevels.every(positiveInteger) || new Set(concurrencyLevels).size !== concurrencyLevels.length) {
    throw new Error("Warm duration, repetitions, and distinct concurrency levels must be positive integers");
  }
  const runId = process.env.WARM_RUN_ID ?? `warm-${Date.now()}`;
  const seed = Number(process.env.WARM_SEED ?? Date.now()) >>> 0;
  let nextSeed = seed;

  // M24 A/B (matched endpoints): optionally restrict the candidate set so a
  // velqu-vs-velqu revision comparison runs the identical cell protocol on
  // both endpoints without spending cells on baselines. The full default
  // (all candidates) is unchanged when the variable is not set.
  const candidateFilter = process.env.WARM_CANDIDATES?.split(",").map((c) => c.trim());
  const candidates = CANDIDATES.filter((c) => !candidateFilter || candidateFilter.includes(c.id));
  if (candidateFilter && candidates.length !== candidateFilter.length) {
    throw new Error("WARM_CANDIDATES must contain distinct, known candidate IDs");
  }

  console.log(`Warm-load benchmark (repetitions=${repetitions}, duration=${durationSec}s, concurrency=[${concurrencyLevels.join(", ")}], seed=${seed})`);
  const results: Array<Record<string, unknown>> = [];
  let executionOrder = 0;

  for (let repetition = 1; repetition <= repetitions; repetition++) {
    const jobs = candidates.flatMap((cand) => ROUTES.flatMap((route) =>
      concurrencyLevels.map((concurrency) => ({ cand, route, concurrency }))));
    const shuffled = shuffle(jobs, nextSeed);
    nextSeed = shuffled.seed;
    console.log(`  repetition ${repetition}/${repetitions}: randomized ${shuffled.items.length} cells`);
    for (const { cand, route, concurrency } of shuffled.items) {
      console.log(`  measuring ${cand.id} on ${route.id} c=${concurrency}...`);
      const res = await runWarmLoad(cand, route, concurrency, durationSec);
      results.push({
        runId,
        repetition,
        executionOrder: executionOrder++,
        candidate: cand.id,
        routeId: route.id,
        path: route.path,
        concurrency,
        durationSec,
        ...res,
      });
      console.log(`    ${cand.id.padEnd(9)} ${route.id} c=${String(concurrency).padEnd(3)}: ${res.rps} req/s, p50=${res.p50Us}us, p95=${res.p95Us}us, p99=${res.p99Us}us, errors=${res.errors}`);
    }
  }

  const rawPath = `${outDir}/${runId}.jsonl`;
  const rawRelative = `benchmarks/raw/warm/${runId}.jsonl`;
  writeFileSync(rawPath, results.map((row) => JSON.stringify(row)).join("\n") + "\n");
  const summary = {
    format: "velqu-warm-load-v5-latency-mean",
    generatedAt: new Date().toISOString(),
    runId,
    seed,
    repetitions,
    randomizedCandidateOrder: true,
    durationSec,
    candidateIds: candidates.map((candidate) => candidate.id),
    routeIds: ROUTES.map((route) => route.id),
    concurrencyLevels,
    raw: rawRelative,
    results,
  };

  writeFileSync(`${outDir}/summary.json`, JSON.stringify(summary, null, 2));
  console.log(`wrote ${rawPath}\nwrote ${outDir}/summary.json`);
}

await main();
