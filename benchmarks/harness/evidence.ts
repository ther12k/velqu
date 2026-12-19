/**
 * Packet 4 evidence manifest + provenance (append/supersede, never overwrite).
 *
 * A manifest entry binds one measurement run to its exact identity:
 * subject/harness SHAs, fixture digest, toolchain, build config, runtime
 * flags, methodology version, and per-artifact SHA-256 digests. Entries form
 * a hash chain: each entry carries `prevEntryDigest` (the digest of the
 * previous entry, or null for genesis) and may `supersedes` an earlier entry
 * digest. History is append-only — a corrected run supersedes, it never
 * silently overwrites or deletes the earlier entry. `validateChain` rejects
 * gaps, reordering, duplicate digests, and supersede pointers that do not
 * reference an earlier entry, so tampering with retained evidence is
 * detectable offline without trusting the writer.
 *
 * Subject provenance is recorded separately from the declared subject:
 * `subjectSha` is the declared revision ref, and `subjectProvenance` says
 * whether a build→artifact attestation actually bound the measured
 * artifact bytes to that revision ("build-attested", with the attestation
 * digest) or the ref merely resolved ("declared-ref-only", attestation
 * digest null). A declared-ref-only entry must never be read as exact
 * subject provenance.
 *
 * Scope of the guarantee, stated narrowly: a chain alone proves only the
 * internal consistency of the entries retained — a truncated tail is still
 * a valid shorter chain. Completeness requires anchoring the expected tip
 * digest out of band (`validateChain(chain, expectedTipDigest)`), e.g. the
 * tip recorded in a release note or CI log. Artifact bytes are bound by
 * digest; `verifyEntryArtifacts` re-hashes the files on disk and fails
 * closed on any mismatch.
 */

import { createHash, randomBytes } from "node:crypto";
import {
  closeSync,
  existsSync,
  readdirSync,
  fsyncSync,
  openSync,
  readFileSync,
  renameSync,
  unlinkSync,
  writeFileSync,
} from "node:fs";
import { dirname, join } from "node:path";

export const EVIDENCE_FORMAT = "velqu-evidence-manifest-v1";

const SHA256_HEX = /^[0-9a-f]{64}$/;
const GIT_SHA = /^[0-9a-f]{40}$/;

export interface ArtifactDigest {
  path: string;
  sha256: string;
  bytes: number;
}

export type SubjectProvenance = "declared-ref-only" | "build-attested";

/**
 * Role of a run entry within its runId: the "primary" entry is the run's
 * current evidence (the only role a comparable rerun may supersede); an
 * "attempt" is a partial/incomparable/downgraded rerun recorded alongside,
 * never displacing the primary. Stored as separate fields — never encoded
 * in the label — so a runId that itself ends in ":attempt" cannot collide
 * with another run's attempt entry.
 */
export type RunRole = "primary" | "attempt";

/**
 * Canonical comparison record: the flat measurement-identity map a rerun
 * must match exactly to supersede an incumbent — effective protocol inputs
 * (duration, repetitions, concurrency, request timeout, warmup count,
 * teardown grace), fixture/methodology/candidate identity, and the actual
 * measured environment (host, platform/arch, CPU, OS type/release/version,
 * toolchain). The harness builds ONE record from the config and environment
 * it actually captured and stores that same record in both the summary and
 * the manifest entry, so the supersede key can never drift from what was
 * measured. Seed/randomization and subject/harness SHAs are excluded by
 * construction (a correction may legitimately change those).
 */
export type ComparisonRecord = Record<string, string>;

export interface EvidenceEntryInput {
  /** Declared subject revision ref (see subjectProvenance for its strength). */
  subjectSha: string;
  /**
   * "build-attested" only when a recorded build→artifact attestation bound
   * the measured artifact digests to subjectSha; otherwise
   * "declared-ref-only" (the ref resolved, nothing binds the binary to it).
   */
  subjectProvenance: SubjectProvenance;
  /** SHA-256 of the attestation bytes; required iff build-attested, else null. */
  buildAttestationDigest: string | null;
  /** Exact commit of the harness that produced the measurement. */
  harnessSha: string;
  /** SHA-256 of the canonical fixture contract bytes. */
  fixtureDigest: string;
  toolchain: Record<string, string>;
  buildConfig: Record<string, string>;
  runtimeFlags: string[];
  methodologyVersion: string;
  hostIdentity: string;
  artifacts: ArtifactDigest[];
  /** ISO-8601 capture time (recorded, never used for ordering). */
  capturedAt: string;
  /** Digest of the entry this run corrects, if any. */
  supersedes?: string | null;
  /** Free-form label, e.g. "historical" for pre-freeze captures. */
  label?: string;
  /**
   * Run identity, stored separately from the label: the unrestricted run
   * ID plus its role. Both or neither; entries without them (legacy or
   * non-run evidence) are never selected as a run's incumbent.
   */
  runId?: string | null;
  runRole?: RunRole | null;
  /**
   * Canonical comparison record (see ComparisonRecord). Null/absent only
   * for legacy entries written before it existed; such entries are never
   * comparable with record-carrying reruns (the missing protocol inputs
   * cannot be proven identical), so they are preserved, not superseded.
   */
  comparisonRecord?: ComparisonRecord | null;
}

