/**
 * #1408 Slice 1 follow-up — receipt overhead bench (measurement only).
 *
 * Compares compile-side cost (extractApp + buildPack) and pack size for a
 * synthetic app whose handlers carry the inert sync-candidate receipt
 * (async-authored candidate bodies) vs the identical app with sync
 * handlers (no receipt key — old pack shape). Runtime completion is
 * inert by construction (engine tests in #1470); this bench does NOT
 * measure runtime, cold start, or warm throughput, and claims no saving.
 *
 * Method: interleaved present/absent/absent rounds after warmup; the
 * second absent arm is the A/A noise control. Verdict uses paired
 * per-round deltas: "inconclusive" when the median paired
 * present-vs-absent delta is within the median absolute paired A/A
 * delta — losses and noise stay visible, raw samples retained.
 *
 * Usage: bun scripts/bench-sync-candidate-receipt.ts [routes] [rounds]
 * Emits one JSON receipt (schema velqu-sync-candidate-receipt-bench/1).
 */
import { createHash } from "node:crypto";
import { execSync } from "node:child_process";
import { mkdtempSync, mkdirSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { extractApp } from "../packages/compiler/src/extract";
import { buildPack } from "../packages/compiler/src/emit";

const ROUTES = Number(process.argv[2] ?? 100);
const ROUNDS = Number(process.argv[3] ?? 15);
const WARMUP = 3;
if (!Number.isInteger(ROUTES) || ROUTES < 1 || !Number.isInteger(ROUNDS) || ROUNDS < 5) {
  console.error("usage: bench-sync-candidate-receipt.ts [routes>=1] [rounds>=5]");
  process.exit(2);
}

function appSource(asyncHandlers: boolean): string {
  const lines = [
    `import { route } from "@velqu/core";`,
    `import { s } from "@velqu/schema";`,
  ];
  for (let i = 0; i < ROUTES; i++) {
    lines.push(
      `export const r${i} = route({ id: "r${i}", method: "GET", path: "/r${i}/:name",`,
      `  params: s.object({ name: s.string() }),`,
      `  response: { 200: s.object({ ok: s.boolean() }) },`,
      `  handle: ${asyncHandlers ? "async " : ""}({ params }) => ({ ok: params.name.length > 0 }),`,
      `});`,
    );
  }
  lines.push(`export const app = { routes: [${Array.from({ length: ROUTES }, (_, i) => `r${i}`).join(", ")}] };`);
  return lines.join("\n") + "\n";
}

function writeApp(source: string): { dir: string; entry: string } {
  const dir = mkdtempSync(join(tmpdir(), "velqu-1408-bench-"));
  mkdirSync(join(dir, "src"), { recursive: true });
  const entry = join(dir, "src", "app.ts");
  writeFileSync(entry, source);
  return { dir, entry };
}

type App = ReturnType<typeof extractApp>;
const PACK_ITERS = 50;
function packOnce(app: App): number {
  const { packJson } = buildPack(
    app,
    { code: "", sourceMap: null },
    { typescriptVersion: "bench", compilerVersion: "bench" },
  );
  return Buffer.byteLength(packJson);
}
/** One sample = PACK_ITERS buildPack calls on a pre-extracted app, so the
 *  receipt-carriage delta is not drowned by TS program creation noise. */
function measurePack(app: App): { msPerPack: number; packBytes: number } {
  const start = performance.now();
  let packBytes = 0;
  for (let i = 0; i < PACK_ITERS; i++) packBytes = packOnce(app);
  return { msPerPack: (performance.now() - start) / PACK_ITERS, packBytes };
}
function measureExtract(entry: string): { ms: number; app: App } {
  const start = performance.now();
  const app = extractApp(entry);
  return { ms: performance.now() - start, app };
}

function percentiles(values: number[]): Record<string, number> {
  const ordered = [...values].sort((a, b) => a - b);
  const pick = (p: number) => ordered[Math.ceil((p * ordered.length) / 100) - 1];
  return { p50: pick(50), p95: pick(95), p99: pick(99) };
}

const presentSource = appSource(true);
const absentSource = appSource(false);
const present = writeApp(presentSource);
const absent = writeApp(absentSource);
try {
  // Extract once per arm for the pack bench; extract timing itself is a
  // noisy diagnostic (TS program creation dominates), reported raw with
  // no verdict attached.
  const extractSamples: Array<{ presentMs: number; absentMs: number }> = [];
  let presentApp: App | null = null;
  let absentApp: App | null = null;
  for (let i = 0; i < WARMUP + 5; i++) {
    const p = measureExtract(present.entry);
    const a = measureExtract(absent.entry);
    presentApp = p.app;
    absentApp = a.app;
    if (i >= WARMUP) extractSamples.push({ presentMs: p.ms, absentMs: a.ms });
  }
  const presentMeta = {
    ...measurePack(presentApp!),
    candidates: presentApp!.routes.filter((r) => r.syncCandidate === "sync-candidate-v1").length,
  };
  const absentMeta = {
    ...measurePack(absentApp!),
    candidates: absentApp!.routes.filter((r) => r.syncCandidate === "sync-candidate-v1").length,
  };
  for (let i = 0; i < WARMUP; i++) {
    measurePack(presentApp!);
    measurePack(absentApp!);
  }
  const samples: Array<{ presentMs: number; absentMs: number; absentAaMs: number }> = [];
  for (let i = 0; i < ROUNDS; i++) {
    // Interleave arm order by round parity to damp ordering bias.
    const arms =
      i % 2 === 0
        ? (["present", "absent", "aa"] as const)
        : (["aa", "absent", "present"] as const);
    const got: Record<string, number> = {};
    for (const arm of arms) {
      got[arm] = measurePack(arm === "present" ? presentApp! : absentApp!).msPerPack;
    }
    samples.push({ presentMs: got.present, absentMs: got.absent, absentAaMs: got.aa });
  }

  const presentP = percentiles(samples.map((s) => s.presentMs));
  const absentP = percentiles(samples.map((s) => s.absentMs));
  const aaP = percentiles(samples.map((s) => s.absentAaMs));
  const medianDeltaMs = presentP.p50 - absentP.p50;
  const aaMedianDeltaMs = aaP.p50 - absentP.p50;
  const median = (xs: number[]) => {
    const o = [...xs].sort((a, b) => a - b);
    return o.length % 2 ? o[(o.length - 1) / 2] : (o[o.length / 2 - 1] + o[o.length / 2]) / 2;
  };
  const pairedMedianDeltaMs = median(samples.map((s) => s.presentMs - s.absentMs));
  const aaPairedMedianAbsDeltaMs = median(
    samples.map((s) => Math.abs(s.absentAaMs - s.absentMs)),
  );
  const verdict =
    Math.abs(pairedMedianDeltaMs) <= aaPairedMedianAbsDeltaMs
      ? "inconclusive-within-aa-noise"
      : pairedMedianDeltaMs > 0
        ? "receipt-present-slower-compile-side"
        : "receipt-present-faster-compile-side";

  let gitSha: string | null = process.env.GITHUB_SHA ?? null;
  if (!gitSha) {
    try {
      gitSha = execSync("git rev-parse HEAD", { encoding: "utf8" }).trim();
    } catch {
      gitSha = null;
    }
  }

  console.log(
    JSON.stringify(
      {
        schema: "velqu-sync-candidate-receipt-bench/1",
        verdict,
        candidateIsProof: false,
        scope:
          "compile-side buildPack receipt carriage + pack bytes (verdict); extract timing diagnostic only; runtime inert per #1470 engine tests; no cold/warm claim",
        source: { gitSha },
        toolchain: { bun: Bun.version, platform: process.platform, arch: process.arch },
        fixture: {
          routes: ROUTES,
          presentSha256: createHash("sha256").update(presentSource).digest("hex"),
          absentSha256: createHash("sha256").update(absentSource).digest("hex"),
          presentCandidates: presentMeta.candidates,
          absentCandidates: absentMeta.candidates,
        },
        flags: { rounds: ROUNDS, warmup: WARMUP, packItersPerSample: PACK_ITERS, percentileMethod: "nearest-rank" },
        packBytes: {
          present: presentMeta.packBytes,
          absent: absentMeta.packBytes,
          deltaPerCandidateRoute:
            presentMeta.candidates === 0
              ? null
              : (presentMeta.packBytes - absentMeta.packBytes) / presentMeta.candidates,
        },
        percentilesMs: { present: presentP, absent: absentP, absentAa: aaP },
        medianDeltaMs,
        aaMedianDeltaMs,
        pairedMedianDeltaMs,
        aaPairedMedianAbsDeltaMs,
        baselineReference: {
          note: "prior measured baseline (#1465), not re-measured by this bench",
          binaryMiB: 8.26,
          firstHandlerP50Ms: 9.5,
          warmReqPerSec: 50600,
        },
        samples,
        extractDiagnosticSamples: extractSamples,
      },
      null,
      2,
    ),
  );
} finally {
  rmSync(present.dir, { recursive: true, force: true });
  rmSync(absent.dir, { recursive: true, force: true });
}
