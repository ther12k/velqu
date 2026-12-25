/**
 * #1408 Slice 1 inert sync-candidate receipt tests.
 *
 * The compiler classifies an async-authored handler body as a syntactic
 * sync candidate under a fail-closed whitelist and emits
 * `syncCompletionReceipt` metadata only. Candidate is NOT proof of a
 * non-thenable result: it assumes pristine intrinsics (no prototype
 * mutation in the module graph / prior handlers), which is unproven.
 * Engine behavior must be identical present or absent (Slice 2 HOLD);
 * these tests pin the accept/reject matrix and the additive pack shape:
 * absent receipt = no plan key (old packs byte-identical), present =
 * exactly "sync-candidate-v1".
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
  const dir = mkdtempSync(join(tmpdir(), "velqu-1408-"));
  cleanup.push(dir);
  mkdirSync(join(dir, "src"), { recursive: true });
  writeFileSync(join(dir, "src", "app.ts"), source);
  return extractApp(join(dir, "src", "app.ts"));
}

const routeDef = (handle: string, extra = "") =>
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
    extra,
    `  handle: ${handle},`,
    `});`,
    ``,
    `export const app = { routes: [r] };`,
    ``,
  ].join("\n");

const candidateOf = (handle: string, extra = "") =>
  extractAppFrom(routeDef(handle, extra)).routes[0].syncCandidate;

describe("#1408 Slice 1 sync candidate — accept matrix", () => {
  it("async literal object return is proven (js.json shape)", () => {
    expect(candidateOf(`async () => ({ ok: true })`)).toBe("sync-candidate-v1");
  });

  it("async literal string return is proven (js.text shape)", () => {
    expect(candidateOf(`async () => "plain"`)).toBe("sync-candidate-v1");
  });

  it("destructured params + template + local const is proven", () => {
    expect(
      candidateOf(
        "async ({ params }) => { const msg = `hi ${params.name}`; return { ok: msg.length > 0 }; }",
      ),
    ).toBe("sync-candidate-v1");
  });

  it("ctx.params field access and conditional return is proven", () => {
    expect(
      candidateOf(`async (ctx) => (ctx.params.name === "x" ? { ok: true } : { ok: false })`),
    ).toBe("sync-candidate-v1");
  });

  it("if/else with proven branches is proven", () => {
    expect(
      candidateOf(
        `async ({ params }) => { if (params.name) { return { ok: true }; } return { ok: false }; }`,
      ),
    ).toBe("sync-candidate-v1");
  });

  it("async method shorthand is proven", () => {
    const src = routeDef(`async () => ({ ok: true })`).replace(
      `  handle: async () => ({ ok: true }),`,
      `  async handle() { return { ok: true }; },`,
    );
    expect(extractAppFrom(src).routes[0].syncCandidate).toBe("sync-candidate-v1");
  });
});

describe("#1408 Slice 1 sync candidate — documented scope limit (Dot R2 P2)", () => {
  it("module-level prototype mutation is outside candidate scope (assumption, not proof)", () => {
    // Inherited-then via module-level intrinsic mutation makes even
    // `async () => []` assimilate at runtime. The classifier examines
    // the handler body only, so this still yields a CANDIDATE receipt;
    // that is exactly why the receipt must never be read as proven
    // non-thenable or proven-eligible. Slice 2 must runtime-qualify.
    const src = routeDef(`async () => []`).replace(
      "export const r = route({",
      'Object.defineProperty(Array.prototype, "then", { value: function () {}, configurable: true });\nexport const r = route({',
    );
    expect(extractAppFrom(src).routes[0].syncCandidate).toBe("sync-candidate-v1");
  });
});

describe("#1408 Slice 1 sync candidate — reject matrix (fail closed)", () => {
  const rejects: Array<[string, string]> = [
    ["await on any path", `async ({ native }) => { await native.timer.delay(1); return { ok: true }; }`],
    ["sync (non-async) handler needs no receipt", `() => ({ ok: true })`],
    ["call expression (unknown effects/thenable)", `async () => compute()`],
    ["nested async closure escape", `async () => { const f = async () => 1; return { ok: true }; }`],
    ["nested sync closure", `async () => { const f = () => 1; return { ok: true }; }`],
    ["custom thenable return shape", `async () => ({ then: 1 })`],
    ["then property access", `async ({ params }) => ({ ok: params.then })`],
    // Dot R1 P2: shorthand `then` bound to a callable assimilates the
    // async result (stays pending) — must not be proven.
    ["shorthand then bound to callable", "async () => { const then = [].push; return { ok: true, then }; }"],
    ["then key bound to callable", "async () => ({ ok: true, then: [].push })"],
    ["__proto__ key", "async ({ params }) => ({ __proto__: params })"],
    ["constructor member access", `async ({ params }) => ({ ok: params.name.constructor })`],
    ["__proto__ member access", `async ({ params }) => ({ ok: params.__proto__ })`],
    ["prototype element access", `async ({ params }) => ({ ok: params["prototype"] })`],
    ["shorthand constructor", "async () => { const constructor = 1; return { constructor }; }"],
    ["ctx capability access", `async (ctx) => ({ ok: ctx.native.timer })`],
    ["destructured capability binding", `async ({ native }) => ({ ok: true })`],
    ["whole ctx return", `async (ctx) => ctx`],
    ["eval identifier", `async () => eval("1")`],
    ["Promise identifier", `async () => Promise.resolve({ ok: true })`],
    ["loop (conservative v1)", `async () => { let n = 0; while (n < 3) { n = n + 1; } return { ok: true }; }`],
    ["assignment", `async () => { let n = 0; n = 1; return { ok: n === 1 }; }`],
    ["try/catch (conservative v1)", `async () => { try { return { ok: true }; } catch { return { ok: false }; } }`],
    ["spread return", `async ({ params }) => ({ ...params })`],
    ["getter in return object", `async () => ({ get ok() { return true; } })`],
    ["throw new Error (constructor call unproven)", `async () => { throw new Error("boom"); }`],
    ["identifier handler reference (body invisible)", `handlerFn`],
    ["generator handler", `async function* () { yield 1; }`],
    ["regex literal (lastIndex state)", `async () => ({ ok: /x/.test("x") })`],
    ["unknown free identifier", `async () => ({ ok: mystery })`],
  ];
  for (const [name, handle] of rejects) {
    it(`rejects: ${name}`, () => {
      expect(candidateOf(handle)).toBeNull();
    });
  }

  it("rejects: route with a policy (policy contract unproven)", () => {
    const src = [
      `import { route, definePolicy } from "@velqu/core";`,
      `import { s } from "@velqu/schema";`,
      ``,
      `export const auth = definePolicy({`,
      `  id: "auth",`,
      `  declares: { 401: "unauthorized" },`,
      `  provides: "hook",`,
      `  check: async (req) => ({ hook: { ok: true } }),`,
      `});`,
      `export const r = route({`,
      `  id: "r",`,
      `  method: "GET",`,
      `  path: "/r",`,
      `  policy: auth,`,
      `  response: { 200: s.object({ ok: s.boolean() }) },`,
      `  handle: async () => ({ ok: true }),`,
      `});`,
      ``,
      `export const app = { routes: [r] };`,
      ``,
    ].join("\n");
    expect(extractAppFrom(src).routes[0].syncCandidate).toBeNull();
  });
});

describe("#1408 Slice 1 receipt pack shape", () => {
  const packPlan = (handle: string) => {
    const app = extractAppFrom(routeDef(handle));
    const { pack } = buildPack(
      app,
      { code: "", sourceMap: null },
      { typescriptVersion: "test", compilerVersion: "test" },
    );
    const routes = pack.routes as Array<{ plan: Record<string, unknown> }>;
    return routes[0].plan;
  };

  it("proven route carries exactly the receipt on its plan", () => {
    expect(packPlan(`async () => ({ ok: true })`).syncCompletionReceipt).toBe(
      "sync-candidate-v1",
    );
  });

  it("ineligible route has NO receipt key (old pack shape preserved)", () => {
    const plan = packPlan(`async ({ native }) => { await native.timer.delay(1); return { ok: true }; }`);
    expect("syncCompletionReceipt" in plan).toBe(false);
  });
});
