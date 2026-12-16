/**
 * Warm-load benchmark harness (benchmark-methodology.md §Warm-load protocol).
 *
 * Runs throughput & latency measurements across five candidates with fixed
 * concurrency (c=1, c=10, c=50) after a warm-up phase.
 * Produces benchmarks/raw/warm/summary.json and raw JSONL records.
 */

import { createHash } from "node:crypto";
import { existsSync, mkdirSync, readFileSync, statSync, } from "node:fs";
import { availableParallelism, cpus, hostname, release, type as osType, version as osVersion } from "node:os";
import { writeFileAtomic } from "./evidence";
import { measureWarmLoad, WARM_METHODOLOGY_VERSION, type WarmMeasureResult } from "./warm-measure";
import { runCellsUntilTeardownFailure, terminateProcess, type TeardownResult } from "./warm-process";
import { WARM_ROUTES, type WarmRoute } from "./warm-routes";

const ROOT = import.meta.dir + "/../..";

interface Candidate {
  id: string;
  /** How the candidate artifact was built ("release" binary vs Bun runtime). */
  buildMode: string;
  /** Artifact whose digest binds the measured candidate identity. */
  artifact: string;
  /** QPack pack loaded by the candidate, digested separately from the executable. */
  pack?: string;
  /** Lockfiles pinning the candidate baseline, digested separately. */
  lockfiles: string[];
  spawn: (port: number) => { cmd: string; args: string[]; env: Record<string, string>; cwd?: string };
}

