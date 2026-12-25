import { describe, expect, test } from "bun:test";
import { emitCloudflareWorker, type CfRoute } from "./cf-worker";

const routes: CfRoute[] = [
  { method: "GET", path: "/health", response: { kind: "object", properties: { ok: { kind: "boolean" } }, required: ["ok"] }, handler: "() => ({ ok: true })" },
  {
    method: "POST", path: "/echo",
    body: { kind: "object", properties: {
      name: { kind: "string", minLength: 1, maxLength: 64 },
      age: { kind: "integer", minimum: 0, maximum: 150 },
      tags: { kind: "optional", inner: { kind: "array", items: { kind: "string" }, maxItems: 8 } },
      role: { kind: "optional", inner: { kind: "enum", values: ["admin", "user"] } },
    }, required: ["name", "age"] },
    response: { kind: "object", properties: { greeting: { kind: "string" }, age: { kind: "integer" } }, required: ["greeting", "age"] },
    handler: "(input) => ({ greeting: 'hi ' + input.name, age: input.age })",
  },
];

async function load(src: string) {
  const mod = await import("data:text/javascript;base64," + Buffer.from(src).toString("base64"));
  return mod.default as { fetch: (r: Request, e?: unknown, c?: unknown) => Promise<Response> };
}
const post = (path: string, body: string) => new Request("http://x" + path, { method: "POST", body, headers: { "content-type": "application/json" } });

