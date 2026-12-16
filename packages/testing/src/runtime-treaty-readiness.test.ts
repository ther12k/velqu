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

beforeAll(() => {
  root = mkdtempSync(join(tmpdir(), "velqu-runtime-treaty-"));
  writeFileSync(
    join(root, "contract.json"),
    JSON.stringify({ routes: { "health.live": { path: "/health/live", method: "GET" } } }),
  );
  packPath = join(root, "app.qpack");
  writeFileSync(packPath, "");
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
      console.log(JSON.stringify({ level: "info", event: "ready", appId: "fake", routes: 1, serviceProfile: profile }));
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
    await expect(
      runtimeTreaty({ packPath, qRuntimeBin: bin, drainTimeoutMs: 1_000 }),
    ).rejects.toThrow("exited (3) before readiness");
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
});