const CANDIDATES: Candidate[] = [
  {
    id: "velqu",
    buildMode: "release",
    artifact: "target/release/velqu-runtime",
    pack: "examples/proof/dist/app.qpack",
    lockfiles: ["Cargo.lock", "bun.lock"],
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
    lockfiles: ["baselines/raw-rust/Cargo.lock"],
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
    lockfiles: ["bun.lock"],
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
    lockfiles: ["baselines/elysia2/bun.lock"],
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
    lockfiles: ["baselines/lugas/bun.lock"],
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

/** Zeroed measurement for a cell that failed before/without a window. */
function emptyMeasured(durationSec: number): WarmMeasureResult {
  return {
    methodologyVersion: WARM_METHODOLOGY_VERSION,
    scheduled: 0, started: 0, outstanding: 0,
    terminal: { success: 0, httpError: 0, transportError: 0, validationError: 0, timeout: 0, cancelled: 0 },
    terminalTotal: 0, goodputRps: 0, attemptRps: 0, completionRps: 0, rps: 0,
    errors: 0, totalRequests: 0, successfulRequests: 0,
    meanUs: null, latencySumUs: 0, p50Us: null, p95Us: null, p99Us: null,
    headersMeanUs: null, headersP50Us: null, headersP95Us: null, headersP99Us: null,
    warmup: { scheduled: 0, started: 0, success: 0, errors: 0 },
    windowMs: durationSec * 1000, elapsedMs: 0,
  };
}

async function runWarmLoad(
  cand: Candidate,
  route: WarmRoute,
  concurrency: number,
  durationSec: number,
  requestTimeoutMs: number,
  warmupRequests: number,
  teardownGraceMs: number,
): Promise<WarmMeasureResult & { rssKb: number; teardown: TeardownResult; valid: boolean; failure?: string; error?: string }> {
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
      // Candidate still alive after SIGKILL grace: return the failed row
      // (partial evidence, zero invented measurements) so the caller can
      // persist it and stop the run instead of losing it to a throw.
      return {
        ...emptyMeasured(durationSec), rssKb: 0, teardown, valid: false,
        failure: "teardown-failed",
        error: `${e instanceof Error ? e.message : String(e)}; teardown also failed after SIGKILL grace`,
      };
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
 * Candidate revision reference: WARM_SUBJECT_SHA, when set, must name a
 * commit that exists in this repository (fail closed otherwise); without
 * it the candidate revision is the checkout HEAD. `revisionRefExists`
 * means only that the ref resolves in this repository — it does NOT prove
 * the measured artifact was built from that revision. The artifact, pack,
 * and lockfile digests separately bind what was actually measured.
 */
function verifiedRevision(): { candidateRevision: string | null; revisionRefExists: boolean; revisionSource: string; harnessRevision: string | null; worktreeClean: boolean | null } {
  const harnessRevision = git(["rev-parse", "HEAD"]);
  const status = git(["status", "--porcelain"]);
  const subjectSha = process.env.WARM_SUBJECT_SHA?.trim() || null;
  if (subjectSha) {
    const resolved = git(["rev-parse", "--verify", `${subjectSha}^{commit}`]);
    if (!resolved) {
      throw new Error(`WARM_SUBJECT_SHA=${subjectSha} does not name a commit in this repository; refusing candidate revision whose ref does not exist`);
    }
    return { candidateRevision: resolved, revisionRefExists: true, revisionSource: "WARM_SUBJECT_SHA", harnessRevision, worktreeClean: status === null ? null : status === "" };
  }
  return {
    candidateRevision: harnessRevision,
    revisionRefExists: harnessRevision !== null,
    revisionSource: harnessRevision ? "checkout-HEAD" : "unavailable",
    harnessRevision,
    worktreeClean: status === null ? null : status === "",
  };
}

function fileDigest(relativePath: string): { sha256: string | null; bytes: number | null } {
  const path = `${ROOT}/${relativePath}`;
  if (!existsSync(path)) return { sha256: null, bytes: null };
  return {
    sha256: createHash("sha256").update(readFileSync(path)).digest("hex"),
    bytes: statSync(path).size,
  };
}

function candidateMetadata(cand: Candidate) {
  const artifact = fileDigest(cand.artifact);
  const pack = cand.pack ? fileDigest(cand.pack) : { sha256: null, bytes: null };
  return {
    id: cand.id,
    buildMode: cand.buildMode,
    artifact: cand.artifact,
    artifactSha256: artifact.sha256,
    artifactBytes: artifact.bytes,
    // QPack pack identity, separate from the executable digest.
    pack: cand.pack ?? null,
    packSha256: pack.sha256,
    packBytes: pack.bytes,
    // Baseline lockfile identities, separate from the executable digest.
    lockfiles: cand.lockfiles.map((path) => ({ path, ...fileDigest(path) })),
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
  const plannedCells = repetitions * candidates.length * ROUTES.length * concurrencyLevels.length;
  let stoppedEarly = false;
  let stopReason: string | null = null;

  const rawPath = `${outDir}/${runId}.jsonl`;
  const rawRelative = `benchmarks/raw/warm/${runId}.jsonl`;
  // Persist after every cell so partial evidence (including a failed
  // teardown row) is on disk before the run stops or crashes.
  const persist = () => {
    writeFileAtomic(rawPath, results.map((row) => JSON.stringify(row)).join("\n") + (results.length ? "\n" : ""));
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
        // revisionRefExists: the ref resolves in this repo only; it does
        // not prove the artifact was built from that revision.
        revisionSemantics: "ref-exists-only",
        ...revision,
      },
      candidates: candidates.map((cand) => candidateMeta.get(cand.id)),
      validCells: results.filter((row) => row.valid === true).length,
      failedCells: results.filter((row) => row.valid !== true).length,
      plannedCells,
      completedCells: results.length,
      partial: results.length < plannedCells,
      stoppedEarly,
      stopReason,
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
    writeFileAtomic(`${outDir}/summary.json`, JSON.stringify(summary, null, 2));
  };

  for (let repetition = 1; repetition <= repetitions && !stoppedEarly; repetition++) {
    const jobs = candidates.flatMap((cand) => ROUTES.flatMap((route) =>
      concurrencyLevels.map((concurrency) => ({ cand, route, concurrency }))));
    const shuffled = shuffle(jobs, nextSeed);
    nextSeed = shuffled.seed;
    console.log(`  repetition ${repetition}/${repetitions}: randomized ${shuffled.items.length} cells`);
    const outcome = await runCellsUntilTeardownFailure(
      shuffled.items,
      async ({ cand, route, concurrency }) => {
        console.log(`  measuring ${cand.id} on ${route.id} c=${concurrency}...`);
        const res = await runWarmLoad(cand, route, concurrency, durationSec, requestTimeoutMs, warmupRequests, teardownGraceMs);
        console.log(`    ${cand.id.padEnd(9)} ${route.id} c=${String(concurrency).padEnd(3)}: ${res.rps} req/s, p50=${res.p50Us}us, p95=${res.p95Us}us, p99=${res.p99Us}us, errors=${res.errors}`);
        return { cand, route, concurrency, res, valid: res.valid, teardown: res.teardown };
      },
      ({ cand, route, concurrency, res }) => {
        const meta = candidateMeta.get(cand.id);
        results.push({
          runId,
          repetition,
          executionOrder: executionOrder++,
          candidate: cand.id,
          buildMode: cand.buildMode,
          artifactSha256: meta?.artifactSha256 ?? null,
          packSha256: meta?.packSha256 ?? null,
          lockfiles: meta?.lockfiles ?? [],
          candidateRevision: revision.candidateRevision,
          revisionRefExists: revision.revisionRefExists,
          routeId: route.id,
          path: route.path,
          expectedStatus: route.expectedStatus,
          expectedBody: route.expectedBody,
          concurrency,
          durationSec,
          ...res,
        });
        persist();
      },
    );
    const last = outcome.rows[outcome.rows.length - 1];
    if (outcome.stoppedEarly && last) {
      stoppedEarly = true;
      stopReason = "teardown-failed";
      persist();
      console.error(`  STOP: ${last.cand.id} still alive after SIGKILL grace; isolation unrecovered, no further candidate will start. Partial evidence saved (${results.length}/${plannedCells} cells).`);
    }
  }

  persist();
  console.log(`wrote ${rawPath}\nwrote ${outDir}/summary.json`);
  if (stoppedEarly) process.exitCode = 1;
}

await main();