export interface EvidenceEntry extends Required<Omit<EvidenceEntryInput, "label">> {
  format: typeof EVIDENCE_FORMAT;
  label: string | null;
  prevEntryDigest: string | null;
  entryDigest: string;
}

export function sha256Hex(data: string | Uint8Array): string {
  return createHash("sha256").update(data).digest("hex");
}

/** Deterministic JSON: object keys sorted recursively, no whitespace. */
export function canonicalJson(value: unknown): string {
  if (value === null || typeof value !== "object") return JSON.stringify(value) ?? "null";
  if (Array.isArray(value)) return `[${value.map(canonicalJson).join(",")}]`;
  const entries = Object.entries(value as Record<string, unknown>)
    .filter(([, v]) => v !== undefined)
    .sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0));
  return `{${entries.map(([k, v]) => `${JSON.stringify(k)}:${canonicalJson(v)}`).join(",")}}`;
}

function fail(msg: string): never {
  throw new Error(`evidence: ${msg}`);
}

function checkRecord(name: string, rec: Record<string, string>): void {
  if (typeof rec !== "object" || rec === null || Array.isArray(rec)) fail(`${name} must be an object`);
  for (const [k, v] of Object.entries(rec)) {
    if (!k || typeof v !== "string" || !v) fail(`${name}.${k} must be a non-empty string`);
  }
}

export function validateEntryInput(input: EvidenceEntryInput): void {
  if (!GIT_SHA.test(input.subjectSha)) fail("subjectSha must be a full 40-hex git SHA");
  if (input.subjectProvenance !== "declared-ref-only" && input.subjectProvenance !== "build-attested")
    fail("subjectProvenance must be declared-ref-only or build-attested");
  if (input.subjectProvenance === "build-attested") {
    if (!input.buildAttestationDigest || !SHA256_HEX.test(input.buildAttestationDigest))
      fail("build-attested subject requires a buildAttestationDigest (sha256 hex)");
  } else if (input.buildAttestationDigest !== null) {
    fail("declared-ref-only subject must carry buildAttestationDigest=null (no attestation, no exact claim)");
  }
  if (!GIT_SHA.test(input.harnessSha)) fail("harnessSha must be a full 40-hex git SHA");
  if (!SHA256_HEX.test(input.fixtureDigest)) fail("fixtureDigest must be sha256 hex");
  checkRecord("toolchain", input.toolchain);
  if (Object.keys(input.toolchain).length === 0) fail("toolchain must not be empty");
  checkRecord("buildConfig", input.buildConfig);
  if (!Array.isArray(input.runtimeFlags) || input.runtimeFlags.some((f) => typeof f !== "string" || !f))
    fail("runtimeFlags must be non-empty strings");
  if (!input.methodologyVersion) fail("methodologyVersion required");
  if (!input.hostIdentity) fail("hostIdentity required");
  if (!input.capturedAt || Number.isNaN(Date.parse(input.capturedAt))) fail("capturedAt must be ISO-8601");
  if (!Array.isArray(input.artifacts) || input.artifacts.length === 0) fail("at least one artifact required");
  const paths = new Set<string>();
  for (const a of input.artifacts) {
    if (!a.path || paths.has(a.path)) fail(`duplicate or empty artifact path: ${a.path}`);
    paths.add(a.path);
    if (!SHA256_HEX.test(a.sha256)) fail(`artifact ${a.path} sha256 must be hex`);
    if (!Number.isSafeInteger(a.bytes) || a.bytes < 0) fail(`artifact ${a.path} bytes invalid`);
  }
  if (input.supersedes != null && !SHA256_HEX.test(input.supersedes)) fail("supersedes must be an entry digest");
  // Run identity is a pair: an ID without a role (or vice versa) would
  // reintroduce label-suffix guessing, so it is rejected whole.
  const hasRunId = input.runId != null;
  const hasRunRole = input.runRole != null;
  if (hasRunId !== hasRunRole) fail("runId and runRole must be recorded together or not at all");
  if (hasRunId && (typeof input.runId !== "string" || !input.runId)) fail("runId must be a non-empty string");
  if (hasRunRole && input.runRole !== "primary" && input.runRole !== "attempt")
    fail("runRole must be primary or attempt");
  if (input.comparisonRecord != null) {
    checkRecord("comparisonRecord", input.comparisonRecord);
    if (Object.keys(input.comparisonRecord).length === 0)
      fail("comparisonRecord must not be empty (omit it for legacy entries)");
  }
}

