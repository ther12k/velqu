import { describe, expect, test } from "bun:test";
import { mkdtempSync, readFileSync, readdirSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import {
  appendEntry,
  currentEntries,
  sha256Hex,
  validateChain,
  writeFileAtomic,
  type EvidenceEntryInput,
} from "./evidence";
import { SeededStore, generateSeedRows, seedDigest, summarizeUiE2e } from "./ui-dbwait";

const input = (over: Partial<EvidenceEntryInput> = {}): EvidenceEntryInput => ({
  subjectSha: "a".repeat(40),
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
    expect(() =>
      appendEntry([], input({ artifacts: [{ path: "x", sha256: "zz", bytes: 1 }] })),
    ).toThrow(/sha256/);
  });

  test("atomic write replaces whole file and leaves no temp", () => {
    const dir = mkdtempSync(join(tmpdir(), "velqu-evidence-"));
    const path = join(dir, "summary.json");
    writeFileAtomic(path, '{"v":1}');
    writeFileAtomic(path, '{"v":2}');
    expect(readFileSync(path, "utf8")).toBe('{"v":2}');
    expect(readdirSync(dir)).toEqual(["summary.json"]);
  });
});

describe("ui e2e contract", () => {
  const cfg = { mode: "cold" as const, settleQuietMs: 500, navigationTimeoutMs: 10_000, repetitions: 3 };
  test("cold/warm accounting, median over successes only", () => {
    const s = summarizeUiE2e(cfg, [
      { category: "success", navToSettleMs: 900, navToFcpMs: 300 },
      { category: "settleTimeout", navToSettleMs: null, navToFcpMs: null },
      { category: "success", navToSettleMs: 1100, navToFcpMs: 400 },
    ]);
    expect(s.started).toBe(3);
    expect(s.terminal.success).toBe(2);
    expect(s.medianNavToSettleMs).toBe(1000);
  });
  test("rejects pooled/short runs and deadline-violating success", () => {
    expect(() => summarizeUiE2e(cfg, [{ category: "success", navToSettleMs: 1, navToFcpMs: null }])).toThrow(
      /expected 3/,
    );
    expect(() =>
      summarizeUiE2e({ ...cfg, repetitions: 1 }, [{ category: "success", navToSettleMs: 99_000, navToFcpMs: null }]),
    ).toThrow(/settleTimeout/);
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
