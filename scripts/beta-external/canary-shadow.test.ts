/**
 * #1426 — canary-shadow mask scope. The harness used to mask every
 * `"instance"` member in every response body, so ordinary application
 * payloads differing in an application-level `instance` field compared
 * EQUAL (reproduced: baseline {"instance":"tenant-A"} vs candidate
 * {"instance":"tenant-B"} in application/json reported 0 divergences).
 * The mask must apply only to the top-level RFC 9457 `instance` member of
 * application/problem+json responses.
 */
import { describe, it, expect, afterEach } from "bun:test";
import { writeFileSync, unlinkSync } from "node:fs";
import { join } from "node:path";
import { tmpdir } from "node:os";
import { createServer } from "node:net";

const script = join(import.meta.dir, "canary-shadow.sh");

type Stub = ReturnType<typeof Bun.serve>;
const servers: Stub[] = [];
const manifests: string[] = [];

afterEach(() => {
  for (const s of servers.splice(0)) s.stop(true);
  for (const m of manifests.splice(0)) {
    try {
      unlinkSync(m);
    } catch {}
  }
});

function stub(handler: (req: Request) => Response): Stub {
  const s = Bun.serve({ hostname: "127.0.0.1", port: 0, fetch: handler });
  servers.push(s);
  return s;
}

async function run(base: Stub, cand: Stub, manifest: unknown) {
  const path = join(tmpdir(), `velqu-canary-mask-${Date.now()}-${Math.random().toString(36).slice(2)}.json`);
  writeFileSync(path, JSON.stringify(manifest));
  manifests.push(path);
  // async spawn (not spawnSync): the stub servers live in THIS process, so
  // the event loop must stay free to answer the child's fetches
  const proc = Bun.spawn(["bash", script, base.url.origin, cand.url.origin, path, "1"], {
    stdout: "pipe",
    stderr: "pipe",
  });
  const [out, err] = await Promise.all([
    new Response(proc.stdout).text(),
    new Response(proc.stderr).text(),
  ]);
  return { exit: await proc.exited, out, err };
}

const json = (status: number, ctype: string, body: unknown) =>
  new Response(JSON.stringify(body), { status, headers: { "content-type": ctype } });

// Raw body text: needed for values JSON.stringify cannot even represent
// (integers beyond 2^53, exponent overflow, duplicate members).
const raw = (status: number, ctype: string, body: string) =>
  new Response(body, { status, headers: { "content-type": ctype } });

describe("canary-shadow mask scope (#1426)", () => {
  it("masks the top-level instance member of problem responses (request-scoped)", async () => {
    const base = stub(() =>
      json(404, "application/problem+json", {
        type: "https://velqu.dev/problems/not-found",
        title: "Not Found",
        status: 404,
        instance: "/orders/abc/base-req-1",
      }),
    );
    const cand = stub(() =>
      json(404, "application/problem+json", {
        type: "https://velqu.dev/problems/not-found",
        title: "Not Found",
        status: 404,
        instance: "/orders/abc/cand-req-2",
      }),
    );
    const res = await run(base, cand, [{ method: "GET", path: "/orders/abc" }]);
    expect(res.exit).toBe(0);
    expect(res.out).toContain("0 divergences");
  });

  it("reports differing application-level instance values in ordinary JSON as divergence (was a false pass)", async () => {
    const base = stub(() => json(200, "application/json", { instance: "tenant-A", value: 1 }));
    const cand = stub(() => json(200, "application/json", { instance: "tenant-B", value: 1 }));
    const res = await run(base, cand, [{ method: "GET", path: "/data" }]);
    expect(res.exit).toBe(1);
    expect(res.err).toContain("DIVERGENCE");
    expect(res.out).toContain("1 divergences");
  });

  it("reports differing NESTED instance members in application JSON", async () => {
    const base = stub(() => json(200, "application/json", { payload: { instance: "a" } }));
    const cand = stub(() => json(200, "application/json", { payload: { instance: "b" } }));
    const res = await run(base, cand, [{ method: "GET", path: "/nested" }]);
    expect(res.exit).toBe(1);
    expect(res.err).toContain("DIVERGENCE");
  });

  it("identical application bodies with an instance field stay equivalent", async () => {
    const base = stub(() => json(200, "application/json", { instance: "tenant-A", value: 1 }));
    const cand = stub(() => json(200, "application/json", { instance: "tenant-A", value: 1 }));
    const res = await run(base, cand, [{ method: "GET", path: "/data" }]);
    expect(res.exit).toBe(0);
    expect(res.out).toContain("0 divergences");
  });

  it("still flags any other differing problem-body member", async () => {
    const base = stub(() =>
      json(422, "application/problem+json", {
        title: "Validation",
        status: 422,
        instance: "/x/base",
      }),
    );
    const cand = stub(() =>
      json(422, "application/problem+json", {
        title: "Validation (changed)",
        status: 422,
        instance: "/x/cand",
      }),
    );
    const res = await run(base, cand, [{ method: "GET", path: "/x" }]);
    expect(res.exit).toBe(1);
    expect(res.err).toContain("DIVERGENCE");
  });
});