function entryDigestOf(entry: Omit<EvidenceEntry, "entryDigest">): string {
  return sha256Hex(canonicalJson(entry));
}

/** Append one entry to a chain (pure: returns the new entry, mutates nothing). */
export function appendEntry(chain: readonly EvidenceEntry[], input: EvidenceEntryInput): EvidenceEntry {
  validateEntryInput(input);
  validateChain(chain);
  const prev = chain.length ? chain[chain.length - 1] : null;
  if (input.supersedes != null && !chain.some((e) => e.entryDigest === input.supersedes))
    fail("supersedes must reference an earlier entry in the chain");
  const base: Omit<EvidenceEntry, "entryDigest"> = {
    format: EVIDENCE_FORMAT,
    subjectSha: input.subjectSha,
    subjectProvenance: input.subjectProvenance,
    buildAttestationDigest: input.buildAttestationDigest,
    harnessSha: input.harnessSha,
    fixtureDigest: input.fixtureDigest,
    toolchain: { ...input.toolchain },
    buildConfig: { ...input.buildConfig },
    runtimeFlags: [...input.runtimeFlags],
    methodologyVersion: input.methodologyVersion,
    hostIdentity: input.hostIdentity,
    artifacts: input.artifacts.map((a) => ({ ...a })).sort((a, b) => (a.path < b.path ? -1 : 1)),
    capturedAt: input.capturedAt,
    supersedes: input.supersedes ?? null,
    label: input.label ?? null,
    runId: input.runId ?? null,
    runRole: input.runRole ?? null,
    comparisonRecord: input.comparisonRecord ? { ...input.comparisonRecord } : null,
    prevEntryDigest: prev ? prev.entryDigest : null,
  };
  return { ...base, entryDigest: entryDigestOf(base) };
}

/** Digest record for actual emitted bytes (never invented metadata). */
export function artifactDigestOf(path: string, data: string | Uint8Array): ArtifactDigest {
  return {
    path,
    sha256: sha256Hex(data),
    bytes: typeof data === "string" ? Buffer.byteLength(data) : data.byteLength,
  };
}

/**
 * Verify chain integrity: digests, linkage, no duplicates, supersede order.
 * When `expectedTipDigest` is given it anchors completeness: a truncated
 * or extended chain whose tip differs is rejected.
 */
export function validateChain(chain: readonly EvidenceEntry[], expectedTipDigest?: string): void {
  const seen = new Set<string>();
  let prevDigest: string | null = null;
  for (const [i, entry] of chain.entries()) {
    if (entry.format !== EVIDENCE_FORMAT) fail(`entry ${i} format mismatch`);
    validateEntryInput(entry);
    if (entry.prevEntryDigest !== prevDigest) fail(`entry ${i} prevEntryDigest linkage broken`);
    const { entryDigest, ...rest } = entry;
    if (entryDigestOf(rest) !== entryDigest) fail(`entry ${i} digest mismatch (tampered or reordered)`);
    if (seen.has(entryDigest)) fail(`entry ${i} duplicate digest`);
    if (entry.supersedes != null && !seen.has(entry.supersedes))
      fail(`entry ${i} supersedes does not reference an earlier entry`);
    seen.add(entryDigest);
    prevDigest = entryDigest;
  }
  if (expectedTipDigest !== undefined && prevDigest !== expectedTipDigest)
    fail(`chain tip ${prevDigest ?? "null"} does not match anchored tip ${expectedTipDigest} (truncated or extended)`);
}

/** Entries not superseded by any later entry (the current evidence view). */
export function currentEntries(chain: readonly EvidenceEntry[]): EvidenceEntry[] {
  validateChain(chain);
  const superseded = new Set(chain.map((e) => e.supersedes).filter(Boolean));
  return chain.filter((e) => !superseded.has(e.entryDigest));
}

const PROVENANCE_RANK: Record<SubjectProvenance, number> = {
  "declared-ref-only": 0,
  "build-attested": 1,
};