describe("cf-worker spike codegen", () => {
  test("valid JSON in/out, health, env passthrough shape", async () => {
    const w = await load(emitCloudflareWorker(routes));
    const r = await w.fetch(post("/echo", JSON.stringify({ name: "rizky", age: 30, tags: ["a"], role: "admin" })));
    expect(r.status).toBe(200);
    expect(await r.json()).toEqual({ greeting: "hi rizky", age: 30 });
    const h = await w.fetch(new Request("http://x/health"));
    expect(await h.json()).toEqual({ ok: true });
  });
  test("validation errors are 422 with path detail", async () => {
    const w = await load(emitCloudflareWorker(routes));
    for (const [body, detail] of [
      [{ age: 30 }, "$.name"], [{ name: "", age: 30 }, "$.name"],
      [{ name: "a", age: 1.5 }, "$.age"], [{ name: "a", age: 999 }, "$.age"],
      [{ name: "a", age: 1, extra: 1 }, "$.extra"], [{ name: "a", age: 1, role: "root" }, "$.role"],
      [{ name: "a", age: 1, tags: [1] }, "$.tags[0]"],
    ] as const) {
      const r = await w.fetch(post("/echo", JSON.stringify(body)));
      expect(r.status).toBe(422);
      const j = (await r.json()) as { error: string; detail: string };
      expect(j.error).toBe("validation_failed");
      expect(j.detail).toContain(detail);
    }
  });
  test("400 invalid json, 404, 405, 413 oversize", async () => {
    const w = await load(emitCloudflareWorker(routes, { maxBodyBytes: 16 }));
    expect((await w.fetch(post("/echo", "{nope"))).status).toBe(400);
    expect((await w.fetch(new Request("http://x/nope"))).status).toBe(404);
    expect((await w.fetch(new Request("http://x/echo"))).status).toBe(405);
    expect((await w.fetch(post("/echo", JSON.stringify({ name: "longer-than-sixteen", age: 1 })))).status).toBe(413);
  });
  test("response validation failure is redacted 500; handler throw is 500", async () => {
    const bad = await load(emitCloudflareWorker([
      { method: "GET", path: "/bad", response: { kind: "object", properties: { n: { kind: "integer" } }, required: ["n"] }, handler: "() => ({ n: 'x' })" },
      { method: "GET", path: "/boom", handler: "() => { throw new Error('secret detail'); }" },
    ]));
    const r = await bad.fetch(new Request("http://x/bad"));
    expect(r.status).toBe(500);
    const rj = (await r.json()) as { error: string; detail?: string };
    expect(rj.error).toBe("response_validation_failed");
    expect(rj.detail).toBeUndefined();
    const b = await bad.fetch(new Request("http://x/boom"));
    expect(b.status).toBe(500);
    expect(await b.text()).not.toContain("secret detail");
  });
  test("codegen rejects param paths, duplicates, unsupported kinds", () => {
    expect(() => emitCloudflareWorker([{ method: "GET", path: "/u/:id", handler: "() => null" }])).toThrow("static paths only");
    expect(() => emitCloudflareWorker([routes[0]!, routes[0]!])).toThrow("duplicate route");
    expect(() => emitCloudflareWorker([{ method: "POST", path: "/f", body: { kind: "file", maxBytes: 10 }, handler: "() => null" }])).toThrow("unsupported schema kind");
  });
  test("string literal + pattern schemas generate loadable JS (Dot R1 P2-1)", async () => {
    const w = await load(emitCloudflareWorker([
      { method: "POST", path: "/lit", body: { kind: "object", properties: {
        mode: { kind: "literal", value: "ok\"x/y" },
        code: { kind: "string", pattern: "^a/b\\d+$" },
      }, required: ["mode", "code"] }, handler: "() => ({ ok: true })" },
    ]));
    expect((await w.fetch(post("/lit", JSON.stringify({ mode: 'ok"x/y', code: "a/b42" })))).status).toBe(200);
    const bad = await w.fetch(post("/lit", JSON.stringify({ mode: "no", code: "a/b42" })));
    expect(bad.status).toBe(422);
    expect(((await bad.json()) as { detail: string }).detail).toContain('$.mode: expected "ok\\"x/y"');
    expect((await w.fetch(post("/lit", JSON.stringify({ mode: 'ok"x/y', code: "zz" })))).status).toBe(422);
    expect(() => emitCloudflareWorker([{ method: "POST", path: "/p", body: { kind: "string", pattern: "(" }, handler: "() => null" }])).toThrow("invalid schema pattern");
  });
  test("body cap counts UTF-8 bytes, streamed without content-length (Dot R1 P2-2)", async () => {
    const w = await load(emitCloudflareWorker(routes, { maxBodyBytes: 45 }));
    // 20 multibyte chars = 40 UTF-8 bytes inside JSON > 32 byte cap, < cap in code units for the string field alone
    const body = JSON.stringify({ name: "é".repeat(20), age: 1 });
    expect(body.length).toBeLessThanOrEqual(45); // UTF-16 units under cap...
    expect(new TextEncoder().encode(body).length).toBeGreaterThan(45); // ...UTF-8 bytes over cap
    expect((await w.fetch(post("/echo", body))).status).toBe(413);
    const stream = new ReadableStream({ start(c) { c.enqueue(new TextEncoder().encode(body.slice(0, 10))); c.enqueue(new TextEncoder().encode(body.slice(10))); c.close(); } });
    const streamed = new Request("http://x/echo", { method: "POST", body: stream, headers: { "content-type": "application/json" }, duplex: "half" } as RequestInit);
    expect((await w.fetch(streamed)).status).toBe(413);
    const exact = JSON.stringify({ name: "a", age: 1 });
    const w2 = await load(emitCloudflareWorker(routes, { maxBodyBytes: new TextEncoder().encode(exact).length }));
    expect((await w2.fetch(post("/echo", exact))).status).toBe(200);
  });
  test("null literal rejects 1e999 overflow, strict compare (Dot R2 P2)", async () => {
    const w = await load(emitCloudflareWorker([
      { method: "POST", path: "/nul", body: { kind: "object", properties: { v: { kind: "literal", value: null } }, required: ["v"] }, handler: "() => ({ ok: true })" },
    ]));
    expect((await w.fetch(post("/nul", '{"v":null}'))).status).toBe(200);
    expect((await w.fetch(post("/nul", '{"v":1e999}'))).status).toBe(422);
    expect((await w.fetch(post("/nul", '{"v":0}'))).status).toBe(422);
    expect(() => emitCloudflareWorker([{ method: "POST", path: "/x", body: { kind: "literal", value: [1] }, handler: "() => null" }])).toThrow("literal must be");
  });
  test("generated module has no imports (zero runtime deps)", () => {
    const src = emitCloudflareWorker(routes);
    expect(src).not.toContain("import");
    expect(src).not.toContain("require(");
  });
});
