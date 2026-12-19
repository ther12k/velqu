import { expect, test } from "bun:test";
import { chmodSync, copyFileSync, existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { currentEntries, readCheckpoint, readManifestChain, sha256Hex, validateChain, verifyEntryArtifacts, writeCheckpoint } from "./evidence";
import { measureWarmLoad } from "./warm-measure";
import { runCellsUntilTeardownFailure, terminateProcess, type TeardownResult, type TerminableProcess } from "./warm-process";
import { WARM_ROUTES } from "./warm-routes";

test("retains all-error cells without inventing latency statistics", async () => {
  const root = mkdtempSync(join(tmpdir(), "velqu-warm-errors-"));
  try {
    const harness = join(root, "benchmarks/harness");
    const baseline = join(root, "baselines/raw-bun");
    mkdirSync(harness, { recursive: true });
    mkdirSync(baseline, { recursive: true });
    for (const name of ["warm.ts", "warm-stats.ts", "warm-measure.ts", "warm-routes.ts", "warm-process.ts", "evidence.ts"]) {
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
    // Coherent checkpoint: summary is the commit pointer binding the exact
    // raw generation bytes; the reader verifies instead of trusting paths.
    expect(summary.raw).toMatch(/^benchmarks\/raw\/warm\/all-errors\.[0-9a-f]{16}\.jsonl$/);
    expect(summary.rawSha256).toBe(sha256Hex(readFileSync(join(root, summary.raw))));
    expect(summary.rawBytes).toBe(readFileSync(join(root, summary.raw)).byteLength);
    expect(readCheckpoint(join(root, "benchmarks/raw/warm/summary.json"), root).raw).toBe(summary.raw);
    // No git identity in the temp root: no manifest entry is invented.
    expect(summary.evidenceManifest).toEqual({
      path: "benchmarks/raw/warm/evidence-manifest.json",
      identityAvailable: false,
    });
    expect(existsSync(join(root, "benchmarks/raw/warm/evidence-manifest.json"))).toBe(false);
    expect(summary.methodologyVersion).toBe("warm-v6-goodput-accounting");
    expect(summary.config.requestTimeoutMs).toBe(5000);
    expect(summary.environment.bunVersion).toBe(Bun.version);
    expect(typeof summary.environment.cpuModel).toBe("string");
    expect(summary.environment.logicalCores).toBeGreaterThan(0);
    expect(summary.environment.osType.length).toBeGreaterThan(0);
    expect(summary.environment.osRelease.length).toBeGreaterThan(0);
    // Temp root is not a git checkout: the revision ref does not exist
    // there. revisionRefExists is ref-resolution only, never proof the
    // artifact was built from that revision.
    expect(summary.environment.candidateRevision).toBeNull();
    expect(summary.environment.revisionRefExists).toBe(false);
    expect(summary.environment.revisionSemantics).toBe("ref-exists-only");
    expect(summary).toMatchObject({ plannedCells: 4, completedCells: 4, partial: false, stoppedEarly: false, stopReason: null });
    expect(summary.candidates).toHaveLength(1);
    expect(summary.candidates[0]).toMatchObject({ id: "raw-bun", buildMode: "bun-runtime", pack: null, packSha256: null });
    expect(summary.candidates[0].artifactSha256).toMatch(/^[0-9a-f]{64}$/);
    // Baseline lockfile digest is recorded separately from the artifact;
    // absent in the temp root, so honestly null rather than invented.
    expect(summary.candidates[0].lockfiles).toEqual([{ path: "bun.lock", sha256: null, bytes: null }]);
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
      expect(row).toMatchObject({ buildMode: "bun-runtime", expectedStatus: 200, valid: true, packSha256: null, revisionRefExists: false });
      expect(row.lockfiles).toEqual([{ path: "bun.lock", sha256: null, bytes: null }]);
      expect(row.teardown.exited).toBe(true);
      expect(row.expectedBody.length).toBeGreaterThan(0);
    }
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
}, 30_000);

test("completed fixture run appends evidence manifest binding actual raw+summary bytes", async () => {
  const root = mkdtempSync(join(tmpdir(), "velqu-warm-manifest-"));
  try {
    const harness = join(root, "benchmarks/harness");
    const baseline = join(root, "baselines/raw-bun");
    mkdirSync(harness, { recursive: true });
    mkdirSync(baseline, { recursive: true });
    for (const name of ["warm.ts", "warm-stats.ts", "warm-measure.ts", "warm-routes.ts", "warm-process.ts", "evidence.ts"]) {
      copyFileSync(join(import.meta.dir, name), join(harness, name));
    }
    writeFileSync(join(baseline, "server.ts"), `
      const bodies = {
        "/health/live": '{"status":"ok"}',
        "/js-text": "plain",
        "/js-json": '{"ok":true}',
        "/hello/Rafi": '{"message":"Hello Rafi"}',
      };
      Bun.serve({
        hostname: "127.0.0.1", port: Number(process.env.PORT),
        fetch: (req) => new Response(bodies[new URL(req.url).pathname] ?? "wrong", { status: 200 }),
      });
    `);
    // Real git identity: subject/harness SHAs come from this checkout.
    const git = (...args: string[]) => {
      const p = Bun.spawnSync(["git", "-C", root, ...args], { stdout: "pipe", stderr: "pipe" });
      expect(p.exitCode).toBe(0);
      return p.stdout.toString().trim();
    };
    git("init", "-q");
    git("config", "user.email", "fixture@velqu.invalid");
    git("config", "user.name", "Fixture");
    git("add", "-A");
    git("commit", "-qm", "fixture");
    const head = git("rev-parse", "HEAD");

    const runOnce = async (runId = "manifest-fixture", extraEnv: Record<string, string> = {}) => {
      const proc = Bun.spawn(["bun", join(harness, "warm.ts")], {
        cwd: root,
        env: {
          ...process.env, WARM_CANDIDATES: "raw-bun", WARM_DURATION: "1", WARM_REPETITIONS: "1",
          WARM_CONCURRENCY: "1", WARM_RUN_ID: runId, WARM_SEED: "42", WARM_SUBJECT_SHA: "",
          WARM_WARMUP_REQUESTS: "2", WARM_BUILD_ATTESTATION: "", ...extraEnv,
        },
        stdout: "pipe", stderr: "pipe",
      });
      const timeout = setTimeout(() => proc.kill("SIGKILL"), 25_000);
      const [exit, stdout, stderr] = await Promise.all([
        proc.exited, new Response(proc.stdout).text(), new Response(proc.stderr).text(),
      ]);
      clearTimeout(timeout);
      expect({ exit, stderr }).toMatchObject({ exit: 0, stderr: "" });
      return stdout;
    };

    const stdout = await runOnce();
    const summary = readCheckpoint(join(root, "benchmarks/raw/warm/summary.json"), root);
    expect(summary.evidenceManifest).toEqual({
      path: "benchmarks/raw/warm/evidence-manifest.json",
      identityAvailable: true,
    });
    const manifestPath = join(root, "benchmarks/raw/warm/evidence-manifest.json");
    const chain = readManifestChain(manifestPath);
    expect(chain).toHaveLength(1);
    const entry = chain[0];
    expect(stdout).toContain(`appended ${entry.entryDigest}`);
    expect(entry).toMatchObject({
      subjectSha: head,
      // No build attestation supplied: declared ref only, never exact claim.
      subjectProvenance: "declared-ref-only",
      buildAttestationDigest: null,
      harnessSha: head,
      methodologyVersion: "warm-v6-goodput-accounting",
      label: "run:manifest-fixture",
      runId: "manifest-fixture",
      runRole: "primary",
      supersedes: null,
    });
    // Digest equality against the actual emitted bytes on disk.
    verifyEntryArtifacts(entry, root);
    const rawArtifact = entry.artifacts.find((a) => a.path === summary.raw)!;
    expect(rawArtifact.sha256).toBe(summary.rawSha256);
    expect(rawArtifact.sha256).toBe(sha256Hex(readFileSync(join(root, summary.raw))));
    // Manifest binds the immutable per-run summary, not mutable summary.json.
    const summaryArtifact = entry.artifacts.find((a) => a.path.includes(".summary."))!;
    expect(summaryArtifact.path).toMatch(/^benchmarks\/raw\/warm\/manifest-fixture\.summary\.[0-9a-f]{16}\.json$/);
    expect(summaryArtifact.sha256).toBe(sha256Hex(readFileSync(join(root, summaryArtifact.path))));
    expect(entry.artifacts.some((a) => a.path === "benchmarks/raw/warm/summary.json")).toBe(false);
    // Publication invariant: after commit the mutable pointer carries
    // exactly the immutable final bytes (validated status included);
    // before commit it stays provisional (see evidence publish test).
    expect(summary.evidenceStatus).toBe("validated");
    expect(readFileSync(join(root, "benchmarks/raw/warm/summary.json"), "utf8")).toBe(
      readFileSync(join(root, summaryArtifact.path), "utf8"),
    );
    // One canonical comparison record, identical in summary and manifest,
    // binding the effective protocol inputs and OS identity actually used.
    expect(entry.comparisonRecord).toEqual(summary.comparisonRecord);
    expect(entry.comparisonRecord).toMatchObject({
      requestTimeoutMs: "5000",
      warmupRequests: "2",
      teardownGraceMs: "5000",
      candidates: "raw-bun",
      durationSec: "1",
      repetitions: "1",
      concurrencyLevels: "1",
    });
    expect(entry.comparisonRecord!.osRelease.length).toBeGreaterThan(0);
    expect(entry.comparisonRecord!.osVersion.length).toBeGreaterThan(0);
    expect(entry.hostIdentity).toContain(entry.comparisonRecord!.osRelease);
    expect(entry.runtimeFlags).toContain("requestTimeoutMs=5000");
    expect(entry.runtimeFlags).toContain("warmupRequests=2");
    expect(entry.runtimeFlags).toContain("teardownGraceMs=5000");
    validateChain(chain, entry.entryDigest);
    // Retention bound: 4 cells persisted 4 prefixes, only the final
    // (summary-pointed + manifest-bound) generation is retained.
    const rawGenerations = () =>
      readdirSync(join(root, "benchmarks/raw/warm")).filter((n) => /^manifest-fixture\.[0-9a-f]{16}\.jsonl$/.test(n));
    expect(rawGenerations()).toHaveLength(1);

    // Second run, different ID, with a build attestation binding the actual
    // candidate artifact digest: provenance upgrades to build-attested, and
    // run A's entry still verifies after summary.json was overwritten.
    const artifactSha = sha256Hex(readFileSync(join(baseline, "server.ts")));
    const attestation = JSON.stringify({ subjectSha: head, artifacts: { "raw-bun": artifactSha } });
    writeFileSync(join(root, "attestation.json"), attestation);
    await runOnce("manifest-fixture-b", { WARM_BUILD_ATTESTATION: "attestation.json" });
    const chainB = readManifestChain(manifestPath);
    expect(chainB).toHaveLength(2);
    expect(chainB[1]).toMatchObject({
      label: "run:manifest-fixture-b",
      subjectProvenance: "build-attested",
      buildAttestationDigest: sha256Hex(attestation),
    });
    verifyEntryArtifacts(chainB[0], root);
    verifyEntryArtifacts(chainB[1], root);
    // Attestation bytes are retained immutably as a bound artifact: after
    // the operator input file is removed, the archived evidence alone
    // still verifies and rechecks the attestation digest.
    const attestationArtifact = chainB[1].artifacts.find((a) => a.path.includes(".attestation."))!;
    expect(attestationArtifact.path).toMatch(
      /^benchmarks\/raw\/warm\/manifest-fixture-b\.attestation\.[0-9a-f]{16}\.json$/,
    );
    expect(attestationArtifact.sha256).toBe(chainB[1].buildAttestationDigest);
    rmSync(join(root, "attestation.json"));
    verifyEntryArtifacts(chainB[1], root);
    expect(readFileSync(join(root, attestationArtifact.path), "utf8")).toBe(attestation);

    // Interrupted checkpoint of a later run: raw written, summary commit
    // never happens; both finalized entries still verify.
    const orphanRaw = '{"row":"interrupted"}\n';
    const orphanFile = `manifest-fixture-c.${sha256Hex(orphanRaw).slice(0, 16)}.jsonl`;
    expect(() =>
      writeCheckpoint({
        summaryPath: join(root, "benchmarks/raw/warm/summary.json"),
        rawPath: join(root, "benchmarks/raw/warm", orphanFile),
        rawRelativePath: `benchmarks/raw/warm/${orphanFile}`,
        rawData: orphanRaw,
        summary: { runId: "manifest-fixture-c" },
        afterRawWrite: () => {
          throw new Error("simulated stop between writes");
        },
      }),
    ).toThrow(/simulated stop/);
    verifyEntryArtifacts(chainB[0], root);
    verifyEntryArtifacts(chainB[1], root);

    // Deliberately mismatched attestation (leftover binary from another
    // revision): fails closed before cells, no entry appended.
    writeFileSync(
      join(root, "attestation-bad.json"),
      JSON.stringify({ subjectSha: head, artifacts: { "raw-bun": sha256Hex("leftover-binary") } }),
    );
    const bad = Bun.spawn(["bun", join(harness, "warm.ts")], {
      cwd: root,
      env: {
        ...process.env, WARM_CANDIDATES: "raw-bun", WARM_DURATION: "1", WARM_REPETITIONS: "1",
        WARM_CONCURRENCY: "1", WARM_RUN_ID: "manifest-fixture-bad", WARM_SEED: "42",
        WARM_SUBJECT_SHA: "", WARM_BUILD_ATTESTATION: "attestation-bad.json",
      },
      stdout: "pipe", stderr: "pipe",
    });
    const badTimeout = setTimeout(() => bad.kill("SIGKILL"), 25_000);
    const [badExit, , badStderr] = await Promise.all([
      bad.exited, new Response(bad.stdout).text(), new Response(bad.stderr).text(),
    ]);
    clearTimeout(badTimeout);
    expect(badExit).not.toBe(0);
    expect(badStderr).toContain("build attestation artifact mismatch");
    expect(readManifestChain(manifestPath)).toHaveLength(2);

    // Rerun with the same runId supersedes, never overwrites history; every
    // entry (including superseded run A) still verifies its bound bytes.
    await runOnce();
    const chain2 = readManifestChain(manifestPath);
    expect(chain2).toHaveLength(3);
    expect(chain2[2].supersedes).toBe(chain2[0].entryDigest);
    expect(chain2[2].prevEntryDigest).toBe(chain2[1].entryDigest);
    for (const e of chain2) verifyEntryArtifacts(e, root);

    // Provenance-downgrade rerun of the build-attested run B (complete but
    // declared-ref-only): recorded as an independent attempt, and the
    // attested original remains in the current view.
    await runOnce("manifest-fixture-b");
    const chain3 = readManifestChain(manifestPath);
    expect(chain3).toHaveLength(4);
    expect(chain3[3]).toMatchObject({
      // Role is its own field; the label carries no attempt suffix.
      label: "run:manifest-fixture-b",
      runId: "manifest-fixture-b",
      runRole: "attempt",
      subjectProvenance: "declared-ref-only",
      supersedes: null,
    });
    const current = currentEntries(chain3).map((e) => e.entryDigest);
    expect(current).toContain(chain3[1].entryDigest);
    expect(current).toContain(chain3[3].entryDigest);
    expect(current).not.toContain(chain3[0].entryDigest);
    for (const e of chain3) verifyEntryArtifacts(e, root);
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
}, 90_000);

test("build attestation binds the loaded QPack, not only the executable", async () => {
  const root = mkdtempSync(join(tmpdir(), "velqu-warm-qpack-attest-"));
  try {
    const harness = join(root, "benchmarks/harness");
    const runtimeDir = join(root, "target/release");
    const packDir = join(root, "examples/proof/dist");
    mkdirSync(harness, { recursive: true });
    mkdirSync(runtimeDir, { recursive: true });
    mkdirSync(packDir, { recursive: true });
    for (const name of ["warm.ts", "warm-stats.ts", "warm-measure.ts", "warm-routes.ts", "warm-process.ts", "evidence.ts"]) {
      copyFileSync(join(import.meta.dir, name), join(harness, name));
    }
    // Fake velqu-runtime: serves the canonical routes on --port, ignores
    // --pack content (the pack bytes are what attestation must bind).
    const runtimePath = join(runtimeDir, "velqu-runtime");
    writeFileSync(runtimePath, `#!/usr/bin/env bun
      const port = Number(process.argv[process.argv.indexOf("--port") + 1]);
      const bodies = {
        "/health/live": '{"status":"ok"}',
        "/js-text": "plain",
        "/js-json": '{"ok":true}',
        "/hello/Rafi": '{"message":"Hello Rafi"}',
      };
      Bun.serve({
        hostname: "127.0.0.1", port,
        fetch: (req) => new Response(bodies[new URL(req.url).pathname] ?? "wrong", { status: 200 }),
      });
    `);
    chmodSync(runtimePath, 0o755);
    const packPath = join(packDir, "app.qpack");
    writeFileSync(packPath, "qpack-bundle-v2");
    const git = (...args: string[]) => {
      const p = Bun.spawnSync(["git", "-C", root, ...args], { stdout: "pipe", stderr: "pipe" });
      expect(p.exitCode).toBe(0);
      return p.stdout.toString().trim();
    };
    git("init", "-q");
    git("config", "user.email", "fixture@velqu.invalid");
    git("config", "user.name", "Fixture");
    git("add", "-A");
    git("commit", "-qm", "fixture");
    const head = git("rev-parse", "HEAD");
    const artifactSha = sha256Hex(readFileSync(runtimePath));
    const packSha = sha256Hex(readFileSync(packPath));

    const runVelqu = async (attestationFile: string) => {
      const proc = Bun.spawn(["bun", join(harness, "warm.ts")], {
        cwd: root,
        env: {
          ...process.env, WARM_CANDIDATES: "velqu", WARM_DURATION: "1", WARM_REPETITIONS: "1",
          WARM_CONCURRENCY: "1", WARM_RUN_ID: "qpack-attest", WARM_SEED: "42",
          WARM_SUBJECT_SHA: "", WARM_WARMUP_REQUESTS: "2", WARM_BUILD_ATTESTATION: attestationFile,
        },
        stdout: "pipe", stderr: "pipe",
      });
      const timeout = setTimeout(() => proc.kill("SIGKILL"), 25_000);
      const [exit, , stderr] = await Promise.all([
        proc.exited, new Response(proc.stdout).text(), new Response(proc.stderr).text(),
      ]);
      clearTimeout(timeout);
      return { exit, stderr };
    };
    const manifestPath = join(root, "benchmarks/raw/warm/evidence-manifest.json");

    // Correct executable + stale pack: must fail closed before any cell,
    // never labelled build-attested.
    writeFileSync(
      join(root, "attestation-stale-pack.json"),
      JSON.stringify({
        subjectSha: head,
        artifacts: { velqu: { artifactSha256: artifactSha, packSha256: sha256Hex("qpack-bundle-v1") } },
      }),
    );
    const stale = await runVelqu("attestation-stale-pack.json");
    expect(stale.exit).not.toBe(0);
    expect(stale.stderr).toContain("build attestation pack mismatch");
    expect(existsSync(manifestPath)).toBe(false);

    // Bare binary digest for a pack candidate is likewise insufficient.
    writeFileSync(
      join(root, "attestation-binary-only.json"),
      JSON.stringify({ subjectSha: head, artifacts: { velqu: artifactSha } }),
    );
    const binaryOnly = await runVelqu("attestation-binary-only.json");
    expect(binaryOnly.exit).not.toBe(0);
    expect(binaryOnly.stderr).toContain("build attestation pack mismatch");
    expect(existsSync(manifestPath)).toBe(false);

    // Both digests bound: build-attested, pack identity recorded.
    writeFileSync(
      join(root, "attestation.json"),
      JSON.stringify({
        subjectSha: head,
        artifacts: { velqu: { artifactSha256: artifactSha, packSha256: packSha } },
      }),
    );
    const ok = await runVelqu("attestation.json");
    expect(ok).toMatchObject({ exit: 0, stderr: "" });
    const chain = readManifestChain(manifestPath);
    expect(chain).toHaveLength(1);
    expect(chain[0]).toMatchObject({ subjectProvenance: "build-attested", label: "run:qpack-attest" });
    const summary = JSON.parse(readFileSync(join(root, "benchmarks/raw/warm/summary.json"), "utf8"));
    expect(summary.candidates[0]).toMatchObject({
      id: "velqu",
      artifactSha256: artifactSha,
      pack: "examples/proof/dist/app.qpack",
      packSha256: packSha,
    });
    verifyEntryArtifacts(chain[0], root);
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
}, 60_000);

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
    for (const name of ["warm.ts", "warm-stats.ts", "warm-measure.ts", "warm-routes.ts", "warm-process.ts", "evidence.ts"]) {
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

test("orchestration stops the run after teardown failure: next candidate never starts, failed row saved first", async () => {
  const teardown = (exited: boolean): TeardownResult => ({
    exited, signal: exited ? "SIGTERM" : null, escalated: !exited, durationMs: 1, exitCode: exited ? 0 : null,
  });
  const started: string[] = [];
  const saved: string[] = [];
  const jobs = ["cand-a", "cand-b", "cand-c"];
  const outcome = await runCellsUntilTeardownFailure(
    jobs,
    async (id) => {
      started.push(id);
      // cand-b survives SIGKILL grace: isolation unrecovered.
      return { candidate: id, valid: id !== "cand-b", teardown: teardown(id !== "cand-b") };
    },
    (row) => { saved.push(row.candidate); },
  );
  // cand-c must not start; the failed cand-b row was persisted (onRow)
  // before the stop, so partial evidence includes it.
  expect(started).toEqual(["cand-a", "cand-b"]);
  expect(saved).toEqual(["cand-a", "cand-b"]);
  expect(outcome.stoppedEarly).toBe(true);
  expect(outcome.stopIndex).toBe(1);
  expect(outcome.rows).toHaveLength(2);
  expect(outcome.rows[1]).toMatchObject({ candidate: "cand-b", valid: false });
  expect(outcome.rows[1].teardown.exited).toBe(false);
});

test("orchestration runs every cell when all teardowns exit", async () => {
  const started: string[] = [];
  const outcome = await runCellsUntilTeardownFailure(
    ["cand-a", "cand-b"],
    async (id) => {
      started.push(id);
      return { candidate: id, valid: true, teardown: { exited: true, signal: "SIGTERM" as const, escalated: false, durationMs: 1, exitCode: 0 } };
    },
  );
  expect(started).toEqual(["cand-a", "cand-b"]);
  expect(outcome).toMatchObject({ stoppedEarly: false, stopIndex: null });
  expect(outcome.rows).toHaveLength(2);
});

test("held writer lock: real warm entrypoint refuses, summary/manifest unchanged", async () => {
  const root = mkdtempSync(join(tmpdir(), "velqu-warm-held-lock-"));
  try {
    const harness = join(root, "benchmarks/harness");
    const baseline = join(root, "baselines/raw-bun");
    const outDir = join(root, "benchmarks/raw/warm");
    mkdirSync(harness, { recursive: true });
    mkdirSync(baseline, { recursive: true });
    mkdirSync(outDir, { recursive: true });
    for (const name of ["warm.ts", "warm-stats.ts", "warm-measure.ts", "warm-routes.ts", "warm-process.ts", "evidence.ts"]) {
      copyFileSync(join(import.meta.dir, name), join(harness, name));
    }
    writeFileSync(join(baseline, "server.ts"), `Bun.serve({ hostname: "127.0.0.1", port: Number(process.env.PORT), fetch: () => new Response("ok") });`);
    const summarySentinel = '{"evidenceStatus":"provisional","sentinel":"summary"}\n';
    const manifestSentinel = '{"sentinel":"manifest"}\n';
    writeFileSync(join(outDir, "summary.json"), summarySentinel);
    writeFileSync(join(outDir, "evidence-manifest.json"), manifestSentinel);
    // Another writer holds the output directory.
    writeFileSync(
      join(outDir, ".evidence-writer.lock"),
      JSON.stringify({ pid: 424242, owner: "warm pid=424242", token: "held", acquiredAt: "2026-12-18T00:00:00.000Z" }) + "\n",
    );
    const proc = Bun.spawn(["bun", join(harness, "warm.ts")], {
      cwd: root,
      env: {
        ...process.env, WARM_CANDIDATES: "raw-bun", WARM_DURATION: "1", WARM_REPETITIONS: "1",
        WARM_CONCURRENCY: "1", WARM_RUN_ID: "held-lock", WARM_SEED: "42", WARM_SUBJECT_SHA: "",
      },
      stdout: "pipe", stderr: "pipe",
    });
    const timeout = setTimeout(() => proc.kill("SIGKILL"), 25_000);
    const [exit, , stderr] = await Promise.all([
      proc.exited, new Response(proc.stdout).text(), new Response(proc.stderr).text(),
    ]);
    clearTimeout(timeout);
    expect(exit).not.toBe(0);
    expect(stderr).toContain("already has a writer");
    // Refusal is total: neither the summary pointer nor the manifest moved.
    expect(readFileSync(join(outDir, "summary.json"), "utf8")).toBe(summarySentinel);
    expect(readFileSync(join(outDir, "evidence-manifest.json"), "utf8")).toBe(manifestSentinel);
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
}, 30_000);