/**
 * Whether an entry records an infrastructure-complete run: every planned
 * cell was measured and torn down cleanly, none infrastructure-failed,
 * not stopped early. This is deliberately NOT a workload-success claim:
 * a cell whose requests all errored (workloadErrorCells, recorded
 * separately) is still complete terminal evidence — the errors are the
 * measurement. Supersede eligibility uses this infrastructure sense only.
 * Entries written before the cell counts were recorded fall back to the
 * partial/stoppedEarly flags alone.
 */
export function entryIsComplete(entry: EvidenceEntry): boolean {
  const cfg = entry.buildConfig;
  if (cfg.partial !== "false" || cfg.stoppedEarly !== "false") return false;
  // failedCells is the legacy name for infrastructure-failed cells.
  const infraFailed = cfg.infraFailedCells ?? cfg.failedCells;
  if (cfg.completedCells !== undefined || cfg.plannedCells !== undefined || infraFailed !== undefined)
    return cfg.completedCells === cfg.plannedCells && infraFailed === "0";
  return true;
}

/**
 * Measurement-identity key for supersede comparability. When the entry
 * carries a canonical comparisonRecord, that record IS the identity: it
 * binds every effective protocol input (timeout, warmup, teardown grace,
 * duration, repetitions, concurrency) and the actual measured environment
 * (host, CPU, OS type/release/version, toolchain), so changing any one of
 * them under the same run ID produces different evidence that is preserved
 * alongside the incumbent (as an attempt), never a silent supersede.
 * Changing environment therefore never supersedes; retiring evidence from
 * an old environment is an explicit operator decision outside this
 * contract. Legacy entries without a record fall back to the older
 * field-derived key under a distinct marker, so a legacy incumbent and a
 * record-carrying rerun are never comparable — the legacy protocol inputs
 * were not recorded and cannot be proven identical. The seed is
 * randomization, not protocol, so it is excluded; subject/harness SHAs
 * are what a correction may legitimately change, so they are excluded too.
 */
export function comparableKeyOf(parts: {
  methodologyVersion: string;
  fixtureDigest: string;
  buildConfig: Record<string, string>;
  runtimeFlags: string[];
  hostIdentity: string;
  toolchain: Record<string, string>;
  comparisonRecord?: ComparisonRecord | null;
}): string {
  if (parts.comparisonRecord != null)
    return canonicalJson({ comparisonRecord: parts.comparisonRecord });
  return canonicalJson({
    legacyComparison: true,
    methodologyVersion: parts.methodologyVersion,
    fixtureDigest: parts.fixtureDigest,
    candidates: parts.buildConfig.candidates ?? null,
    buildModes: parts.buildConfig.buildModes ?? null,
    runtimeFlags: parts.runtimeFlags.filter((f) => !f.startsWith("seed=")).sort(),
    hostIdentity: parts.hostIdentity,
    toolchain: parts.toolchain,
  });
}

/**
 * Comparison-identity fields binding every NON-subject control candidate:
 * its artifact/pack digests and dependency lockfile digests. A rerun whose
 * control baseline drifted (reference executable rebuilt, baseline
 * lockfile updated) is different evidence and must be preserved as an
 * attempt, never supersede the primary. The subject candidate is excluded
 * by construction: a subject correction legitimately changes its artifact,
 * and that path must stay supersede-eligible. Missing digests are recorded
 * as "missing", never omitted, so present-vs-absent also differs.
 */
export function controlIdentityRecord(
  candidates: ReadonlyArray<{
    id: string;
    artifactSha256: string | null;
    packSha256: string | null;
    lockfiles: ReadonlyArray<{ path: string; sha256: string | null }>;
  }>,
  subjectId: string,
): ComparisonRecord {
  const record: ComparisonRecord = {};
  for (const cand of candidates) {
    if (cand.id === subjectId) continue;
    record[`control:${cand.id}:artifactSha256`] = cand.artifactSha256 ?? "missing";
    record[`control:${cand.id}:packSha256`] = cand.packSha256 ?? "none";
    for (const lock of cand.lockfiles)
      record[`control:${cand.id}:lockfile:${lock.path}`] = lock.sha256 ?? "missing";
  }
  return record;
}

/**
 * Drift between startup-captured candidate identity and a later recheck.
 * Identity captured once does not bind launches from mutable checkout
 * paths: a parallel build replacing a reference binary or pack mid-run
 * would otherwise publish stale digests as a complete superseding run.
 * Any drift must fail closed (no qualified/superseding entry).
 */
