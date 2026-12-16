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
 */

import { createHash, randomBytes } from "node:crypto";
import { closeSync, fsyncSync, openSync, renameSync, unlinkSync, writeFileSync } from "node:fs";
import { dirname } from "node:path";

export const EVIDENCE_FORMAT = "velqu-evidence-manifest-v1";

const SHA256_HEX = /^[0-9a-f]{64}$/;
const GIT_SHA = /^[0-9a-f]{40}$/;

export interface ArtifactDigest {
  path: string;
  sha256: string;
  bytes: number;
}

export interface EvidenceEntryInput {
  /** Exact commit of the measured subject. */
  subjectSha: string;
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
    prevEntryDigest: prev ? prev.entryDigest : null,
  };
  return { ...base, entryDigest: entryDigestOf(base) };
}

/** Verify chain integrity: digests, linkage, no duplicates, supersede order. */
export function validateChain(chain: readonly EvidenceEntry[]): void {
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
}

/** Entries not superseded by any later entry (the current evidence view). */
export function currentEntries(chain: readonly EvidenceEntry[]): EvidenceEntry[] {
  validateChain(chain);
  const superseded = new Set(chain.map((e) => e.supersedes).filter(Boolean));
  return chain.filter((e) => !superseded.has(e.entryDigest));
}

/**
 * Atomic file write: write to a unique sibling temp file, fsync, rename over
 * the target, fsync the directory. A crash leaves either the old file or the
 * new file, never a torn summary/manifest.
 */
export function writeFileAtomic(path: string, data: string): void {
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
