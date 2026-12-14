/**
 * Warm-load benchmark harness (benchmark-methodology.md §Warm-load protocol).
 *
 * Runs throughput & latency measurements across five candidates with fixed
 * concurrency (c=1, c=10, c=50) after a warm-up phase.
 * Produces benchmarks/raw/warm/summary.json and raw JSONL records.
 */

import { createHash } from "node:crypto";
import { existsSync, mkdirSync, readFileSync, statSync, writeFileSync } from "node:fs";
import { availableParallelism, cpus, hostname, release, type as osType, version as osVersion } from "node:os";
import { measureWarmLoad, WARM_METHODOLOGY_VERSION, type WarmMeasureResult } from "./warm-measure";
import { terminateProcess, type TeardownResult } from "./warm-process";
import { WARM_ROUTES, type WarmRoute } from "./warm-routes";

const ROOT = import.meta.dir + "/../..";

interface Candidate {
  id: string;
  /** How the candidate artifact was built ("release" binary vs Bun runtime). */
  buildMode: string;
  /** Artifact whose digest binds the measured candidate identity. */
  artifact: string;
  spawn: (port: number) => { cmd: string; args: string[]; env: Record<string, string>; cwd?: string };
}

const CANDIDATES: Candidate[] = [
  {
    id: "velqu",
    buildMode: "release",
    artifact: "target/release/velqu-runtime",
    spawn: (port) => ({
      cmd: `${ROOT}/target/release/velqu-runtime`,
      args: ["--pack", `${ROOT}/examples/proof/dist/app.qpack`, "--port", String(port), "--log", "off"],
      env: {},
    }),
  },
  {
    id: "raw-rust",
    buildMode: "release",
    artifact: "baselines/raw-rust/target/release/velqu-baseline-raw-rust",
    spawn: (port) => ({
      cmd: `${ROOT}/baselines/raw-rust/target/release/velqu-baseline-raw-rust`,
      args: [],
      env: { PORT: String(port) },
    }),
  },
  {
    id: "raw-bun",
    buildMode: "bun-runtime",
    artifact: "baselines/raw-bun/server.ts",
    spawn: (port) => ({
      cmd: "bun",
      args: [`${ROOT}/baselines/raw-bun/server.ts`],
      env: { PORT: String(port) },
    }),
  },
  {
    id: "elysia2",
    buildMode: "bun-runtime",
    artifact: "baselines/elysia2/server.ts",
    spawn: (port) => ({
      cmd: "bun",
      args: [`server.ts`],
      cwd: `${ROOT}/baselines/elysia2`,
      env: { PORT: String(port) },
    }),
  },
  {
    id: "lugas",
    buildMode: "bun-runtime",
    artifact: "baselines/lugas/server.ts",
    spawn: (port) => ({
      cmd: "bun",
      args: [`${ROOT}/baselines/lugas/server.ts`],
      env: { PORT: String(port) },
    }),
  },
];

const ROUTES = WARM_ROUTES;

function freePort(): number {
  const l = Bun.listen({ hostname: "127.0.0.1", port: 0, socket: { data() {}, open() {} } });
  const port = l.port;
  l.stop(true);
  return port;
}