export function candidateIdentityDrift(
  startup: ReadonlyArray<{
    id: string;
    artifactSha256: string | null;
    packSha256: string | null;
    lockfiles: ReadonlyArray<{ path: string; sha256: string | null }>;
  }>,
  current: ReadonlyArray<{
    id: string;
    artifactSha256: string | null;
    packSha256: string | null;
    lockfiles: ReadonlyArray<{ path: string; sha256: string | null }>;
  }>,
): string[] {
  const drift: string[] = [];
  const byId = new Map(current.map((c) => [c.id, c]));
  for (const start of startup) {
    const now = byId.get(start.id);
    if (!now) {
      drift.push(`${start.id}: candidate missing at recheck`);
      continue;
    }
    if (now.artifactSha256 !== start.artifactSha256) drift.push(`${start.id}: artifact digest changed mid-run`);
    if (now.packSha256 !== start.packSha256) drift.push(`${start.id}: pack digest changed mid-run`);
    const locks = new Map(now.lockfiles.map((l) => [l.path, l.sha256]));
    for (const lock of start.lockfiles)
      if (locks.get(lock.path) !== lock.sha256) drift.push(`${start.id}: lockfile ${lock.path} changed mid-run`);
    for (const lock of now.lockfiles)
      if (!start.lockfiles.some((l) => l.path === lock.path)) drift.push(`${start.id}: lockfile ${lock.path} added mid-run`);
  }
  for (const now of current)
    if (!startup.some((c) => c.id === now.id)) drift.push(`${now.id}: candidate added mid-run`);
  return drift;
}

/**
 * The current primary entry for a run, selected by the separate runId +
 * runRole fields — never by label, so a runId ending in ":attempt" and
 * another run's attempt entry cannot be confused. Attempt entries and
 * legacy label-only entries are never incumbents.
 */
export function selectIncumbent(chain: readonly EvidenceEntry[], runId: string): EvidenceEntry | null {
  return (
    currentEntries(chain)
      .filter((entry) => entry.runId === runId && entry.runRole === "primary")
      .at(-1) ?? null
  );
}

/**
 * A rerun may supersede the current entry for its run only when it is
 * itself complete, comparable (same measurement identity), and no weaker
 * in subject provenance. Anything else — partial/stopped-early, different
 * protocol, or a provenance downgrade such as build-attested →
 * declared-ref-only — is recorded as an independent attempt and must not
 * displace the complete evidence from the current view.
 */
export function shouldSupersede(
  prior: EvidenceEntry,
  next: EvidenceEntryInput,
  nextComplete: boolean,
): boolean {
  if (!nextComplete) return false;
  if (PROVENANCE_RANK[next.subjectProvenance] < PROVENANCE_RANK[prior.subjectProvenance]) return false;
  return comparableKeyOf(prior) === comparableKeyOf(next);
}

/**
 * Atomic file write: write to a unique sibling temp file, fsync, rename over
 * the target, fsync the directory. A crash leaves either the old file or the
 * new file, never a torn summary/manifest.
 */
export function writeFileAtomic(path: string, data: string | Uint8Array): void {
  const tmp = `${path}.tmp-${process.pid}-${randomBytes(6).toString("hex")}`;
  try {
    writeFileSync(tmp, data, { flag: "wx" });
    const fd = openSync(tmp, "r");
    try {
      fsyncSync(fd);
    } finally {
      closeSync(fd);
    }
    renameSync(tmp, path);
    const dirFd = openSync(dirname(path) || ".", "r");
    try {
      fsyncSync(dirFd);
    } finally {
      closeSync(dirFd);
    }
  } catch (err) {
    try {
      unlinkSync(tmp);
    } catch {
      /* temp already renamed or never created */
    }
    throw err;
  }
}

/**
 * Persisted manifest: `{ format, tip, entries }` JSON, replaced atomically
 * on each append. The stored `tip` must match the last entry, so a file
 * whose entries were truncated without updating the tip is rejected on
 * read; anchoring that tip out of band is still the completeness proof.
 */
export function readManifestChain(path: string): EvidenceEntry[] {
  if (!existsSync(path)) return [];
  let parsed: unknown;
  try {
    parsed = JSON.parse(readFileSync(path, "utf8"));
  } catch {
    fail(`manifest ${path} is not valid JSON`);
  }
  const doc = parsed as { format?: unknown; tip?: unknown; entries?: unknown };
  if (doc?.format !== EVIDENCE_FORMAT || !Array.isArray(doc.entries))
    fail(`manifest ${path} has unexpected shape`);
  const entries = doc.entries as EvidenceEntry[];
  validateChain(entries);
  const tip = entries.length ? entries[entries.length - 1].entryDigest : null;
  if (doc.tip !== tip) fail(`manifest ${path} tip does not match last entry (truncated or tampered)`);
  return entries;
}

