/**
 * Regression: runtimeTreaty readiness race (flake at master 154942b,
 * run 49538481405 — "supports explicit service:N profile and still
 * reports readiness" failed in 11.75ms, orphan runtime left behind).
 *
 * Root cause: the runtime binds its listener BEFORE the detached ready
 * line is emitted, and runtimeTreaty resolved on TCP connect alone, so
 * `rt.ready` could still be null when the caller asserted it. These
 * tests drive a fake runtime binary (no Rust build needed) that
 * reproduces the lag deterministically, plus the failed-start paths
 * that must kill/reap the child instead of orphaning it.
 */
import { describe, it, expect, beforeAll, afterAll } from "bun:test";
import { runtimeTreaty } from "./index";
import { mkdtempSync, writeFileSync, chmodSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

let root: string;
let packPath: string;

function fakeRuntime(name: string, body: string): string {
  const path = join(root, name);
  writeFileSync(path, `#!${process.execPath}\n${body}\n`);
  chmodSync(path, 0o755);
  return path;
}

const argValue = (flag: string) =>
  `process.argv[process.argv.indexOf("${flag}") + 1]`;

const BUNDLE_SHA = "a".repeat(64);
const ROUTES_SHA = "b".repeat(64);

// Genuine ready identity for the test pack, as the real runtime emits
// it on stdout (addr port = the --port it was spawned with).
const genuineReady = (profileExpr: string) =>
  `JSON.stringify({ level: "info", event: "ready", appId: "fake-app", routes: 1, ` +
  `addr: "127.0.0.1:" + ${argValue("--port")}, ` +
  `contractHash: "0123456789abcdef0123456789abcdef", ` +
  `bundleSha256: "${BUNDLE_SHA}", routesSha256: "${ROUTES_SHA}", ` +
  `serviceProfile: ${profileExpr} })`;

beforeAll(() => {
  root = mkdtempSync(join(tmpdir(), "velqu-runtime-treaty-"));
  writeFileSync(
    join(root, "contract.json"),
    JSON.stringify({ routes: { "health.live": { path: "/health/live", method: "GET" } } }),
  );
  packPath = join(root, "app.qpack");
  // Real pack identity: runtimeTreaty verifies the ready line against
  // the spawned pack (appId + contractHash + integrity digests +
  // route count).
  writeFileSync(packPath, JSON.stringify({
    appId: "fake-app",
    contractHash: "0123456789abcdef0123456789abcdef",
    routes: [{ id: "health.live" }],
    integrity: { algorithm: "sha256", bundleSha256: BUNDLE_SHA, routesSha256: ROUTES_SHA },
  }));
});

afterAll(() => {
  rmSync(root, { recursive: true, force: true });
});

function pidAlive(pid: number): boolean {
  try {
    process.kill(pid, 0);
    return true;
  } catch {
    return false;
  }
}

describe("runtimeTreaty readiness (fake runtime)", () => {
  it("resolves only after the ready identity, even when it lags the listener", async () => {
    // Bind first, emit ready 250ms later — the exact production ordering.
    const bin = fakeRuntime("fake-delayed", `
      const port = Number(${argValue("--port")});
      const profile = ${argValue("--service-profile")};
      const server = Bun.listen({ hostname: "127.0.0.1", port, socket: { data() {}, open(s) { s.end(); } } });
      process.on("SIGTERM", () => { server.stop(true); process.exit(0); });
      await Bun.sleep(250);
      console.log(${genuineReady("profile")});
      await Bun.sleep(60_000);
    `);
    for (let i = 0; i < 5; i++) {
      const rt = await runtimeTreaty({
        packPath,
        qRuntimeBin: bin,
        serviceProfile: "service:2",
        drainTimeoutMs: 1_000,
      });
      let exitCode: number | undefined;
      try {
        expect(rt.ready).not.toBeNull();
        expect(rt.ready?.serviceProfile).toBe("service:2");
      } finally {
        exitCode = await rt.close();
      }
      expect(exitCode).toBe(0);
    }
  });

  it("rejects a startup-rejection ready line (ok:false) and leaves no orphan", async () => {
    const pidFile = join(root, "reject.pid");
    const bin = fakeRuntime("fake-reject", `
      require("node:fs").writeFileSync(${JSON.stringify(pidFile)}, String(process.pid));
      console.error(JSON.stringify({ event: "ready", ok: false, error: "unknown service profile" }));
      process.exit(2);
    `);
    await expect(
      runtimeTreaty({ packPath, qRuntimeBin: bin, serviceProfile: "bogus", drainTimeoutMs: 1_000 }),
    ).rejects.toThrow("startup rejected: unknown service profile");
    expect(pidAlive(Number(readFileSync(pidFile, "utf8")))).toBe(false);
  });

  it("rejects when the child exits before readiness, with diagnostics", async () => {
    const bin = fakeRuntime("fake-exit", `
      console.error("boom: pack load failed");
      process.exit(3);
    `);
    // The diagnostic line must be drained before the error is composed,
    // even though exit and pipe delivery race.
    await expect(
      runtimeTreaty({ packPath, qRuntimeBin: bin, drainTimeoutMs: 1_000 }),
    ).rejects.toThrow("boom: pack load failed");
  });

  it("redacts secret-shaped child text from caller exceptions", async () => {
    const bin = fakeRuntime("fake-secret", `
      console.error("boom: token=supersecretvalue pack load failed");
      process.exit(3);
    `);
    const err = await runtimeTreaty({ packPath, qRuntimeBin: bin, drainTimeoutMs: 1_000 }).catch(
      (e: unknown) => e,
    );
    expect(err).toBeInstanceOf(Error);
    expect((err as Error).message).not.toContain("supersecretvalue");
    expect((err as Error).message).toContain("[redacted]");
  });

  it("ignores nested, wrong-profile, and mistyped ready-shaped records", async () => {
    // Listener up immediately; bogus ready-shaped lines first, the
    // genuine top-level identity (requested profile) 200ms later.
    // Resolving on any bogus record would report the wrong identity.
    const bin = fakeRuntime("fake-bogus-ready", `
      const port = Number(${argValue("--port")});
      const server = Bun.listen({ hostname: "127.0.0.1", port, socket: { data() {}, open(s) { s.end(); } } });
      process.on("SIGTERM", () => { server.stop(true); process.exit(0); });
      console.log(JSON.stringify({ event: "log", nested: { event: "ready", appId: "nested", routes: 1, serviceProfile: "service:2" } }));
      console.log(JSON.stringify({ event: "ready", appId: "wrong", routes: 1, serviceProfile: "service:9" }));
      console.log(JSON.stringify({ event: "ready", appId: "mistyped", routes: "1", serviceProfile: "service:2" }));
      await Bun.sleep(200);
      console.log(${genuineReady('"service:2"')});
      await Bun.sleep(60_000);
    `);
    const started = Date.now();
    const rt = await runtimeTreaty({
      packPath,
      qRuntimeBin: bin,
      serviceProfile: "service:2",
      drainTimeoutMs: 1_000,
    });
    try {
      expect(rt.ready?.appId).toBe("fake-app");
      expect(Date.now() - started).toBeGreaterThanOrEqual(150);
    } finally {
      await rt.close();
    }
  });

  it("does not resolve on a ready identity that arrives after the deadline", async () => {
    const pidFile = join(root, "late.pid");
    const bin = fakeRuntime("fake-late-ready", `
      require("node:fs").writeFileSync(${JSON.stringify(pidFile)}, String(process.pid));
      const port = Number(${argValue("--port")});
      Bun.listen({ hostname: "127.0.0.1", port, socket: { data() {}, open(s) { s.end(); } } });
      process.on("SIGTERM", () => process.exit(0));
      await Bun.sleep(600);
      console.log(${genuineReady('"serverless"')});
      await Bun.sleep(60_000);
    `);
    await expect(
      runtimeTreaty({ packPath, qRuntimeBin: bin, startupTimeoutMs: 250, drainTimeoutMs: 1_000 }),
    ).rejects.toThrow("did not become ready within 250ms");
    expect(pidAlive(Number(readFileSync(pidFile, "utf8")))).toBe(false);
  });

  it("kills a child that ignores SIGTERM within startup + cleanup budget", async () => {
    const pidFile = join(root, "stubborn.pid");
    const bin = fakeRuntime("fake-stubborn", `
      require("node:fs").writeFileSync(${JSON.stringify(pidFile)}, String(process.pid));
      process.on("SIGTERM", () => {});
      await Bun.sleep(60_000);
    `);
    const started = Date.now();
    await expect(
      runtimeTreaty({ packPath, qRuntimeBin: bin, startupTimeoutMs: 250, drainTimeoutMs: 300 }),
    ).rejects.toThrow("did not become ready within 250ms");
    // Startup budget (250ms) + cleanup budget (300ms SIGTERM grace,
    // then SIGKILL) — bounded, and the child is really gone.
    expect(Date.now() - started).toBeLessThan(5_000);
    expect(pidAlive(Number(readFileSync(pidFile, "utf8")))).toBe(false);
  });

  it("bounds newline-free child output instead of buffering it unbounded", async () => {
    const pidFile = join(root, "spew.pid");
    const bin = fakeRuntime("fake-spew", `
      require("node:fs").writeFileSync(${JSON.stringify(pidFile)}, String(process.pid));
      process.on("SIGTERM", () => process.exit(0));
      const chunk = "x".repeat(65_536);
      for (let i = 0; i < 64; i++) process.stderr.write(chunk);
      await Bun.sleep(60_000);
    `);
    await expect(
      runtimeTreaty({ packPath, qRuntimeBin: bin, startupTimeoutMs: 400, drainTimeoutMs: 1_000 }),
    ).rejects.toThrow("did not become ready within 400ms");
    expect(pidAlive(Number(readFileSync(pidFile, "utf8")))).toBe(false);
  });

  it("times out boundedly when ready never arrives and kills the child", async () => {
    const pidFile = join(root, "never.pid");
    const bin = fakeRuntime("fake-never", `
      require("node:fs").writeFileSync(${JSON.stringify(pidFile)}, String(process.pid));
      const port = Number(${argValue("--port")});
      Bun.listen({ hostname: "127.0.0.1", port, socket: { data() {}, open(s) { s.end(); } } });
      process.on("SIGTERM", () => process.exit(0));
      await Bun.sleep(60_000);
    `);
    const started = Date.now();
    await expect(
      runtimeTreaty({ packPath, qRuntimeBin: bin, startupTimeoutMs: 300, drainTimeoutMs: 1_000 }),
    ).rejects.toThrow("did not become ready within 300ms");
    expect(Date.now() - started).toBeLessThan(5_000);
    expect(pidAlive(Number(readFileSync(pidFile, "utf8")))).toBe(false);
  });

  it("ignores correctly typed ready records for a different app/pack/port or on stderr", async () => {
    // Shape is not ownership: same profile, correctly typed, but wrong
    // appId, wrong contractHash, wrong addr port, and a genuine-shaped
    // record on stderr must all be ignored; only the genuine stdout
    // identity for the spawned pack + port resolves.
    const bin = fakeRuntime("fake-wrong-identity", `
      const port = Number(${argValue("--port")});
      const server = Bun.listen({ hostname: "127.0.0.1", port, socket: { data() {}, open(s) { s.end(); } } });
      process.on("SIGTERM", () => { server.stop(true); process.exit(0); });
      const base = { level: "info", event: "ready", appId: "fake-app", routes: 1,
        addr: "127.0.0.1:" + port, contractHash: "0123456789abcdef0123456789abcdef",
        bundleSha256: "${BUNDLE_SHA}", routesSha256: "${ROUTES_SHA}",
        serviceProfile: "service:2" };
      console.log(JSON.stringify({ ...base, appId: "other-app" }));
      console.log(JSON.stringify({ ...base, contractHash: "ffffffffffffffffffffffffffffffff" }));
      console.log(JSON.stringify({ ...base, bundleSha256: "c".repeat(64) }));
      console.log(JSON.stringify({ ...base, routesSha256: "d".repeat(64) }));
      console.log(JSON.stringify({ ...base, routes: 7 }));
      console.log(JSON.stringify({ ...base, addr: "127.0.0.1:" + (port + 1) }));
      console.error(JSON.stringify(base));
      await Bun.sleep(250);
      console.log(JSON.stringify(base));
      await Bun.sleep(60_000);
    `);
    const started = Date.now();
    const rt = await runtimeTreaty({
      packPath,
      qRuntimeBin: bin,
      serviceProfile: "service:2",
      drainTimeoutMs: 1_000,
    });
    try {
      expect(rt.ready?.appId).toBe("fake-app");
      expect(rt.ready?.contractHash).toBe("0123456789abcdef0123456789abcdef");
      expect(rt.ready?.addr).toBe(`127.0.0.1:${rt.port}`);
      // Resolved on the genuine line at ~250ms, not a bogus early one.
      expect(Date.now() - started).toBeGreaterThanOrEqual(200);
    } finally {
      await rt.close();
    }
  });

  it("rejects invalid durations before spawning anything", async () => {
    const pidFile = join(root, "invalid-duration.pid");
    const bin = fakeRuntime("fake-invalid-duration", `
      require("node:fs").writeFileSync(${JSON.stringify(pidFile)}, String(process.pid));
      await Bun.sleep(60_000);
    `);
    for (const bad of [Number.NaN, Number.POSITIVE_INFINITY, 0, -1]) {
      await expect(
        runtimeTreaty({ packPath, qRuntimeBin: bin, startupTimeoutMs: bad }),
      ).rejects.toThrow("startupTimeoutMs must be a finite duration");
      await expect(
        runtimeTreaty({ packPath, qRuntimeBin: bin, drainTimeoutMs: bad }),
      ).rejects.toThrow("drainTimeoutMs must be a finite duration");
    }
    // Validation precedes spawn: the fake binary never ran.
    expect(() => readFileSync(pidFile, "utf8")).toThrow();
  });

  it("redacts quoted JSON credential fields from caller exceptions", async () => {
    const bin = fakeRuntime("fake-secret-json", `
      console.error(JSON.stringify({ event: "startup.rejected", token: "supersecretvalue",
        nested: { password: "hunter2value" }, note: "pack load failed" }));
      process.exit(3);
    `);
    const err = await runtimeTreaty({ packPath, qRuntimeBin: bin, drainTimeoutMs: 1_000 }).catch(
      (e: unknown) => e,
    );
    expect(err).toBeInstanceOf(Error);
    expect((err as Error).message).not.toContain("supersecretvalue");
    expect((err as Error).message).not.toContain("hunter2value");
    expect((err as Error).message).toContain("[redacted]");
  });

  it("discards an oversized frame through its newline, never accepting its tail fragment", async () => {
    // One frame: 70k padding bytes then a genuine-shaped ready record
    // before the newline. Keeping a bounded tail would surface that
    // fragment as a complete record and resolve immediately; the
    // genuine line 300ms later must be the one that resolves.
    const bin = fakeRuntime("fake-oversized-frame", `
      const port = Number(${argValue("--port")});
      const server = Bun.listen({ hostname: "127.0.0.1", port, socket: { data() {}, open(s) { s.end(); } } });
      process.on("SIGTERM", () => { server.stop(true); process.exit(0); });
      process.stdout.write("x".repeat(70_000));
      console.log(${genuineReady('"serverless"')});
      await Bun.sleep(300);
      console.log(${genuineReady('"serverless"')});
      await Bun.sleep(60_000);
    `);
    const started = Date.now();
    const rt = await runtimeTreaty({ packPath, qRuntimeBin: bin, drainTimeoutMs: 1_000 });
    try {
      expect(rt.ready?.appId).toBe("fake-app");
      expect(Date.now() - started).toBeGreaterThanOrEqual(250);
    } finally {
      await rt.close();
    }
  });

  it("starts a legacy pack with no contractHash, bound by integrity digests", async () => {
    // Legacy/nonnumeric QPack: contractHash absent (reader defaults
    // it, verifier checks it only when non-empty; only numeric packs
    // must declare it). The runtime boots such a pack and emits
    // contractHash: "" — runtimeTreaty must not narrow that family.
    // Identity is still fail-closed via the verified integrity
    // digests: a ready line for a different artifact is ignored.
    const legacyPackPath = join(root, "legacy.qpack");
    writeFileSync(legacyPackPath, JSON.stringify({
      formatVersion: 1,
      kind: "velqu.qpack",
      appId: "legacy-app",
      routes: [{ id: "health.live" }],
      integrity: { algorithm: "sha256", bundleSha256: BUNDLE_SHA, routesSha256: ROUTES_SHA },
    }));
    const bin = fakeRuntime("fake-legacy-ready", `
      const port = Number(${argValue("--port")});
      const server = Bun.listen({ hostname: "127.0.0.1", port, socket: { data() {}, open(s) { s.end(); } } });
      process.on("SIGTERM", () => { server.stop(true); process.exit(0); });
      const base = { level: "info", event: "ready", appId: "legacy-app", routes: 1,
        addr: "127.0.0.1:" + port, contractHash: "",
        bundleSha256: "${BUNDLE_SHA}", routesSha256: "${ROUTES_SHA}",
        serviceProfile: "serverless" };
      // Different artifact, and a numeric-style hash this pack never
      // declared: neither may resolve readiness.
      console.log(JSON.stringify({ ...base, bundleSha256: "c".repeat(64) }));
      console.log(JSON.stringify({ ...base, contractHash: "0123456789abcdef0123456789abcdef" }));
      await Bun.sleep(250);
      console.log(JSON.stringify(base));
      await Bun.sleep(60_000);
    `);
    const started = Date.now();
    const rt = await runtimeTreaty({ packPath: legacyPackPath, qRuntimeBin: bin, drainTimeoutMs: 1_000 });
    try {
      expect(rt.ready?.appId).toBe("legacy-app");
      expect(rt.ready?.contractHash).toBe("");
      expect(rt.ready?.bundleSha256).toBe(BUNDLE_SHA);
      expect(rt.ready?.routesSha256).toBe(ROUTES_SHA);
      expect(Date.now() - started).toBeGreaterThanOrEqual(200);
    } finally {
      await rt.close();
    }
  });

  it("rejects a non-object pack with a pack-identity diagnostic, before spawning", async () => {
    const pidFile = join(root, "non-object.pid");
    const bin = fakeRuntime("fake-non-object", `
      require("node:fs").writeFileSync(${JSON.stringify(pidFile)}, String(process.pid));
      await Bun.sleep(60_000);
    `);
    for (const [name, content] of [["null", "null"], ["array", "[]"], ["number", "42"]] as const) {
      const badPackPath = join(root, `bad-${name}.qpack`);
      writeFileSync(badPackPath, content);
      await expect(
        runtimeTreaty({ packPath: badPackPath, qRuntimeBin: bin }),
      ).rejects.toThrow("is not a JSON object; cannot establish pack identity");
    }
    expect(() => readFileSync(pidFile, "utf8")).toThrow();
  });
});
