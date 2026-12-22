/**
 * Warm-load benchmark harness (benchmark-methodology.md §Warm-load protocol).
 *
 * Runs throughput & latency measurements across five candidates with fixed
 * concurrency (c=1, c=10, c=50) after a warm-up phase.
 * Produces benchmarks/raw/warm/summary.json and raw JSONL records.
 */

import { createHash } from "node:crypto";
import { chmodSync, copyFileSync, existsSync, mkdirSync, readFileSync, statSync, unlinkSync, } from "node:fs";
import { availableParallelism, cpus, hostname, release, type as osType, version as osVersion } from "node:os";
import {
  acquireEvidenceWriterLock,
  artifactDigestOf,
  candidateIdentityDrift,
  canonicalJson,
  controlIdentityRecord,
  pruneCheckpointGenerations,
  publishFinalEvidence,
  readManifestChain,
  selectIncumbent,
  sha256Hex,
  shouldSupersede,
  writeCheckpoint,
  writeImmutableFile,
  type EvidenceEntryInput,
  type SubjectProvenance,
} from "./evidence";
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
  spawn: (port: number, inputs?: { artifact: string; pack: string | null }) => { cmd: string; args: string[]; env: Record<string, string>; cwd?: string };
}

const CANDIDATES: Candidate[] = [
  {
    id: "velqu",
    buildMode: "release",
    artifact: "target/release/velqu-runtime",
    pack: "examples/proof/dist/app.qpack",
    lockfiles: ["Cargo.lock", "bun.lock"],
    spawn: (port, inputs) => ({
      cmd: inputs?.artifact ?? `${ROOT}/target/release/velqu-runtime`,
      args: ["--pack", inputs?.pack ?? `${ROOT}/examples/proof/dist/app.qpack`, "--port", String(port), "--log", "off"],
      env: {},
    }),
  },
  {
    id: "raw-rust",
    buildMode: "release",
    artifact: "baselines/raw-rust/target/release/velqu-baseline-raw-rust",
    lockfiles: ["baselines/raw-rust/Cargo.lock"],
    spawn: (port, inputs) => ({
      cmd: inputs?.artifact ?? `${ROOT}/baselines/raw-rust/target/release/velqu-baseline-raw-rust`,
      args: [],
      env: { PORT: String(port) },
    }),
  },
  {
    id: "raw-bun",
    buildMode: "bun-runtime",
    artifact: "baselines/raw-bun/server.ts",
    lockfiles: ["bun.lock"],
    spawn: (port, inputs) => ({
      cmd: "bun",
      args: [inputs?.artifact ?? `${ROOT}/baselines/raw-bun/server.ts`],
      env: { PORT: String(port) },
    }),
  },
  {
    id: "elysia2",
    buildMode: "bun-runtime",
    artifact: "baselines/elysia2/server.ts",
    lockfiles: ["baselines/elysia2/bun.lock"],
    spawn: (port, inputs) => ({
      cmd: "bun",
      args: [inputs?.artifact ?? `server.ts`],
      cwd: `${ROOT}/baselines/elysia2`,
      env: { PORT: String(port) },
    }),
  },
  {
    id: "lugas",
    buildMode: "bun-runtime",
    artifact: "baselines/lugas/server.ts",
    lockfiles: ["baselines/lugas/bun.lock"],
    spawn: (port, inputs) => ({
      cmd: "bun",
      args: [inputs?.artifact ?? `${ROOT}/baselines/lugas/server.ts`],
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
  inputs?: { artifact: string; pack: string | null },
): Promise<WarmMeasureResult & { rssKb: number; teardown: TeardownResult; valid: boolean; failure?: string; error?: string }> {
  const port = freePort();
  const { cmd, args, env, cwd } = cand.spawn(port, inputs);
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
    // `valid` is infrastructure validity only: the cell was measured and
    // the candidate exited under bounded teardown. It is NOT workload
    // success — a cell whose requests all errored is valid terminal
    // evidence (errors/terminal counts carry the workload outcome).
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

/**
 * Build→artifact attestation (WARM_BUILD_ATTESTATION=<path>): a JSON record
 * `{ subjectSha, artifacts: { <candidateId>: <artifactSha256> } }` produced
 * by the build step. A candidate that also loads a pack (Velqu executes the
 * QPack bundle, not just the runtime binary) must instead attest both
 * digests: `{ <candidateId>: { artifactSha256, packSha256 } }` — a bare
 * binary digest would leave the measured TypeScript bundle unbound, so it
 * is rejected for pack candidates rather than labelled build-attested.
 * The attestation is the only thing that upgrades subject provenance
 * from "declared-ref-only" (the ref resolves; a leftover binary built from
 * another revision would still pass) to "build-attested". When the variable
 * is set the attestation must bind the declared subject revision AND every
 * selected candidate's actual artifact (and pack) digest on disk — a
 * mismatch fails closed before any cell runs, instead of silently
 * downgrading or, worse, asserting exact provenance the evidence does not
 * support.
 */
function verifyBuildAttestation(
  declaredSubjectSha: string | null,
  candidates: Candidate[],
  candidateMeta: Map<string, ReturnType<typeof candidateMetadata>>,
): {
  subjectProvenance: SubjectProvenance;
  buildAttestationDigest: string | null;
  /** Verified attestation bytes verbatim, retained immutably with the evidence. */
  buildAttestationBytes: Buffer | null;
} {
  const attestationPath = process.env.WARM_BUILD_ATTESTATION?.trim() || null;
  if (!attestationPath)
    return { subjectProvenance: "declared-ref-only", buildAttestationDigest: null, buildAttestationBytes: null };
  const resolvedPath = attestationPath.startsWith("/") ? attestationPath : `${ROOT}/${attestationPath}`;
  let bytes: Buffer;
  try {
    bytes = readFileSync(resolvedPath);
  } catch {
    throw new Error(`WARM_BUILD_ATTESTATION=${attestationPath} is not readable; refusing unattested exact subject claim`);
  }
  let parsed: unknown;
  try {
    // Strict UTF-8: a lossy decode would archive different bytes than the
    // ones hashed into buildAttestationDigest. Malformed input fails
    // closed here instead of producing an attestation artifact whose
    // digest disagrees with the recorded one.
    parsed = JSON.parse(new TextDecoder("utf-8", { fatal: true }).decode(bytes));
  } catch {
    throw new Error(`WARM_BUILD_ATTESTATION=${attestationPath} is not valid UTF-8 JSON; refusing unattested exact subject claim`);
  }
  const att = parsed as { subjectSha?: unknown; artifacts?: unknown };
  if (typeof att?.subjectSha !== "string" || typeof att?.artifacts !== "object" || att.artifacts === null || Array.isArray(att.artifacts))
    throw new Error("build attestation must be { subjectSha, artifacts: { candidateId: artifactSha256 } }");
  if (!declaredSubjectSha || att.subjectSha !== declaredSubjectSha)
    throw new Error(
      `build attestation subjectSha ${String(att.subjectSha)} does not match declared subject revision ${declaredSubjectSha ?? "unavailable"}; refusing exact subject claim`,
    );
  const artifacts = att.artifacts as Record<string, unknown>;
  for (const cand of candidates) {
    const meta = candidateMeta.get(cand.id);
    const bound = artifacts[cand.id];
    // Normalize both attestation shapes: a bare digest string binds only the
    // executable; the object shape binds executable + loaded pack.
    const boundArtifact =
      typeof bound === "string"
        ? bound
        : bound && typeof bound === "object" && !Array.isArray(bound)
          ? (bound as { artifactSha256?: unknown }).artifactSha256
          : undefined;
    const boundPack =
      bound && typeof bound === "object" && !Array.isArray(bound)
        ? (bound as { packSha256?: unknown }).packSha256
        : undefined;
    const actual = meta?.artifactSha256 ?? null;
    if (!actual || boundArtifact !== actual)
      throw new Error(
        `build attestation artifact mismatch for ${cand.id}: attestation binds ${String(boundArtifact ?? "nothing")}, ` +
          `artifact on disk hashes ${actual ?? "missing"}; refusing exact subject claim for a possibly leftover binary`,
      );
    if (cand.pack) {
      const actualPack = meta?.packSha256 ?? null;
      if (!actualPack || boundPack !== actualPack)
        throw new Error(
          `build attestation pack mismatch for ${cand.id}: attestation binds ${String(boundPack ?? "nothing")}, ` +
            `pack ${cand.pack} on disk hashes ${actualPack ?? "missing"}; refusing exact subject claim for a possibly stale bundle`,
        );
    } else if (boundPack !== undefined && boundPack !== null) {
      throw new Error(
        `build attestation pack mismatch for ${cand.id}: candidate loads no pack but attestation binds packSha256 ${String(boundPack)}`,
      );
    }
  }
  return {
    subjectProvenance: "build-attested",
    buildAttestationDigest: sha256Hex(bytes),
    buildAttestationBytes: bytes,
  };
}

async function main() {
  const outDir = `${ROOT}/benchmarks/raw/warm`;
  mkdirSync(outDir, { recursive: true });
  // Single writer per output directory for the whole run: checkpoint
  // persists and the final manifest append must never interleave with a
  // second invocation sharing this dir. Refusal is deterministic.
  const writerLock = acquireEvidenceWriterLock(outDir, `warm pid=${process.pid}`);
  try {
    await runWarm(outDir);
  } finally {
    writerLock.release();
  }
}

async function runWarm(outDir: string) {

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
  const provenance = verifyBuildAttestation(revision.candidateRevision, candidates, candidateMeta);
  // Launch inputs live at mutable checkout paths; startup identity alone
  // does not bind later launches. Recheck before every cell and before
  // manifest append: any drift fails closed, so mixed bytes can never
  // become a complete superseding entry or exact-provenance claim. This
  // detects drift; it is not proof of immutability between rechecks.
  const assertNoInputDrift = (when: string) => {
    const drift = candidateIdentityDrift(
      candidates.map((cand) => candidateMeta.get(cand.id)!),
      candidates.map((cand) => candidateMetadata(cand)),
    );
    if (drift.length)
      throw new Error(`candidate input drift ${when}: ${drift.join("; ")}; refusing qualified evidence for mixed bytes`);
  };

  // Immutable per-run input copies: launches read these private copies,
  // never the mutable checkout paths, so bytes measured are bytes hashed.
  // Bun baselines keep cwd in their baseline dir for dependency resolution;
  // the script itself is the private copy. Copies are read-only (444;
  // executables 555) and hash-verified against startup identity.
  const privateInputs = new Map<string, { artifact: string; pack: string | null }>();
  {
    const inputDir = `${outDir}/.inputs-${runId}`;
    mkdirSync(inputDir, { recursive: true });
    for (const cand of candidates) {
      const meta = candidateMeta.get(cand.id)!;
      const copyVerified = (rel: string, expected: string | null, exec: boolean) => {
        const dest = cand.buildMode === "bun-runtime" && rel.includes("/") ? `${ROOT}/${rel.split("/").slice(0,-1).join("/")}/.warm-input-${runId}-${rel.split("/").pop()}` : `${inputDir}/${cand.id}-${rel.split("/").pop()}`;
        try { unlinkSync(dest); } catch { /* first run: no prior read-only copy */ }
        copyFileSync(`${ROOT}/${rel}`, dest);
        chmodSync(dest, exec ? 0o555 : 0o444);
        const actual = createHash("sha256").update(readFileSync(dest)).digest("hex");
        if (expected && actual !== expected) throw new Error(`private input copy digest mismatch for ${cand.id} ${rel}`);
        return dest;
      };
      privateInputs.set(cand.id, {
        artifact: copyVerified(cand.artifact, meta.artifactSha256, cand.buildMode === "release"),
        pack: cand.pack ? copyVerified(cand.pack, meta.packSha256, false) : null,
      });
    }
  }
  // Capture the measured environment ONCE and build the single canonical
  // comparison record from the effective protocol inputs actually used
  // below (timeout, warmup count, teardown grace included) plus that
  // environment (OS release/version included, not just the platform name).
  // The SAME record object is stored in the summary and in the manifest
  // entry, and it is the supersede identity: changing any one input under
  // the same run ID is different evidence, preserved as an attempt.
  const measuredEnvironment = {
    hostname: hostname(),
    platform: process.platform,
    arch: process.arch,
    cpuModel: cpus()[0]?.model ?? "unknown-cpu",
    logicalCores: availableParallelism(),
    osType: osType(),
    osRelease: release(),
    osVersion: osVersion(),
  };
  const fixtureDigest = sha256Hex(
    canonicalJson(
      ROUTES.map((route) => ({
        id: route.id,
        path: route.path,
        expectedStatus: route.expectedStatus,
        expectedBody: route.expectedBody,
      })),
    ),
  );
  const comparisonRecord: Record<string, string> = {
    methodologyVersion: WARM_METHODOLOGY_VERSION,
    fixtureDigest,
    candidates: candidates.map((cand) => cand.id).join(","),
    buildModes: candidates.map((cand) => `${cand.id}:${cand.buildMode}`).join(","),
    durationSec: String(durationSec),
    repetitions: String(repetitions),
    concurrencyLevels: concurrencyLevels.join(","),
    requestTimeoutMs: String(requestTimeoutMs),
    warmupRequests: String(warmupRequests),
    teardownGraceMs: String(teardownGraceMs),
    hostname: measuredEnvironment.hostname,
    platform: measuredEnvironment.platform,
    arch: measuredEnvironment.arch,
    cpuModel: measuredEnvironment.cpuModel,
    logicalCores: String(measuredEnvironment.logicalCores),
    osType: measuredEnvironment.osType,
    osRelease: measuredEnvironment.osRelease,
    osVersion: measuredEnvironment.osVersion,
    toolchainBun: Bun.version,
    // Non-subject control identity: baseline artifact/pack/lockfile
    // digests. Drifted control = attempt, never supersede. Subject
    // (velqu) excluded so a subject correction stays eligible.
    ...controlIdentityRecord(candidates.map((cand) => candidateMeta.get(cand.id)!), "velqu"),
  };
  const hostIdentity =
    `${measuredEnvironment.hostname} ${measuredEnvironment.platform}/${measuredEnvironment.arch} ` +
    `${measuredEnvironment.cpuModel} ${measuredEnvironment.osType} ` +
    `${measuredEnvironment.osRelease} ${measuredEnvironment.osVersion}`;

  console.log(`Warm-load benchmark (repetitions=${repetitions}, duration=${durationSec}s, concurrency=[${concurrencyLevels.join(", ")}], seed=${seed})`);
  const results: Array<Record<string, unknown>> = [];
  let executionOrder = 0;
  const plannedCells = repetitions * candidates.length * ROUTES.length * concurrencyLevels.length;
  let stoppedEarly = false;
  let evidenceStatus = "provisional";
  let stopReason: string | null = null;

  const summaryPath = `${outDir}/summary.json`;
  const manifestPath = `${outDir}/evidence-manifest.json`;
  const manifestRelative = "benchmarks/raw/warm/evidence-manifest.json";
  // Evidence identity needs both revisions; without them the run is still
  // recorded, but no manifest entry is invented for it (see finalize).
  const manifestIdentityAvailable = Boolean(revision.candidateRevision && revision.harnessRevision);
  let lastRawPath = "";
  let lastRawRelative = "";
  // Persist after every cell so partial evidence (including a failed
  // teardown row) is on disk before the run stops or crashes. Each persist
  // is one coherent checkpoint: the raw JSONL goes to an immutable
  // content-addressed generation file, then summary.json is atomically
  // replaced as the single commit pointer binding that generation's
  // SHA-256/bytes. An interruption between the writes leaves the previous
  // summary describing the previous raw generation — never a stale summary
  // over newer raw rows.
  // Build one checkpoint (raw generation + summary object) for a given
  // evidence status without publishing anything. persist() publishes it
  // as the mutable pointer; finalize builds the final-status variant
  // separately so the pointer can stay provisional until the manifest
  // entry binding the final bytes is committed and verified.
  const buildCheckpoint = (status: string) => {
    const rawData = results.map((row) => JSON.stringify(row)).join("\n") + (results.length ? "\n" : "");
    const rawFile = `${runId}.${sha256Hex(rawData).slice(0, 16)}.jsonl`;
    const summary = {
      format: "velqu-warm-load-v6-goodput-accounting",
      methodologyVersion: WARM_METHODOLOGY_VERSION,
      config: { durationSec, repetitions, concurrencyLevels, requestTimeoutMs, warmupRequests, teardownGraceMs },
      // The canonical comparison record: identical object to the one the
      // manifest entry carries, so summary and manifest identity agree.
      comparisonRecord,
      environment: {
        bunVersion: Bun.version, platform: measuredEnvironment.platform, arch: measuredEnvironment.arch,
        hostname: measuredEnvironment.hostname,
        cpuModel: measuredEnvironment.cpuModel,
        logicalCores: measuredEnvironment.logicalCores,
        osType: measuredEnvironment.osType, osRelease: measuredEnvironment.osRelease,
        osVersion: measuredEnvironment.osVersion,
        subjectSha: process.env.WARM_SUBJECT_SHA?.trim() || null,
        // revisionRefExists: the ref resolves in this repo only; it does
        // not prove the artifact was built from that revision.
        revisionSemantics: "ref-exists-only",
        // Declared ref vs verified build provenance, recorded separately:
        // declared-ref-only never asserts the binary was built from the ref.
        subjectProvenance: provenance.subjectProvenance,
        buildAttestationDigest: provenance.buildAttestationDigest,
        ...revision,
      },
      candidates: candidates.map((cand) => candidateMeta.get(cand.id)),
      // valid/failed = infrastructure validity (measured + clean
      // teardown), never workload success. Workload outcomes are counted
      // separately: workloadErrorCells had request errors, of which
      // allWorkloadErrorCells had zero successes. An all-error run can
      // be infrastructure-complete; completeness/supersede use the
      // infrastructure sense only (see entryIsComplete).
      validCells: results.filter((row) => row.valid === true).length,
      failedCells: results.filter((row) => row.valid !== true).length,
      infraValidCells: results.filter((row) => row.valid === true).length,
      infraFailedCells: results.filter((row) => row.valid !== true).length,
      workloadErrorCells: results.filter((row) => (row.errors ?? 0) > 0).length,
      allWorkloadErrorCells: results.filter(
        (row) => (row.errors ?? 0) > 0 && (row.terminal?.success ?? 0) === 0,
      ).length,
      plannedCells,
      completedCells: results.length,
      partial: results.length < plannedCells,
      evidenceStatus: status,
      stoppedEarly,
      stopReason,
      generatedAt: new Date().toISOString(),
      // #1429: summary self-identifies the runtime binary it measured.
      binaryHashes: { "target/release/velqu-runtime": (() => { try { return createHash("sha256").update(readFileSync(`${ROOT}/target/release/velqu-runtime`)).digest("hex"); } catch { return "missing"; } })() },
      runId,
      seed,
      repetitions,
      randomizedCandidateOrder: true,
      durationSec,
      candidateIds: candidates.map((candidate) => candidate.id),
      routeIds: ROUTES.map((route) => route.id),
      concurrencyLevels,
      // Manifest entry is appended once, on completion, hashing the final
      // emitted raw+summary bytes; the summary itself cannot carry its own
      // entry digest. identityAvailable=false means no entry will be
      // appended (revision identity unavailable — never invented).
      evidenceManifest: { path: manifestRelative, identityAvailable: manifestIdentityAvailable },
      results,
    };
    return { rawData, rawFile, rawRelative: `benchmarks/raw/warm/${rawFile}`, summary };
  };
  const persist = () => {
    const checkpoint = buildCheckpoint(evidenceStatus);
    lastRawPath = `${outDir}/${checkpoint.rawFile}`;
    lastRawRelative = checkpoint.rawRelative;
    // raw/rawSha256/rawBytes are bound by writeCheckpoint at commit time.
    writeCheckpoint({
      summaryPath,
      rawPath: lastRawPath,
      rawRelativePath: lastRawRelative,
      rawData: checkpoint.rawData,
      summary: checkpoint.summary,
    });
    // Bound intermediate retention: each persist writes a new full-prefix
    // raw generation, so without pruning retained bytes grow quadratically
    // in cells. Keep only the generation the committed summary points at
    // plus generations finalized manifest entries reference (historical
    // evidence is never pruned). If the manifest cannot be read, retain
    // everything — pruning must never guess what history needs.
    try {
      const keep = new Set<string>([checkpoint.rawFile]);
      for (const entry of readManifestChain(manifestPath))
        for (const artifact of entry.artifacts) keep.add(artifact.path.split("/").pop()!);
      pruneCheckpointGenerations(outDir, runId, keep);
    } catch {
      /* manifest unreadable: retain all generations; finalize will surface it */
    }
  };

  // Append this run to the persisted evidence manifest, hashing the actual
  // final raw+summary bytes on disk. A rerun with the same runId supersedes
  // the current primary entry only when it is infrastructure-complete,
  // comparable (same protocol AND same measured host/toolchain), and no
  // weaker in provenance (see shouldSupersede); anything else is recorded
  // as an independent attempt (runRole="attempt", selected by the separate
  // runId+runRole fields, never by label suffix) so it can never displace
  // complete evidence from the current view. History is never overwritten.
  // Without both revision identities no entry is appended and that absence
  // is reported, not papered over with invented SHAs.
  const finalizeEvidence = () => {
    if (!manifestIdentityAvailable) {
      // Not a run failure: summary.evidenceManifest.identityAvailable=false
      // records the absence; stdout note only, stderr stays clean.
      evidenceStatus = "unvalidated-no-identity"; persist();
      console.log(
        `evidence manifest NOT appended for ${runId}: candidate/harness revision unavailable (identity is never invented)`,
      );
      return;
    }
    try { assertNoInputDrift("before manifest append"); } catch (err) { evidenceStatus = "invalid-input-drift"; persist(); throw err; }
    const label = `run:${runId}`;
    const chain = readManifestChain(manifestPath);
    const incumbent = selectIncumbent(chain, runId);
    const complete =
      !stoppedEarly && results.length === plannedCells && results.every((row) => row.valid === true);
    // Dependency-bearing Bun controls resolve live packages, so runs
    // selecting them are descoped from supersession (attempt only).
    const dependencyBearing = candidates.some((c) => c.id === "elysia2" || c.id === "lugas");
    const finalStatus = !complete ? "attempt-incomplete" : dependencyBearing ? "attempt-dependency-bearing" : "validated";
    // Publication invariant: the mutable summary.json pointer stays
    // provisional until the manifest entry binding the final bytes is
    // appended and verified (publishFinalEvidence). Persist the
    // provisional checkpoint first (raw generation + provisional
    // pointer), then build the final-status summary bytes separately —
    // never persist the final status into the pointer before commit, or
    // a stop between persist and manifest append would leave a
    // validated summary no committed entry binds.
    evidenceStatus = "provisional";
    persist();
    const finalCheckpoint = buildCheckpoint(finalStatus);
    const finalSummary = {
      ...finalCheckpoint.summary,
      raw: finalCheckpoint.rawRelative,
      rawSha256: sha256Hex(finalCheckpoint.rawData),
      rawBytes: Buffer.byteLength(finalCheckpoint.rawData),
    };
    // Immutable per-run summary for the manifest, separate from the mutable
    // summary.json checkpoint pointer: a later run (or its first partial
    // checkpoint) overwrites summary.json, and this entry must still verify
    // against the exact summary bytes it bound. Content-addressed, so a
    // rerun with identical bytes reuses the same file. Every bound
    // artifact is staged immutably under the writer lock before commit:
    // raw by the provisional persist above, attestation below, summary
    // inside publishFinalEvidence — which re-hashes all of them against
    // the candidate entry before the manifest (and any supersession of
    // the incumbent) commits, and only then publishes these exact bytes
    // as the compatibility pointer.
    const summaryBytes = JSON.stringify(finalSummary, null, 2);
    const immutableSummaryFile = `${runId}.summary.${sha256Hex(summaryBytes).slice(0, 16)}.json`;
    const immutableSummaryRelative = `benchmarks/raw/warm/${immutableSummaryFile}`;
    // Retain the verified build-attestation bytes immutably alongside the
    // evidence and bind them as an entry artifact: an offline reader must
    // be able to recheck the attestation from the archived evidence alone,
    // even after the operator's input file is removed.
    let attestationArtifact: ReturnType<typeof artifactDigestOf> | null = null;
    if (provenance.buildAttestationBytes !== null) {
      const attestationFile = `${runId}.attestation.${sha256Hex(provenance.buildAttestationBytes).slice(0, 16)}.json`;
      writeImmutableFile(`${outDir}/${attestationFile}`, provenance.buildAttestationBytes);
      attestationArtifact = artifactDigestOf(
        `benchmarks/raw/warm/${attestationFile}`,
        readFileSync(`${outDir}/${attestationFile}`),
      );
      // Cross-binding assert: the archived artifact must hash to the exact
      // buildAttestationDigest the entry records, or the entry would bind
      // a digest no retained file can reproduce.
      if (attestationArtifact.sha256 !== provenance.buildAttestationDigest)
        throw new Error(
          `archived attestation digest ${attestationArtifact.sha256} does not match buildAttestationDigest ` +
            `${provenance.buildAttestationDigest}; refusing to append a manifest entry with a broken cross-binding`,
        );
    }
    const input: EvidenceEntryInput = {
      subjectSha: revision.candidateRevision!,
      subjectProvenance: provenance.subjectProvenance,
      buildAttestationDigest: provenance.buildAttestationDigest,
      harnessSha: revision.harnessRevision!,
      fixtureDigest,
      toolchain: { bun: Bun.version },
      buildConfig: {
        candidates: candidates.map((cand) => cand.id).join(","),
        buildModes: candidates.map((cand) => `${cand.id}:${cand.buildMode}`).join(","),
        partial: String(results.length < plannedCells),
        stoppedEarly: String(stoppedEarly),
        completedCells: String(results.length),
        plannedCells: String(plannedCells),
        // failedCells kept as the legacy name for infrastructure-failed
        // cells; workload outcomes are separate and never gate complete.
        failedCells: String(results.filter((row) => row.valid !== true).length),
        infraValidCells: String(results.filter((row) => row.valid === true).length),
        infraFailedCells: String(results.filter((row) => row.valid !== true).length),
        workloadErrorCells: String(results.filter((row) => (row.errors ?? 0) > 0).length),
        allWorkloadErrorCells: String(
          results.filter((row) => (row.errors ?? 0) > 0 && (row.terminal?.success ?? 0) === 0).length,
        ),
        complete: String(complete),
      },
      runtimeFlags: [
        `durationSec=${durationSec}`,
        `repetitions=${repetitions}`,
        `concurrency=${concurrencyLevels.join(",")}`,
        `requestTimeoutMs=${requestTimeoutMs}`,
        `warmupRequests=${warmupRequests}`,
        `teardownGraceMs=${teardownGraceMs}`,
        `seed=${seed}`,
      ],
      methodologyVersion: WARM_METHODOLOGY_VERSION,
      hostIdentity,
      comparisonRecord,
      artifacts: [
        artifactDigestOf(lastRawRelative, readFileSync(lastRawPath)),
        artifactDigestOf(immutableSummaryRelative, summaryBytes),
        ...(attestationArtifact ? [attestationArtifact] : []),
      ],
      capturedAt: new Date().toISOString(),
      supersedes: null,
      label,
      runId,
      runRole: "primary",
    };
    // Only a complete, comparable, non-downgraded rerun supersedes the
    // incumbent; anything else is an independent attempt and the incumbent
    // (if any) stays in the current view. Role lives in its own field —
    // the label is identical for primary and attempt.
    if (incumbent && !dependencyBearing && shouldSupersede(incumbent, input, complete)) {
      input.supersedes = incumbent.entryDigest;
    } else if (!complete || incumbent || dependencyBearing) {
      input.runRole = "attempt";
    }
    const entry = publishFinalEvidence({
      summaryPath,
      immutableSummaryPath: `${outDir}/${immutableSummaryFile}`,
      immutableSummaryRelativePath: immutableSummaryRelative,
      immutableSummaryBytes: summaryBytes,
      manifestPath,
      input,
      verifyBaseDir: ROOT,
    });
    evidenceStatus = finalStatus;
    console.log(
      `evidence manifest ${manifestRelative}: appended ${entry.entryDigest} (tip anchor)` +
        (entry.runRole === "attempt"
          ? ` as attempt (complete=${complete}; incumbent ${incumbent ? "retained" : "none"})`
          : ""),
    );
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
        try { assertNoInputDrift(`before launching ${cand.id}`); } catch (err) { evidenceStatus = "invalid-input-drift"; persist(); throw err; }
        console.log(`  measuring ${cand.id} on ${route.id} c=${concurrency}...`);
        const res = await runWarmLoad(cand, route, concurrency, durationSec, requestTimeoutMs, warmupRequests, teardownGraceMs, privateInputs.get(cand.id));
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
  finalizeEvidence();
  console.log(`wrote ${lastRawPath}\nwrote ${summaryPath}`);
  if (stoppedEarly) process.exitCode = 1;
}

await main();