async function runWarmLoad(
  cand: Candidate,
  route: WarmRoute,
  concurrency: number,
  durationSec: number,
  requestTimeoutMs: number,
  warmupRequests: number,
  teardownGraceMs: number,
): Promise<WarmMeasureResult & { rssKb: number; teardown: TeardownResult; valid: boolean; failure?: string }> {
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
    const measured = await measureWarmLoad({
      url,
      concurrency,
      durationMs: durationSec * 1000,
      requestTimeoutMs,
      warmupRequests,
      validateBody: route.validateBody,
      expectedStatus: route.expectedStatus,
    });

    let rssKb = 0;
    try {
      const st = await Bun.file(`/proc/${proc.pid}/status`).text();
      rssKb = parseInt(st.match(/VmRSS:\s+(\d+) kB/)?.[1] ?? "0", 10);
    } catch {}

    const teardown = await terminateProcess(proc, { graceMs: teardownGraceMs });
    // A candidate that survives bounded teardown invalidates the cell:
    // record the measured failure instead of hanging or dropping it.
    return {
      ...measured, rssKb, teardown, valid: teardown.exited,
      ...(teardown.exited ? {} : { failure: "teardown-failed" }),
    };
  } catch (e) {
    const teardown = await terminateProcess(proc, { graceMs: teardownGraceMs });
    if (!teardown.exited) {
      throw new Error(`${e instanceof Error ? e.message : String(e)}; teardown also failed after SIGKILL grace`);
    }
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

function git(args: string[]): string | null {
  try {
    const proc = Bun.spawnSync(["git", "-C", ROOT, ...args], { stdout: "pipe", stderr: "ignore" });
    return proc.exitCode === 0 ? proc.stdout.toString().trim() : null;
  } catch {
    return null;
  }
}

/**
 * Verified candidate revision: WARM_SUBJECT_SHA, when set, must name a
 * commit that exists in this repository (fail closed otherwise); without
 * it the candidate revision is the verified checkout HEAD. The artifact
 * digest separately binds the exact binary/source that was measured.
 */
function verifiedRevision(): { candidateRevision: string | null; revisionVerified: boolean; revisionSource: string; harnessRevision: string | null; worktreeClean: boolean | null } {
  const harnessRevision = git(["rev-parse", "HEAD"]);
  const status = git(["status", "--porcelain"]);
  const subjectSha = process.env.WARM_SUBJECT_SHA?.trim() || null;
  if (subjectSha) {
    const resolved = git(["rev-parse", "--verify", `${subjectSha}^{commit}`]);
    if (!resolved) {
      throw new Error(`WARM_SUBJECT_SHA=${subjectSha} does not name a commit in this repository; refusing unverified candidate revision`);
    }
    return { candidateRevision: resolved, revisionVerified: true, revisionSource: "WARM_SUBJECT_SHA", harnessRevision, worktreeClean: status === null ? null : status === "" };
  }
  return {
    candidateRevision: harnessRevision,
    revisionVerified: harnessRevision !== null,
    revisionSource: harnessRevision ? "checkout-HEAD" : "unavailable",
    harnessRevision,
    worktreeClean: status === null ? null : status === "",
  };
}

function candidateMetadata(cand: Candidate) {
  const artifactPath = `${ROOT}/${cand.artifact}`;
  const present = existsSync(artifactPath);
  return {
    id: cand.id,
    buildMode: cand.buildMode,
    artifact: cand.artifact,
    artifactSha256: present ? createHash("sha256").update(readFileSync(artifactPath)).digest("hex") : null,
    artifactBytes: present ? statSync(artifactPath).size : null,
  };
}

async function main() {
  const outDir = `${ROOT}/benchmarks/raw/warm`;
  mkdirSync(outDir, { recursive: true });

  const durationSec = Number(process.env.WARM_DURATION ?? "10");
  const requestTimeoutMs = Number(process.env.WARM_REQUEST_TIMEOUT_MS ?? "5000");
  const warmupRequests = Number(process.env.WARM_WARMUP_REQUESTS ?? "100");
  const teardownGraceMs = Number(process.env.WARM_TEARDOWN_GRACE_MS ?? "5000");
  const repetitions = Number(process.env.WARM_REPETITIONS ?? "5");
  const concurrencyLevels = (process.env.WARM_CONCURRENCY ?? "1,10,50").split(",").map(Number);
  const positiveInteger = (value: number) => Number.isSafeInteger(value) && value > 0;
  if (!positiveInteger(durationSec) || !positiveInteger(repetitions)
      || !positiveInteger(requestTimeoutMs) || !positiveInteger(teardownGraceMs)
      || !(Number.isSafeInteger(warmupRequests) && warmupRequests >= 0)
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

  const revision = verifiedRevision();
  const candidateMeta = new Map(candidates.map((cand) => [cand.id, candidateMetadata(cand)]));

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
      const res = await runWarmLoad(cand, route, concurrency, durationSec, requestTimeoutMs, warmupRequests, teardownGraceMs);
      results.push({
        runId,
        repetition,
        executionOrder: executionOrder++,
        candidate: cand.id,
        buildMode: cand.buildMode,
        artifactSha256: candidateMeta.get(cand.id)?.artifactSha256 ?? null,
        candidateRevision: revision.candidateRevision,
        revisionVerified: revision.revisionVerified,
        routeId: route.id,
        path: route.path,
        expectedStatus: route.expectedStatus,
        expectedBody: route.expectedBody,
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
    format: "velqu-warm-load-v6-goodput-accounting",
    methodologyVersion: WARM_METHODOLOGY_VERSION,
    config: { durationSec, repetitions, concurrencyLevels, requestTimeoutMs, warmupRequests, teardownGraceMs },
    environment: {
      bunVersion: Bun.version, platform: process.platform, arch: process.arch,
      hostname: hostname(),
      cpuModel: cpus()[0]?.model ?? null,
      logicalCores: availableParallelism(),
      osType: osType(), osRelease: release(), osVersion: osVersion(),
      subjectSha: process.env.WARM_SUBJECT_SHA?.trim() || null,
      ...revision,
    },
    candidates: candidates.map((cand) => candidateMeta.get(cand.id)),
    validCells: results.filter((row) => row.valid === true).length,
    failedCells: results.filter((row) => row.valid !== true).length,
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