/**
 * Single-writer lock for one evidence output directory. Two harness
 * invocations sharing an output dir must never interleave checkpoint
 * persists and manifest appends — that could bind one run's raw
 * generation to another run's summary in a single manifest entry. The
 * lock is an exclusively-created file carrying a random token; a second
 * acquirer is refused deterministically (never queued, never stealing),
 * and release only unlinks the file if the token still matches, so a
 * crashed holder's stale lock is an explicit operator decision to clear,
 * not silently taken over.
 */
export function acquireEvidenceWriterLock(
  outDir: string,
  ownerLabel: string,
): { lockPath: string; release: () => void } {
  const lockPath = join(outDir, ".evidence-writer.lock");
  const token = randomBytes(16).toString("hex");
  let fd: number;
  try {
    fd = openSync(lockPath, "wx");
  } catch (err) {
    if ((err as NodeJS.ErrnoException).code === "EEXIST") {
      let holder = "unknown holder";
      try {
        holder = readFileSync(lockPath, "utf8").trim().slice(0, 200);
      } catch {
        /* holder unreadable; refusal still stands */
      }
      fail(
        `evidence output ${outDir} already has a writer (${holder}); refusing a second concurrent writer — ` +
          `wait for it to finish, or clear ${lockPath} only if that process is provably dead`,
      );
    }
    throw err;
  }
  try {
    writeFileSync(fd, JSON.stringify({ pid: process.pid, owner: ownerLabel, token, acquiredAt: new Date().toISOString() }) + "\n");
    fsyncSync(fd);
  } catch (err) {
    // Initialization failed after exclusive creation: remove the lock this
    // attempt created so a resolved I/O issue does not leave a stale lock.
    try {
      unlinkSync(lockPath);
    } catch {
      /* best effort; original error below is the one that matters */
    }
    throw err;
  } finally {
    closeSync(fd);
  }
  let released = false;
  return {
    lockPath,
    release: () => {
      if (released) return;
      released = true;
      try {
        const current = JSON.parse(readFileSync(lockPath, "utf8")) as { token?: unknown };
        if (current.token === token) unlinkSync(lockPath);
      } catch {
        /* lock already gone or replaced; never unlink another writer's lock */
      }
    },
  };
}

/**
 * Append one entry to the persisted manifest and return it.
 * Caller must hold acquireEvidenceWriterLock for the output directory:
 * append is read-modify-write and is only safe under that single writer.
 */
export function appendManifestEntry(path: string, input: EvidenceEntryInput): EvidenceEntry {
  const chain = readManifestChain(path);
  const entry = appendEntry(chain, input);
  writeManifestChain(path, [...chain, entry]);
  return entry;
}

/** Atomically persist a whole validated chain as the manifest document. */
function writeManifestChain(path: string, entries: readonly EvidenceEntry[]): void {
  validateChain(entries);
  const tip = entries.length ? entries[entries.length - 1].entryDigest : null;
  writeFileAtomic(path, JSON.stringify({ format: EVIDENCE_FORMAT, tip, entries }, null, 2) + "\n");
}

/**
 * Re-hash every artifact an entry binds, resolved against `baseDir`.
 * Fails closed: missing file, byte-count drift, or digest mismatch all
 * throw instead of returning a partial verdict.
 */
export function verifyEntryArtifacts(entry: EvidenceEntry, baseDir: string): void {
  for (const artifact of entry.artifacts) {
    let data: Buffer;
    try {
      data = readFileSync(join(baseDir, artifact.path));
    } catch {
      fail(`artifact ${artifact.path} missing under ${baseDir}`);
    }
    const actual = artifactDigestOf(artifact.path, data!);
    if (actual.bytes !== artifact.bytes || actual.sha256 !== artifact.sha256)
      fail(
        `artifact ${artifact.path} digest mismatch: entry binds sha256=${artifact.sha256} bytes=${artifact.bytes}, ` +
          `disk has sha256=${actual.sha256} bytes=${actual.bytes}`,
      );
  }
}

// ------------------------------------------------------- coherent checkpoint

export interface CheckpointSummary {
  /** Repo-relative path of the generation-matched raw artifact. */
  raw: string;
  rawSha256: string;
  rawBytes: number;
  [key: string]: unknown;
}

