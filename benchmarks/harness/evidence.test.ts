import { describe, expect, test } from "bun:test";
import { existsSync, mkdtempSync, readFileSync, readdirSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import {
  acquireEvidenceWriterLock,
  appendEntry,
  appendManifestEntry,
  artifactDigestOf,
  candidateIdentityDrift,
  controlIdentityRecord,
  currentEntries,
  entryIsComplete,
  pruneCheckpointGenerations,
  publishFinalEvidence,
  readCheckpoint,
  readManifestChain,
  selectIncumbent,
  sha256Hex,
  shouldSupersede,
  validateChain,
  verifyEntryArtifacts,
  writeCheckpoint,
  writeImmutableFile,
  writeFileAtomic,
  type EvidenceEntryInput,
} from "./evidence";
import { SeededStore, generateSeedRows, seedDigest, summarizeUiE2e } from "./ui-dbwait";

const input = (over: Partial<EvidenceEntryInput> = {}): EvidenceEntryInput => ({
  subjectSha: "a".repeat(40),
  subjectProvenance: "declared-ref-only",
  buildAttestationDigest: null,
  harnessSha: "b".repeat(40),
  fixtureDigest: sha256Hex("fixture"),
  toolchain: { bun: "1.4.0", rustc: "1.96.0" },
  buildConfig: { profile: "release" },
  runtimeFlags: ["--workers=4"],
  methodologyVersion: "warm-v6-goodput-accounting",
  hostIdentity: "epyc-host-1",
  artifacts: [{ path: "raw/warm.jsonl", sha256: sha256Hex("raw"), bytes: 3 }],
  capturedAt: "2026-12-16T00:00:00.000Z",
  ...over,
});

describe("evidence manifest chain", () => {
  test("append + supersede keeps history, current view excludes superseded", () => {
    const e1 = appendEntry([], input({ label: "historical" }));
    const e2 = appendEntry([e1], input({ supersedes: e1.entryDigest, capturedAt: "2026-12-16T01:00:00.000Z" }));
    expect(e2.prevEntryDigest).toBe(e1.entryDigest);
    expect(currentEntries([e1, e2]).map((e) => e.entryDigest)).toEqual([e2.entryDigest]);
    validateChain([e1, e2]);
  });

  test("tampered entry, reorder, and dangling supersedes are rejected", () => {
    const e1 = appendEntry([], input());
    const e2 = appendEntry([e1], input({ capturedAt: "2026-12-16T01:00:00.000Z" }));
    expect(() => validateChain([{ ...e1, hostIdentity: "other" }, e2])).toThrow(/digest mismatch/);
    expect(() => validateChain([e2, e1])).toThrow(/linkage/);
    expect(() => appendEntry([e1], input({ supersedes: sha256Hex("nope") }))).toThrow(/earlier entry/);
    expect(() => appendEntry([], input({ subjectSha: "abc" }))).toThrow(/subjectSha/);
    // Provenance strength is explicit: exact claim requires attestation
    // digest, declared-ref-only must not carry one.
    expect(() => appendEntry([], input({ subjectProvenance: "build-attested" }))).toThrow(/buildAttestationDigest/);
    expect(() =>
      appendEntry([], input({ buildAttestationDigest: sha256Hex("attestation") })),
    ).toThrow(/declared-ref-only/);
    const attested = appendEntry(
      [],
      input({ subjectProvenance: "build-attested", buildAttestationDigest: sha256Hex("attestation") }),
    );
    expect(attested.subjectProvenance).toBe("build-attested");
    expect(() =>
      appendEntry([], input({ artifacts: [{ path: "x", sha256: "zz", bytes: 1 }] })),
    ).toThrow(/sha256/);
  });

  test("only complete comparable non-downgraded rerun may supersede", () => {
    const cfg = {
      candidates: "velqu",
      buildModes: "velqu:release",
      partial: "false",
      stoppedEarly: "false",
      completedCells: "4",
      plannedCells: "4",
      failedCells: "0",
      complete: "true",
    };
    const flags = ["durationSec=1", "repetitions=1", "concurrency=1", "seed=42"];
    const attested = {
      subjectProvenance: "build-attested" as const,
      buildAttestationDigest: sha256Hex("attestation"),
      buildConfig: cfg,
      runtimeFlags: flags,
    };
    const incumbent = appendEntry([], input({ label: "run:x", ...attested }));
    expect(entryIsComplete(incumbent)).toBe(true);
    // Complete, comparable, equal provenance (seed may differ): supersedes.
    expect(
      shouldSupersede(incumbent, input({ ...attested, runtimeFlags: [...flags.slice(0, 3), "seed=7"] }), true),
    ).toBe(true);
    // Partial / stopped-early rerun: independent attempt, never supersedes.
    expect(shouldSupersede(incumbent, input({ ...attested }), false)).toBe(false);
    // Provenance downgrade build-attested -> declared-ref-only: no.
    expect(
      shouldSupersede(incumbent, input({ buildConfig: cfg, runtimeFlags: flags }), true),
    ).toBe(false);
    // Different protocol (duration) is not comparable: no.
    expect(
      shouldSupersede(
        incumbent,
        input({ ...attested, runtimeFlags: ["durationSec=10", ...flags.slice(1)] }),
        true,
      ),
    ).toBe(false);
    // Upgrade declared -> attested, complete comparable: yes.
    const declared = appendEntry([], input({ label: "run:y", buildConfig: cfg, runtimeFlags: flags }));
    expect(shouldSupersede(declared, input({ ...attested }), true)).toBe(true);
    // Same protocol on a different measured host is different evidence:
    // it must not hide the incumbent from the current view.
    expect(
      shouldSupersede(incumbent, input({ ...attested, hostIdentity: "other-host linux/x64 Other CPU" }), true),
    ).toBe(false);
    // Same host, different toolchain (Bun version): likewise preserved
    // separately, never a silent supersede.
    expect(
      shouldSupersede(
        incumbent,
        input({ ...attested, toolchain: { bun: "1.4.4", rustc: "1.96.0" } }),
        true,
      ),
    ).toBe(false);
    // All-error workload, infrastructure-clean: still complete terminal
    // evidence, and supersede eligibility is unaffected by request errors.
    const allError = appendEntry(
      [],
      input({
        buildConfig: {
          ...cfg,
          infraValidCells: "4",
          infraFailedCells: "0",
          workloadErrorCells: "4",
          allWorkloadErrorCells: "4",
        },
        runtimeFlags: flags,
      }),
    );
    expect(entryIsComplete(allError)).toBe(true);
    expect(shouldSupersede(allError, input({ ...attested }), true)).toBe(true);
    // Completeness reads the recorded counts, not just the flags.
    const partial = appendEntry(
      [],
      input({ buildConfig: { ...cfg, partial: "true", completedCells: "2" }, runtimeFlags: flags }),
    );
    expect(entryIsComplete(partial)).toBe(false);
    const failedCell = appendEntry(
      [],
      input({ buildConfig: { ...cfg, failedCells: "1" }, runtimeFlags: flags }),
    );
    expect(entryIsComplete(failedCell)).toBe(false);

    // Canonical comparison record: the supersede identity. One-at-a-time
    // mutations of the effective protocol inputs and OS identity must each
    // keep the old primary (recorded as attempt, never superseding).
    const record = {
      methodologyVersion: "warm-v6-goodput-accounting",
      fixtureDigest: sha256Hex("fixture"),
      candidates: "velqu",
      buildModes: "velqu:release",
      durationSec: "1",
      repetitions: "1",
      concurrencyLevels: "1",
      requestTimeoutMs: "5000",
      warmupRequests: "100",
      teardownGraceMs: "5000",
      hostname: "epyc-host-1",
      platform: "linux",
      arch: "x64",
      cpuModel: "AMD EPYC",
      logicalCores: "8",
      osType: "Linux",
      osRelease: "6.8.0-1",
      osVersion: "#1 SMP",
      toolchainBun: "1.4.0",
    };
    const recorded = appendEntry([], input({ ...attested, comparisonRecord: record }));
    // Identical record (seed may still differ): supersedes.
    expect(
      shouldSupersede(
        recorded,
        input({ ...attested, comparisonRecord: { ...record }, runtimeFlags: [...flags.slice(0, 3), "seed=7"] }),
        true,
      ),
    ).toBe(true);
    for (const [field, value] of [
      ["requestTimeoutMs", "1000"],
      ["warmupRequests", "2"],
      ["teardownGraceMs", "1000"],
      ["osRelease", "6.9.0-1"],
      ["osVersion", "#2 SMP"],
      ["durationSec", "10"],
      ["hostname", "other-host"],
      ["toolchainBun", "1.4.4"],
    ] as const) {
      expect(
        shouldSupersede(
          recorded,
          input({ ...attested, comparisonRecord: { ...record, [field]: value } }),
          true,
        ),
      ).toBe(false);
    }
    // Legacy incumbent (no record) vs record-carrying rerun: the legacy
    // protocol inputs were never recorded, so identity cannot be proven
    // identical — preserved, never superseded. And vice versa.
    expect(shouldSupersede(incumbent, input({ ...attested, comparisonRecord: record }), true)).toBe(false);
    expect(shouldSupersede(recorded, input({ ...attested }), true)).toBe(false);
    // Empty record is rejected, not treated as identity.
    expect(() => appendEntry([], input({ comparisonRecord: {} }))).toThrow(/comparisonRecord/);
  });

  test("incumbent selection by runId+role survives suffix-shaped IDs and interleaved attempts", () => {
    // Run "x" primary, then its attempt, then a different run whose ID
    // literally ends in ":attempt" (primary), then another attempt of "x".
    // Label-suffix encoding would conflate the last three; fields must not.
    const xPrimary = appendEntry([], input({ label: "run:x", runId: "x", runRole: "primary" }));
    const xAttempt = appendEntry(
      [xPrimary],
      input({ label: "run:x", runId: "x", runRole: "attempt", capturedAt: "2026-12-16T01:00:00.000Z" }),
    );
    const suffixPrimary = appendEntry(
      [xPrimary, xAttempt],
      input({
        label: "run:x:attempt",
        runId: "x:attempt",
        runRole: "primary",
        capturedAt: "2026-12-16T02:00:00.000Z",
      }),
    );
    const xAttempt2 = appendEntry(
      [xPrimary, xAttempt, suffixPrimary],
      input({ label: "run:x", runId: "x", runRole: "attempt", capturedAt: "2026-12-16T03:00:00.000Z" }),
    );
    const chain = [xPrimary, xAttempt, suffixPrimary, xAttempt2];
    validateChain(chain);
    expect(selectIncumbent(chain, "x")?.entryDigest).toBe(xPrimary.entryDigest);
    expect(selectIncumbent(chain, "x:attempt")?.entryDigest).toBe(suffixPrimary.entryDigest);
    expect(selectIncumbent(chain, "missing")).toBeNull();
    // Attempts stay in the current view alongside primaries.
    expect(currentEntries(chain)).toHaveLength(4);
    // Run identity is a pair; half of it is rejected, never guessed.
    expect(() => appendEntry([], input({ runId: "x" }))).toThrow(/together/);
    expect(() => appendEntry([], input({ runRole: "primary" }))).toThrow(/together/);
    expect(() => appendEntry([], input({ runId: "", runRole: "primary" }))).toThrow(/runId/);
  });

  test("atomic write replaces whole file and leaves no temp", () => {
    const dir = mkdtempSync(join(tmpdir(), "velqu-evidence-"));
    const path = join(dir, "summary.json");
    writeFileAtomic(path, '{"v":1}');
    writeFileAtomic(path, '{"v":2}');
    expect(readFileSync(path, "utf8")).toBe('{"v":2}');
    expect(readdirSync(dir)).toEqual(["summary.json"]);
  });

  test("persisted manifest binds actual artifact bytes; anchored tip rejects truncation", () => {
    const dir = mkdtempSync(join(tmpdir(), "velqu-manifest-"));
    const rawData = '{"row":1}\n{"row":2}\n';
    const summaryData = '{"completedCells":2}';
    writeFileSync(join(dir, "run.jsonl"), rawData);
    writeFileSync(join(dir, "summary.json"), summaryData);
    const manifestPath = join(dir, "evidence-manifest.json");
    const e1 = appendManifestEntry(
      manifestPath,
      input({
        label: "run:fixture",
        artifacts: [artifactDigestOf("run.jsonl", readFileSync(join(dir, "run.jsonl")))],
      }),
    );
    const e2 = appendManifestEntry(
      manifestPath,
      input({
        label: "run:fixture",
        supersedes: e1.entryDigest,
        capturedAt: "2026-12-16T01:00:00.000Z",
        artifacts: [
          artifactDigestOf("run.jsonl", readFileSync(join(dir, "run.jsonl"))),
          artifactDigestOf("summary.json", readFileSync(join(dir, "summary.json"))),
        ],
      }),
    );
    const chain = readManifestChain(manifestPath);
    expect(chain.map((e) => e.entryDigest)).toEqual([e1.entryDigest, e2.entryDigest]);
    // Digest equality against the actual emitted bytes, not invented metadata.
    verifyEntryArtifacts(e2, dir);
    expect(e2.artifacts.find((a) => a.path === "run.jsonl")?.sha256).toBe(sha256Hex(rawData));
    // Anchored tip: full chain passes, truncated chain fails completeness.
    validateChain(chain, e2.entryDigest);
    expect(() => validateChain(chain.slice(0, 1), e2.entryDigest)).toThrow(/anchored tip/);
    // Tampered artifact bytes fail closed.
    writeFileSync(join(dir, "run.jsonl"), '{"row":1}\n{"row":3}\n');
    expect(() => verifyEntryArtifacts(e2, dir)).toThrow(/digest mismatch/);
    // Truncated manifest file (tip not updated) is rejected on read.
    const doc = JSON.parse(readFileSync(manifestPath, "utf8"));
    writeFileSync(manifestPath, JSON.stringify({ ...doc, entries: doc.entries.slice(0, 1) }));
    expect(() => readManifestChain(manifestPath)).toThrow(/tip does not match/);
  });

  test("checkpoint interruption between raw and summary keeps previous coherent pair", () => {
    const dir = mkdtempSync(join(tmpdir(), "velqu-checkpoint-"));
    const summaryPath = join(dir, "summary.json");
    const gen = (rows: number) => {
      const rawData = Array.from({ length: rows }, (_, i) => `{"row":${i + 1}}`).join("\n") + "\n";
      const file = `run.${sha256Hex(rawData).slice(0, 16)}.jsonl`;
      return { rawData, rawPath: join(dir, file), rawRelativePath: file };
    };
    const g1 = gen(1);
    writeCheckpoint({ summaryPath, ...g1, summary: { completedCells: 1 } });
    expect(readCheckpoint(summaryPath, dir)).toMatchObject({ completedCells: 1, raw: g1.rawRelativePath });

    // Crash after the generation-2 raw write, before the summary commit:
    // the visible checkpoint is still generation 1, digest-verified.
    const g2 = gen(2);
    expect(() =>
      writeCheckpoint({
        summaryPath,
        ...g2,
        summary: { completedCells: 2 },
        afterRawWrite: () => {
          throw new Error("simulated stop between writes");
        },
      }),
    ).toThrow(/simulated stop/);
    expect(existsSync(g2.rawPath)).toBe(true); // orphan generation, inert
    const afterCrash = readCheckpoint(summaryPath, dir);
    expect(afterCrash.completedCells).toBe(1);
    expect(afterCrash.rawSha256).toBe(sha256Hex(g1.rawData));

    // Successful commit moves the pointer; reader verifies generation 2.
    writeCheckpoint({ summaryPath, ...g2, summary: { completedCells: 2 } });
    expect(readCheckpoint(summaryPath, dir)).toMatchObject({ completedCells: 2, raw: g2.rawRelativePath });
    // Raw drift under a committed summary fails closed.
    writeFileSync(g2.rawPath, '{"row":99}\n');
    expect(() => readCheckpoint(summaryPath, dir)).toThrow(/digest mismatch/);
  });

  test("immutable per-run summary survives later mutable summary overwrite", () => {
    const dir = mkdtempSync(join(tmpdir(), "velqu-immutable-summary-"));
    const summaryA = '{"runId":"a","completedCells":4}';
    const fileA = `a.summary.${sha256Hex(summaryA).slice(0, 16)}.json`;
    writeImmutableFile(join(dir, fileA), summaryA);
    writeImmutableFile(join(dir, fileA), summaryA); // identical bytes: reuse
    expect(() => writeImmutableFile(join(dir, fileA), '{"runId":"a","completedCells":5}')).toThrow(
      /different bytes/,
    );
    // Mutable checkpoint pointer moves on; bound bytes do not.
    writeFileAtomic(join(dir, "summary.json"), '{"runId":"b"}');
    const entry = appendEntry([], input({ artifacts: [artifactDigestOf(fileA, summaryA)] }));
    verifyEntryArtifacts(entry, dir);
  });

  test("changed control digest/lockfile cannot supersede; subject change can", () => {
    const meta = (controlDigest: string, subjectDigest: string) => [
      { id: "velqu", artifactSha256: subjectDigest, packSha256: sha256Hex("pack"), lockfiles: [{ path: "bun.lock", sha256: sha256Hex("subject-lock") }] },
      { id: "elysia", artifactSha256: sha256Hex("elysia-bin"), packSha256: null, lockfiles: [{ path: "baselines/elysia2/bun.lock", sha256: controlDigest }] },
    ];
    const record = (c: string, s: string) => ({ protocol: "warm", ...controlIdentityRecord(meta(c, s), "velqu") });
    const complete = { partial: "false", stoppedEarly: "false", completedCells: "4", plannedCells: "4", infraFailedCells: "0" };
    const prior = appendEntry([], input({ buildConfig: complete, comparisonRecord: record(sha256Hex("lock-v1"), sha256Hex("subj-v1")) }));
    // Identical controls, corrected subject: supersede-eligible.
    expect(shouldSupersede(prior, input({ buildConfig: complete, comparisonRecord: record(sha256Hex("lock-v1"), sha256Hex("subj-v2")) }), true)).toBe(true);
    // Drifted control lockfile, otherwise identical complete rerun: attempt only.
    expect(shouldSupersede(prior, input({ buildConfig: complete, comparisonRecord: record(sha256Hex("lock-v2"), sha256Hex("subj-v1")) }), true)).toBe(false);
  });

  test("mid-run input drift is detected for artifact, pack, and lockfile", () => {
    const start = [{ id: "velqu", artifactSha256: sha256Hex("a"), packSha256: sha256Hex("p"), lockfiles: [{ path: "bun.lock", sha256: sha256Hex("l") }] }];
    expect(candidateIdentityDrift(start, start)).toEqual([]);
    expect(candidateIdentityDrift(start, [{ ...start[0], artifactSha256: sha256Hex("a2") }])).toHaveLength(1);
    expect(candidateIdentityDrift(start, [{ ...start[0], packSha256: sha256Hex("p2") }])).toHaveLength(1);
    expect(candidateIdentityDrift(start, [{ ...start[0], lockfiles: [{ path: "bun.lock", sha256: sha256Hex("l2") }] }])).toHaveLength(1);
    expect(candidateIdentityDrift(start, [])).toHaveLength(1);
  });

  test("second writer on same output dir is refused until first releases", () => {
    const dir = mkdtempSync(join(tmpdir(), "velqu-writer-lock-"));
    const first = acquireEvidenceWriterLock(dir, "run-a");
    expect(() => acquireEvidenceWriterLock(dir, "run-b")).toThrow(/already has a writer/);
    first.release();
    first.release(); // idempotent
    const second = acquireEvidenceWriterLock(dir, "run-b");
    second.release();
    expect(existsSync(join(dir, ".evidence-writer.lock"))).toBe(false);
  });

  test("immutable file preserves exact bytes, including non-UTF8", () => {
    const dir = mkdtempSync(join(tmpdir(), "velqu-immutable-bytes-"));
    const bytes = Buffer.from([0x7b, 0xff, 0xfe, 0x7d]); // malformed UTF-8 payload
    const file = `att.${sha256Hex(bytes).slice(0, 16)}.json`;
    writeImmutableFile(join(dir, file), bytes);
    expect(readFileSync(join(dir, file)).equals(bytes)).toBe(true);
    expect(artifactDigestOf(file, readFileSync(join(dir, file))).sha256).toBe(sha256Hex(bytes));
    // A lossy UTF-8 round-trip of the same payload is different bytes: refused.
    expect(() => writeImmutableFile(join(dir, file), bytes.toString("utf8"))).toThrow(/different bytes/);
  });

  test("final publication: failure before manifest commit leaves provisional pointer, no validated summary", () => {
    const dir = mkdtempSync(join(tmpdir(), "velqu-publish-final-"));
    const summaryPath = join(dir, "summary.json");
    const manifestPath = join(dir, "evidence-manifest.json");
    // Provisional checkpoint is the visible pointer before finalize.
    const rawData = '{"row":1}\n';
    const rawFile = `run.${sha256Hex(rawData).slice(0, 16)}.jsonl`;
    writeCheckpoint({
      summaryPath,
      rawPath: join(dir, rawFile),
      rawRelativePath: rawFile,
      rawData,
      summary: { runId: "run", evidenceStatus: "provisional" },
    });
    const finalBytes = JSON.stringify(
      { runId: "run", evidenceStatus: "validated", raw: rawFile, rawSha256: sha256Hex(rawData), rawBytes: rawData.length },
      null,
      2,
    );
    const immutableFile = `run.summary.${sha256Hex(finalBytes).slice(0, 16)}.json`;
    const publish = (afterImmutableWrite?: () => void) =>
      publishFinalEvidence({
        summaryPath,
        immutableSummaryPath: join(dir, immutableFile),
        immutableSummaryRelativePath: immutableFile,
        immutableSummaryBytes: finalBytes,
        manifestPath,
        input: input({
          label: "run:run",
          runId: "run",
          runRole: "primary",
          artifacts: [artifactDigestOf(rawFile, rawData), artifactDigestOf(immutableFile, finalBytes)],
        }),
        verifyBaseDir: dir,
        afterImmutableWrite,
      });

    // Stop in the pre-commit window (immutable final bytes written,
    // manifest not yet appended): pointer must still be provisional and
    // no manifest entry may exist — never a validated summary without a
    // committed entry binding it.
    expect(() =>
      publish(() => {
        throw new Error("simulated stop before manifest append");
      }),
    ).toThrow(/simulated stop/);
    expect(existsSync(join(dir, immutableFile))).toBe(true); // inert orphan
    expect(existsSync(manifestPath)).toBe(false);
    const pointer = JSON.parse(readFileSync(summaryPath, "utf8"));
    expect(pointer.evidenceStatus).toBe("provisional");
    expect(readCheckpoint(summaryPath, dir).evidenceStatus).toBe("provisional");

    // Successful publish: entry committed+verified first, then the
    // pointer becomes exactly the immutable final bytes.
    const entry = publish();
    expect(readManifestChain(manifestPath).map((e) => e.entryDigest)).toEqual([entry.entryDigest]);
    verifyEntryArtifacts(entry, dir);
    expect(readFileSync(summaryPath, "utf8")).toBe(finalBytes);
    expect(JSON.parse(readFileSync(summaryPath, "utf8")).evidenceStatus).toBe("validated");

    // Entry that does not bind the final bytes is refused before any
    // write: pointer and manifest stay as committed above.
    expect(() =>
      publishFinalEvidence({
        summaryPath,
        immutableSummaryPath: join(dir, immutableFile),
        immutableSummaryRelativePath: immutableFile,
        immutableSummaryBytes: finalBytes.replace("validated", "attempt-incomplete"),
        manifestPath,
        input: input({ artifacts: [artifactDigestOf(rawFile, rawData)] }),
        verifyBaseDir: dir,
      }),
    ).toThrow(/does not bind the final summary bytes/);
    expect(readFileSync(summaryPath, "utf8")).toBe(finalBytes);
    expect(readManifestChain(manifestPath)).toHaveLength(1);
  });

  test("supersession commits only after every artifact verifies: seeded incumbent survives bad artifacts", () => {
    const dir = mkdtempSync(join(tmpdir(), "velqu-publish-supersede-"));
    const summaryPath = join(dir, "summary.json");
    const manifestPath = join(dir, "evidence-manifest.json");
    const pointerBefore = JSON.stringify({ runId: "run", evidenceStatus: "provisional" }, null, 2);
    writeFileSync(summaryPath, pointerBefore);

    // Seed a valid incumbent as the current entry, artifacts on disk.
    const incRaw = '{"row":"incumbent"}\n';
    const incSummary = JSON.stringify({ runId: "run", evidenceStatus: "validated", gen: 1 }, null, 2);
    writeFileSync(join(dir, "inc.raw.jsonl"), incRaw);
    writeFileSync(join(dir, "inc.summary.json"), incSummary);
    const incumbent = appendManifestEntry(
      manifestPath,
      input({
        label: "run:run",
        runId: "run",
        runRole: "primary",
        artifacts: [artifactDigestOf("inc.raw.jsonl", incRaw), artifactDigestOf("inc.summary.json", incSummary)],
      }),
    );
    const manifestBefore = readFileSync(manifestPath, "utf8");
    expect(currentEntries(readManifestChain(manifestPath)).map((e) => e.entryDigest)).toEqual([
      incumbent.entryDigest,
    ]);

    // Superseding candidate binds a non-summary raw artifact plus the
    // final summary. The summary is staged by publishFinalEvidence; the
    // raw artifact is the caller's to stage under the writer lock.
    const newRaw = '{"row":"rerun"}\n';
    const finalBytes = JSON.stringify({ runId: "run", evidenceStatus: "validated", gen: 2 }, null, 2);
    const immutableFile = `run.summary.${sha256Hex(finalBytes).slice(0, 16)}.json`;
    const publish = () =>
      publishFinalEvidence({
        summaryPath,
        immutableSummaryPath: join(dir, immutableFile),
        immutableSummaryRelativePath: immutableFile,
        immutableSummaryBytes: finalBytes,
        manifestPath,
        input: input({
          label: "run:run",
          runId: "run",
          runRole: "primary",
          capturedAt: "2026-12-16T01:00:00.000Z",
          supersedes: incumbent.entryDigest,
          artifacts: [artifactDigestOf("new.raw.jsonl", newRaw), artifactDigestOf(immutableFile, finalBytes)],
        }),
        verifyBaseDir: dir,
      });

    // Missing raw artifact: refuse BEFORE the superseding entry becomes
    // current — manifest bytes, incumbent, and pointer all unchanged.
    expect(publish).toThrow(/new\.raw\.jsonl missing/);
    expect(readFileSync(manifestPath, "utf8")).toBe(manifestBefore);
    expect(currentEntries(readManifestChain(manifestPath)).map((e) => e.entryDigest)).toEqual([
      incumbent.entryDigest,
    ]);
    expect(readFileSync(summaryPath, "utf8")).toBe(pointerBefore);

    // Mismatched raw artifact bytes: same refusal, same unchanged state.
    writeFileSync(join(dir, "new.raw.jsonl"), '{"row":"tampered"}\n');
    expect(publish).toThrow(/new\.raw\.jsonl digest mismatch/);
    expect(readFileSync(manifestPath, "utf8")).toBe(manifestBefore);
    expect(currentEntries(readManifestChain(manifestPath)).map((e) => e.entryDigest)).toEqual([
      incumbent.entryDigest,
    ]);
    expect(readFileSync(summaryPath, "utf8")).toBe(pointerBefore);

    // Correct staged bytes: supersession commits and only then does the
    // incumbent leave the current view and the pointer go final.
    writeFileSync(join(dir, "new.raw.jsonl"), newRaw);
    const entry = publish();
    expect(entry.supersedes).toBe(incumbent.entryDigest);
    expect(readManifestChain(manifestPath)).toHaveLength(2);
    expect(currentEntries(readManifestChain(manifestPath)).map((e) => e.entryDigest)).toEqual([
      entry.entryDigest,
    ]);
    verifyEntryArtifacts(entry, dir);
    expect(readFileSync(summaryPath, "utf8")).toBe(finalBytes);
  });

  test("prune bounds intermediate generations, keeps current + manifest-referenced", () => {
    const dir = mkdtempSync(join(tmpdir(), "velqu-prune-"));
    const genName = (i: number) => `run.${sha256Hex(`rows-${i}`).slice(0, 16)}.jsonl`;
    // Multi-cell fixture: 12 full-prefix generations retained pre-prune.
    for (let i = 1; i <= 12; i++) writeFileSync(join(dir, genName(i)), `prefix-${i}\n`);
    writeFileSync(join(dir, "other.0123456789abcdef.jsonl"), "other run\n");
    writeFileSync(join(dir, "summary.json"), "{}");
    const keep = new Set([genName(12), genName(3)]); // current pointer + manifest-bound
    const deleted = pruneCheckpointGenerations(dir, "run", keep);
    expect(deleted).toHaveLength(10);
    expect(readdirSync(dir).sort()).toEqual(
      [genName(3), genName(12), "other.0123456789abcdef.jsonl", "summary.json"].sort(),
    );
  });
});

describe("ui e2e contract", () => {
  const cfg = { mode: "cold" as const, settleQuietMs: 500, navigationTimeoutMs: 10_000, repetitions: 3 };
  test("cold/warm accounting, median over successes only", () => {
    const s = summarizeUiE2e(cfg, [
      { mode: "cold", category: "success", navToSettleMs: 900, navToFcpMs: 300 },
      { mode: "cold", category: "settleTimeout", navToSettleMs: null, navToFcpMs: null },
      { mode: "cold", category: "success", navToSettleMs: 1100, navToFcpMs: 400 },
    ]);
    expect(s.started).toBe(3);
    expect(s.terminal.success).toBe(2);
    expect(s.medianNavToSettleMs).toBe(1000);
  });
  test("rejects pooled/short runs and deadline-violating success", () => {
    expect(() =>
      summarizeUiE2e(cfg, [{ mode: "cold", category: "success", navToSettleMs: 900, navToFcpMs: null }]),
    ).toThrow(/expected 3/);
    expect(() =>
      summarizeUiE2e({ ...cfg, repetitions: 1 }, [
        { mode: "cold", category: "success", navToSettleMs: 99_000, navToFcpMs: null },
      ]),
    ).toThrow(/settleTimeout/);
  });
  test("rejects mixed cold/warm group of the correct length", () => {
    expect(() =>
      summarizeUiE2e(cfg, [
        { mode: "cold", category: "success", navToSettleMs: 900, navToFcpMs: 300 },
        { mode: "warm", category: "success", navToSettleMs: 900, navToFcpMs: 300 },
        { mode: "cold", category: "success", navToSettleMs: 900, navToFcpMs: 300 },
      ]),
    ).toThrow(/never pooled/);
  });
  test("rejects settle faster than the quiet window and FCP after settle", () => {
    expect(() =>
      summarizeUiE2e({ ...cfg, repetitions: 1 }, [
        { mode: "cold", category: "success", navToSettleMs: cfg.settleQuietMs - 1, navToFcpMs: null },
      ]),
    ).toThrow(/quiet window/);
    expect(() =>
      summarizeUiE2e({ ...cfg, repetitions: 1 }, [
        { mode: "cold", category: "success", navToSettleMs: 900, navToFcpMs: 950 },
      ]),
    ).toThrow(/after settle/);
    // Exactly one quiet window is the fastest possible settle: accepted.
    const s = summarizeUiE2e({ ...cfg, repetitions: 1 }, [
      { mode: "cold", category: "success", navToSettleMs: cfg.settleQuietMs, navToFcpMs: null },
    ]);
    expect(s.medianNavToSettleMs).toBe(cfg.settleQuietMs);
  });
});

describe("db-wait seed/reset", () => {
  test("deterministic seed, drift fails closed, reset restores digest", () => {
    expect(generateSeedRows(20261215, 5)).toEqual(generateSeedRows(20261215, 5));
    expect(seedDigest(generateSeedRows(1, 5))).not.toBe(seedDigest(generateSeedRows(2, 5)));
    const store = new SeededStore(20261215, 10);
    const before = store.digest();
    store.put("row_1", "mutated");
    expect(() => store.assertSeeded()).toThrow(/drifted/);
    store.reset();
    expect(store.digest()).toBe(before);
    store.assertSeeded();
  });
});