describe("canary-shadow mask is lossless (Dot #1431)", () => {
  // The mask must preserve every other member byte-for-byte. Parsing and
  // re-serializing the problem body collapses values JS numbers cannot
  // represent, so genuinely different bodies compared equal (false PASS).
  it("reports differing integers beyond 2^53 in a problem body as divergence", async () => {
    const base = stub(() =>
      raw(422, "application/problem+json",
        '{"title":"Validation","status":422,"instance":"/x/base","code":9007199254740993}'),
    );
    const cand = stub(() =>
      raw(422, "application/problem+json",
        '{"title":"Validation","status":422,"instance":"/x/cand","code":9007199254740992}'),
    );
    const res = await run(base, cand, [{ method: "GET", path: "/x" }]);
    expect(res.exit).toBe(1);
    expect(res.out).toContain("verdict=FAIL");
    expect(res.err).toContain("DIVERGENCE");
  });

  it("reports differing exponent-overflow numbers in a problem body as divergence", async () => {
    const base = stub(() =>
      raw(422, "application/problem+json",
        '{"title":"Validation","status":422,"instance":"/x/base","limit":1e999}'),
    );
    const cand = stub(() =>
      raw(422, "application/problem+json",
        '{"title":"Validation","status":422,"instance":"/x/cand","limit":2e999}'),
    );
    const res = await run(base, cand, [{ method: "GET", path: "/x" }]);
    expect(res.exit).toBe(1);
    expect(res.out).toContain("verdict=FAIL");
  });

  it("identical unrepresentable numbers still pass with only instance masked (incl. escaped key)", async () => {
    const base = stub(() =>
      raw(422, "application/problem+json",
        '{"title":"Validation","status":422,"instance":"/x/base","code":9007199254740993,"limit":1e999}'),
    );
    const cand = stub(() =>
      raw(422, "application/problem+json",
        '{"title":"Validation","status":422,"inst\\u0061nce":"/x/cand","code":9007199254740993,"limit":1e999}'),
    );
    // Escaped key decodes to the same member name; masking is textual, so
    // the key bytes themselves still differ and must be reported, not
    // silently normalized away. Use identical key bytes for the PASS leg:
    const candSameKey = stub(() =>
      raw(422, "application/problem+json",
        '{"title":"Validation","status":422,"instance":"/x/cand","code":9007199254740993,"limit":1e999}'),
    );
    const pass = await run(base, candSameKey, [{ method: "GET", path: "/x" }]);
    expect(pass.exit).toBe(0);
    expect(pass.out).toContain("verdict=PASS");
    const escaped = await run(base, cand, [{ method: "GET", path: "/x" }]);
    expect(escaped.exit).toBe(1);
    expect(escaped.out).toContain("verdict=FAIL");
  });

  it("preserves duplicate members instead of collapsing them", async () => {
    const base = stub(() =>
      raw(422, "application/problem+json",
        '{"title":"Validation","status":422,"instance":"/x/base","tag":"a","tag":"b"}'),
    );
    const cand = stub(() =>
      raw(422, "application/problem+json",
        '{"title":"Validation","status":422,"instance":"/x/cand","tag":"b"}'),
    );
    const res = await run(base, cand, [{ method: "GET", path: "/x" }]);
    expect(res.exit).toBe(1);
    expect(res.out).toContain("verdict=FAIL");
  });
});

describe("canary-shadow verdict fail-closed (Packet 3C)", () => {
  it("empty manifest is INCONCLUSIVE, never PASS", async () => {
    const base = stub(() => json(200, "application/json", { ok: true }));
    const cand = stub(() => json(200, "application/json", { ok: true }));
    const res = await run(base, cand, []);
    expect(res.exit).toBe(3);
    expect(res.out).toContain("verdict=INCONCLUSIVE");
  });
  it("transport error (missing data) is INCONCLUSIVE exit 3", async () => {
    const base = stub(() => json(200, "application/json", { ok: true }));
    const cand = stub(() => json(200, "application/json", { ok: true }));
    cand.stop(true);
    const res = await run(base, cand, [{ method: "GET", path: "/x" }]);
    expect(res.exit).toBe(3);
    expect(res.out).toContain("verdict=INCONCLUSIVE");
  });
  it("explicit PASS only on complete equivalent sample; FAIL on divergence", async () => {
    const base = stub(() => json(200, "application/json", { ok: true }));
    const same = stub(() => json(200, "application/json", { ok: true }));
    const pass = await run(base, same, [{ method: "GET", path: "/x" }]);
    expect(pass.exit).toBe(0); expect(pass.out).toContain("verdict=PASS");
    const diff = stub(() => json(200, "application/json", { ok: false }));
    const fail = await run(base, diff, [{ method: "GET", path: "/x" }]);
    expect(fail.exit).toBe(1); expect(fail.out).toContain("verdict=FAIL");
  });
  it("FAIL takes precedence over INCONCLUSIVE in the same run", async () => {
    const base = stub(() => json(200, "application/json", { ok: true }));
    // Raw TCP candidate: /diff answers a diverging body, /boom drops the
    // connection (transport error = inconclusive). Both in one manifest:
    // precedence FAIL > INCONCLUSIVE, so exit must be 1, never 3.
    const net = createServer((socket) => {
      socket.once("data", (chunk) => {
        const path = chunk.toString().split(" ")[1];
        if (path === "/boom") { socket.destroy(); return; }
        const body = JSON.stringify({ ok: false });
        socket.end(
          `HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: ${body.length}\r\nconnection: close\r\n\r\n${body}`,
        );
      });
    });
    await new Promise<void>((resolve) => net.listen(0, "127.0.0.1", resolve));
    const addr = net.address() as { port: number };
    const cand = {
      url: new URL(`http://127.0.0.1:${addr.port}`),
      stop: () => net.close(),
    } as unknown as Stub;
    servers.push(cand);
    const res = await run(base, cand, [
      { method: "GET", path: "/diff" },
      { method: "GET", path: "/boom" },
    ]);
    expect(res.exit).toBe(1);
    expect(res.out).toContain("verdict=FAIL");
    expect(res.out).toContain("1 divergences");
    expect(res.out).toContain("1 inconclusive");
  });
});