/**
 * Write an immutable content-addressed file: if it already exists its bytes
 * must match exactly, otherwise it is created atomically. Used for raw
 * generations and per-run summaries bound by manifest entries, so later
 * runs/checkpoints can never overwrite bytes an entry hashes.
 */
export function writeImmutableFile(path: string, data: string | Uint8Array): void {
  if (existsSync(path)) {
    const existing = readFileSync(path);
    const incoming = typeof data === "string" ? Buffer.from(data) : Buffer.from(data);
    if (!existing.equals(incoming))
      fail(`immutable file ${path} already exists with different bytes`);
    return;
  }
  writeFileAtomic(path, data);
}

/**
 * Bound intermediate checkpoint retention: delete this run's raw generation
 * files (`<runId>.<16hex>.jsonl`) except the basenames in `keep` (the
 * generation the current summary points at plus every generation a
 * finalized manifest entry references). Without this, persisting a full
 * JSONL prefix per cell retains quadratic bytes. Other runs' files and
 * non-generation files are never touched. Returns deleted basenames.
 */
export function pruneCheckpointGenerations(
  outDir: string,
  runId: string,
  keep: ReadonlySet<string>,
): string[] {
  const prefix = `${runId}.`;
  const deleted: string[] = [];
  for (const name of readdirSync(outDir)) {
    if (!name.startsWith(prefix) || !name.endsWith(".jsonl") || keep.has(name)) continue;
    const middle = name.slice(prefix.length, -".jsonl".length);
    if (!/^[0-9a-f]{16}$/.test(middle)) continue;
    unlinkSync(join(outDir, name));
    deleted.push(name);
  }
  return deleted.sort();
}

/**
 * Commit a raw+summary pair as one coherent checkpoint.
 *
 * The raw artifact is written first to its (content-addressed, immutable)
 * path; the summary — carrying the raw path, SHA-256, and byte count — is
 * then replaced atomically as the single commit pointer. A stop or write
 * error between the two writes leaves the previous summary pointing at the
 * previous immutable raw generation, never a summary referencing raw rows
 * it does not describe. An unreferenced newer raw file may remain; it is
 * inert. `afterRawWrite` is a test seam for that interruption window.
 */
export function writeCheckpoint(opts: {
  summaryPath: string;
  rawPath: string;
  rawRelativePath: string;
  rawData: string;
  summary: Record<string, unknown>;
  afterRawWrite?: () => void;
}): CheckpointSummary {
  const digest = artifactDigestOf(opts.rawRelativePath, opts.rawData);
  writeImmutableFile(opts.rawPath, opts.rawData);
  opts.afterRawWrite?.();
  const committed: CheckpointSummary = {
    ...opts.summary,
    raw: opts.rawRelativePath,
    rawSha256: digest.sha256,
    rawBytes: digest.bytes,
  };
  writeFileAtomic(opts.summaryPath, JSON.stringify(committed, null, 2));
  return committed;
}

/**
 * Read a checkpoint summary and verify it against the raw artifact it
 * points at. Fails closed on a missing/malformed digest binding or any
 * raw byte drift, so a stale summary can never silently describe a
 * different raw generation.
 */
export function readCheckpoint(summaryPath: string, baseDir: string): CheckpointSummary {
  let parsed: unknown;
  try {
    parsed = JSON.parse(readFileSync(summaryPath, "utf8"));
  } catch {
    fail(`checkpoint summary ${summaryPath} is not valid JSON`);
  }
  const summary = parsed as CheckpointSummary;
  if (
    typeof summary?.raw !== "string" ||
    !summary.raw ||
    typeof summary.rawSha256 !== "string" ||
    !SHA256_HEX.test(summary.rawSha256) ||
    !Number.isSafeInteger(summary.rawBytes) ||
    summary.rawBytes < 0
  )
    fail(`checkpoint summary ${summaryPath} lacks a valid raw digest binding`);
  let data: Buffer;
  try {
    data = readFileSync(join(baseDir, summary.raw));
  } catch {
    fail(`checkpoint raw artifact ${summary.raw} missing under ${baseDir}`);
  }
  const actual = artifactDigestOf(summary.raw, data!);
  if (actual.sha256 !== summary.rawSha256 || actual.bytes !== summary.rawBytes)
    fail(
      `checkpoint raw digest mismatch: summary binds sha256=${summary.rawSha256} bytes=${summary.rawBytes}, ` +
        `disk has sha256=${actual.sha256} bytes=${actual.bytes}`,
    );
  return summary;
}

