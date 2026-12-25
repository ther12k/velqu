/**
 * #1408 Slice 1 receipt characterization, second layer.
 *
 * sync-proof.test.ts pins the single-route accept/reject matrix and the
 * additive pack shape. This file pins what that layer does not:
 *  - per-route isolation in a multi-route app (a candidate receipt must
 *    not leak onto sibling routes, and route order is preserved), and
 *    pack determinism across repeated extract+build of the same source;
 *  - documented whitelist branches the first matrix never exercises
 *    (query/headers/body ctx fields, renamed destructuring, typeof /
 *    unary / arithmetic / nullish, array + nested object literals,
 *    safe element access, type-only wrappers);
 *  - documented fail-closed branches likewise unexercised (loops other
 *    than while, switch, new, tagged templates, classes, delete/void,
 *    instanceof/in, computed/setter/method object members, rest/default/
 *    second parameters, ctx element access, var, block-scope escape).
 *
 * Characterization only: candidate is still NOT proof of a non-thenable
 * result (pristine-intrinsics assumption, see extract.ts), the receipt
 * is still inert, and Slice 2 remains HOLD. If a case here ever needs
 * to change, that is a deliberate classifier change, not a test fix.
 */
import { describe, it, expect, afterEach } from "bun:test";
import { extractApp } from "./extract";
import { buildPack } from "./emit";
import { mkdtempSync, rmSync, mkdirSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { tmpdir } from "node:os";

let cleanup: string[] = [];
afterEach(() => {
  for (const dir of cleanup.splice(0)) rmSync(dir, { recursive: true, force: true });
});

function extractAppFrom(source: string) {
  const dir = mkdtempSync(join(tmpdir(), "velqu-1408-char-"));
  cleanup.push(dir);
  mkdirSync(join(dir, "src"), { recursive: true });
  writeFileSync(join(dir, "src", "app.ts"), source);
  return extractApp(join(dir, "src", "app.ts"));
}

const routeDef = (handle: string) =>
  [
    `import { route } from "@velqu/core";`,
    `import { s } from "@velqu/schema";`,
    ``,
    `export const r = route({`,
    `  id: "r",`,
    `  method: "GET",`,
    `  path: "/r/:name",`,
    `  params: s.object({ name: s.string() }),`,
    `  response: { 200: s.object({ ok: s.boolean() }) },`,
    `  handle: ${handle},`,
    `});`,
    ``,
    `export const app = { routes: [r] };`,
    ``,
  ].join("\n");

const candidateOf = (handle: string) =>
  extractAppFrom(routeDef(handle)).routes[0]!.syncCandidate;

describe("#1408 receipt characterization — multi-route isolation + determinism", () => {
  const multiRouteSource = [
    `import { route } from "@velqu/core";`,
    `import { s } from "@velqu/schema";`,
    ``,
    `export const candidate = route({`,
    `  id: "candidate", method: "GET", path: "/candidate/:name",`,
    `  params: s.object({ name: s.string() }),`,
    `  response: { 200: s.object({ ok: s.boolean() }) },`,
    `  handle: async ({ params }) => ({ ok: params.name.length > 0 }),`,
    `});`,
    `export const awaiting = route({`,
    `  id: "awaiting", method: "GET", path: "/awaiting",`,
    `  response: { 200: s.object({ ok: s.boolean() }) },`,
    `  handle: async ({ native }) => { await native.timer.delay(1); return { ok: true }; },`,
    `});`,
    `export const sync = route({`,
    `  id: "sync", method: "GET", path: "/sync",`,
    `  response: { 200: s.object({ ok: s.boolean() }) },`,
    `  handle: () => ({ ok: true }),`,
    `});`,
    ``,
    `export const app = { routes: [candidate, awaiting, sync] };`,
    ``,
  ].join("\n");

  const packOf = (source: string) =>
    buildPack(
      extractAppFrom(source),
      { code: "", sourceMap: null },
      { typescriptVersion: "test", compilerVersion: "test" },
    );

  it("receipt lands only on the candidate route; siblings carry no key", () => {
    const { pack } = packOf(multiRouteSource);
    const routes = pack.routes as Array<{
      id: string;
      plan: Record<string, unknown>;
    }>;
    expect(routes.map((r) => r.id)).toEqual(["candidate", "awaiting", "sync"]);
    expect(routes[0]!.plan.syncCompletionReceipt).toBe("sync-candidate-v1");
    expect("syncCompletionReceipt" in routes[1]!.plan).toBe(false);
    expect("syncCompletionReceipt" in routes[2]!.plan).toBe(false);
  });

  it("repeated extract+build of the same source is byte-identical", () => {
    // The receipt (and route ordering around it) must not introduce
    // nondeterminism into the pack: two independent extractions of the
    // same source build the exact same pack JSON.
    expect(packOf(multiRouteSource).packJson).toBe(packOf(multiRouteSource).packJson);
  });
});

describe("#1408 receipt characterization — unexercised whitelist branches accept", () => {
  const accepts: Array<[string, string]> = [
    ["ctx.query/headers/body field access", `async (ctx) => ({ ok: ctx.query !== null && ctx.headers !== null && ctx.body !== null })`],
    ["renamed destructured query/headers/body", `async ({ query: q, headers: h, body: b }) => ({ ok: q !== null && h !== null && b !== null })`],
    ["typeof + unary + arithmetic + nullish", `async ({ params }) => ({ ok: typeof params.name === "string" && !(params.name.length - 1 < 0) && (params.name ?? "x").length > 0 })`],
    ["array + nested object literal return", `async ({ params }) => ({ ok: true, items: [params.name, { nested: [1, 2] }] })`],
    ["safe string element access on params", `async ({ params }) => ({ ok: params["name"].length > 0 })`],
    ["type-only wrappers (as const / satisfies / non-null)", `async ({ params }) => ({ ok: (params.name! satisfies string).length > 0 } as const)`],
    ["let binding without reassignment", `async ({ params }) => { let n = params.name.length; return { ok: n > 0 }; }`],
  ];
  for (const [name, handle] of accepts) {
    it(`accepts: ${name}`, () => {
      expect(candidateOf(handle)).toBe("sync-candidate-v1");
    });
  }
});

describe("#1408 receipt characterization — unexercised fail-closed branches reject", () => {
  const rejects: Array<[string, string]> = [
    ["for loop", `async () => { for (let i = 0; i < 3; i++) { } return { ok: true }; }`],
    ["switch", `async ({ params }) => { switch (params.name) { default: return { ok: true }; } }`],
    ["new expression", `async () => { const d = new Date(); return { ok: true }; }`],
    ["tagged template", "async ({ params }) => ({ ok: params.name`x`.length > 0 })"],
    ["class expression", `async () => { const C = class {}; return { ok: true }; }`],
    ["delete", `async ({ params }) => { delete params.name; return { ok: true }; }`],
    ["void", `async () => ({ ok: void 0 })`],
    ["instanceof", `async ({ params }) => ({ ok: params instanceof Object })`],
    ["in operator", `async ({ params }) => ({ ok: "name" in params })`],
    ["computed object key", `async () => ({ ["ok"]: true })`],
    ["setter in return object", `async () => ({ set ok(v) {} })`],
    ["method in return object", `async () => ({ ok() { return true; } })`],
    ["array spread", `async ({ params }) => ({ ok: true, items: [...params.name] })`],
    ["rest parameter", `async (...args) => ({ ok: true })`],
    ["default parameter", `async (ctx = {}) => ({ ok: true })`],
    ["second parameter", `async (ctx, extra) => ({ ok: true })`],
    ["ctx element access (only dotted plain-data fields)", `async (ctx) => ({ ok: ctx["params"].name.length > 0 })`],
    ["var declaration", `async () => { var n = 1; return { ok: n === 1 }; }`],
    ["block-scoped const used after its block", `async ({ params }) => { if (params.name) { const msg = params.name; } return { ok: msg.length > 0 }; }`],
    ["destructured local declaration", `async ({ params }) => { const { name } = params; return { ok: name.length > 0 }; }`],
  ];
  for (const [name, handle] of rejects) {
    it(`rejects: ${name}`, () => {
      expect(candidateOf(handle)).toBeNull();
    });
  }
});