/**
 * Publish finalized evidence without ever exposing a final-status summary
 * that no committed manifest entry binds.
 *
 * Order is the invariant:
 *   1. final summary bytes go to their separate immutable file (the
 *      caller stages every other bound artifact — raw, attestation —
 *      immutably before calling, under the same writer lock);
 *   2. the candidate entry is built against the current chain and
 *      EVERY artifact it binds is re-hashed from disk;
 *   3. only a fully verified candidate is committed to the manifest —
 *      a superseding entry never becomes current before its artifacts
 *      verify, so a missing/mismatched artifact leaves the manifest
 *      bytes and the incumbent entry exactly as they were;
 *   4. the committed entry is re-read and re-verified, and only then is
 *      the mutable compatibility pointer (summary.json) atomically
 *      replaced with the final bytes.
 * Until step 4 the pointer keeps whatever provisional checkpoint the
 * caller last persisted, so a stop or failure at any earlier step leaves
 * no validated/final summary visible without a committed manifest entry.
 * The immutable final file may remain unreferenced; it is inert.
 * `afterImmutableWrite` is a test seam for the pre-commit window.
 * Caller must hold acquireEvidenceWriterLock for the output directory.
 */
export function publishFinalEvidence(opts: {
  /** Mutable compatibility pointer, published last. */
  summaryPath: string;
  immutableSummaryPath: string;
  /** Repo-relative path the manifest entry binds for the immutable summary. */
  immutableSummaryRelativePath: string;
  immutableSummaryBytes: string;
  manifestPath: string;
  input: EvidenceEntryInput;
  /** Base dir bound artifact paths resolve against, for verification. */
  verifyBaseDir: string;
  afterImmutableWrite?: () => void;
}): EvidenceEntry {
  // The entry must bind the exact final bytes being published; refuse
  // before any write if the caller's digest disagrees with them.
  const bound = opts.input.artifacts.find((a) => a.path === opts.immutableSummaryRelativePath);
  const actual = artifactDigestOf(opts.immutableSummaryRelativePath, opts.immutableSummaryBytes);
  if (!bound || bound.sha256 !== actual.sha256 || bound.bytes !== actual.bytes)
    fail(
      `manifest entry does not bind the final summary bytes at ${opts.immutableSummaryRelativePath} ` +
        `(entry binds ${bound ? `${bound.sha256}/${bound.bytes}` : "nothing"}, final bytes hash ${actual.sha256}/${actual.bytes}); ` +
        `refusing to publish a final summary no committed entry can verify`,
    );
  writeImmutableFile(opts.immutableSummaryPath, opts.immutableSummaryBytes);
  opts.afterImmutableWrite?.();
  // Verify before commit, not after: build the candidate against the
  // current chain and re-hash every artifact it binds (summary, raw,
  // attestation) while the manifest still names the incumbent current.
  // A missing or mismatched artifact throws here, before any manifest
  // write, so supersession can never displace the incumbent with an
  // entry whose evidence does not verify. The writer lock the caller
  // holds makes the chain read here the chain committed below.
  const chainBefore = readManifestChain(opts.manifestPath);
  const entry = appendEntry(chainBefore, opts.input);
  verifyEntryArtifacts(entry, opts.verifyBaseDir);
  // Commit exactly the verified candidate. Re-read first and refuse if
  // the chain moved despite the lock (tip identifies the whole chain:
  // each entry digest covers its predecessor), rather than committing
  // a candidate verified against a different incumbent.
  const chainNow = readManifestChain(opts.manifestPath);
  const tipBefore = chainBefore.length ? chainBefore[chainBefore.length - 1].entryDigest : null;
  const tipNow = chainNow.length ? chainNow[chainNow.length - 1].entryDigest : null;
  if (chainNow.length !== chainBefore.length || tipNow !== tipBefore)
    fail(
      `manifest chain changed under the writer lock (tip ${tipBefore ?? "null"} -> ${tipNow ?? "null"}); ` +
        `refusing to commit a candidate verified against a different chain`,
    );
  writeManifestChain(opts.manifestPath, [...chainBefore, entry]);
  // Verify the commit, not the intent: the entry must be present in the
  // re-read chain and every artifact it binds must re-hash to its digest
  // before the pointer may carry the final status.
  const chain = readManifestChain(opts.manifestPath);
  if (!chain.some((e) => e.entryDigest === entry.entryDigest))
    fail(`manifest entry ${entry.entryDigest} missing after append; refusing to publish final summary`);
  verifyEntryArtifacts(entry, opts.verifyBaseDir);
  writeFileAtomic(opts.summaryPath, opts.immutableSummaryBytes);
  return entry;
}
