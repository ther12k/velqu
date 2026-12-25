/**
 * Spike bench: generated direct-dispatch Worker vs Hono baseline.
 * Same routes, same payload, same inlined validator source in both —
 * the only difference is dispatch/context/framework overhead.
 * Hono is NOT a repo dependency: install it in a scratch dir and run
 * with that dir on the module path, or this prints hono: "not installed".
 * Local Bun numbers are NOT Cloudflare CPU; see README.
 */
import { emitCloudflareWorker, emitValidator, type CfRoute } from "../../packages/compiler/src/cf-worker";
import { assertBenchHttpOutcome, runBenchPreflight, runPairedBench } from "../../benchmarks/harness/paired-bench";

export const bodySchema = { kind: "object", properties: {
  name: { kind: "string", minLength: 1, maxLength: 64 },
  age: { kind: "integer", minimum: 0, maximum: 150 },
  tags: { kind: "optional", inner: { kind: "array", items: { kind: "string" }, maxItems: 8 } },
  role: { kind: "optional", inner: { kind: "enum", values: ["admin", "user"] } },
}, required: ["name", "age"] } as const;

export const routes: CfRoute[] = [
  { method: "GET", path: "/health", handler: "() => ({ ok: true })" },
  { method: "POST", path: "/echo", body: bodySchema as never,
    response: { kind: "object", properties: { greeting: { kind: "string" }, age: { kind: "integer" } }, required: ["greeting", "age"] },
    handler: "(input) => ({ greeting: 'hi ' + input.name, age: input.age })" },
];

const payload = JSON.stringify({ name: "rizky", age: 30, tags: ["a", "b"], role: "admin" });
const invalid = JSON.stringify({ name: "", age: 999 });
/** Exact expected outcomes: preflight and every measured request must
 * match these, or the run fails closed with no receipt (Dot R1 P2). */
const expectedOk = { status: 200, body: JSON.stringify({ greeting: "hi rizky", age: 30 }) };
const expectedInvalid = {
  status: 422,
  body: JSON.stringify({ error: "validation_failed", detail: "$.name: minLength 1" }),
};
const mkReq = (body: string) => new Request("http://x/echo", { method: "POST", body, headers: { "content-type": "application/json" } });

type FetchFn = (r: Request) => Promise<Response>;
const outcomeOf = async (fetchFn: FetchFn, body: string) => {
  const res = await fetchFn(mkReq(body));
  return { status: res.status, body: await res.text() };
};
/**
 * Paired measurement via benchmarks/harness/paired-bench: alternating
 * AB/BA rounds so drift/noise hits both arms (Dot R1 P2-3), warmup
 * interleaved and excluded, percentiles from the shared warm-stats
 * definition (this bench previously used its own floor(q*n) ranks, not
 * comparable with the warm harness). Fresh Request construction and
 * body consumption are inside the timed region for both arms, and
 * warmup now consumes bodies exactly like sampled rounds. Output is
 * shared-machine measured samples only — no perf claim beyond the run.
 */
async function benchPair(a: FetchFn, b: FetchFn | null, rounds = 7, per = 2000) {
  const arms: Record<string, FetchFn> = b ? { generated: a, hono: b } : { generated: a };
  const result = await runPairedBench({
    labels: b ? ["generated", "hono"] : ["generated"],
    warmupPerArm: 500,
    rounds,
    perRound: per,
    measure: async (label) => {
      const t0 = performance.now();
      const res = await arms[label]!(mkReq(payload));
      const text = await res.text();
      const elapsedUs = (performance.now() - t0) * 1000;
      // After the clock stops: status+body must be the expected success
      // outcome, else throw and invalidate the whole run (warmup too) —
      // a fast 422/500 is never counted as a successful sample.
      assertBenchHttpOutcome(label, { status: res.status, body: text }, expectedOk);
      return elapsedUs;
    },
  });
  const wrap = (label: string) => ({
    label,
    n: result.samplesUs[label]!.length,
    ...result.summary[label],
    // Exact doubles, unrounded: the summary must recompute from the
    // emitted raw samples bit-for-bit (Dot R1 P3).
    rawSamplesUs: [...result.samplesUs[label]!],
  });
  return {
    a: wrap("generated"),
    b: b ? wrap("hono") : null,
    methodology: result.methodology,
    schedule: result.schedule,
  };
}
const responseSchema = { kind: "object", properties: { greeting: { kind: "string" }, age: { kind: "integer" } }, required: ["greeting", "age"] } as const;
/** Same byte-cap reader the generated module inlines, for the Hono arm. */
async function readBodyCapped(req: Request, max = 65536): Promise<string | null> {
  if (!req.body) { const t = await req.text(); return new TextEncoder().encode(t).length > max ? null : t; }
  const reader = req.body.getReader(); const chunks: Uint8Array[] = []; let total = 0;
  for (;;) { const { done, value } = await reader.read(); if (done) break; total += value.byteLength; if (total > max) { await reader.cancel(); return null; } chunks.push(value); }
  const buf = new Uint8Array(total); let off = 0; for (const c of chunks) { buf.set(c, off); off += c.byteLength; }
  return new TextDecoder().decode(buf);
}

const src = emitCloudflareWorker(routes);
const gen = (await import("data:text/javascript;base64," + Buffer.from(src).toString("base64"))).default;
const out: Record<string, unknown> = {};
const [genOk, genInvalid] = await runBenchPreflight([
  { label: "generated valid payload", expected: expectedOk, run: () => outcomeOf((r) => gen.fetch(r), payload) },
  { label: "generated invalid payload", expected: expectedInvalid, run: () => outcomeOf((r) => gen.fetch(r), invalid) },
]);
out.generatedOk = { status: genOk!.status, body: JSON.parse(genOk!.body) };
out.generatedInvalid = { status: genInvalid!.status, body: JSON.parse(genInvalid!.body) };

let honoFetch: FetchFn | null = null;
let HonoCtor: any = null;
try {
  // @ts-expect-error optional scratch dependency, not in repo
  HonoCtor = (await import("hono")).Hono;
} catch (e) {
  out.hono = `not installed: ${e instanceof Error ? e.message : String(e)}`;
}
// Only a missing optional dependency degrades to single-arm. Once Hono
// is present, preflight/bundle failures throw: a wrong Hono outcome must
// fail the run closed, never silently drop the arm and emit a receipt.
if (HonoCtor) {
  const Hono = HonoCtor;
  const validate = new Function(`${emitValidator(bodySchema as never, "validateBody")}; return validateBody;`)() as (v: unknown, p: string) => string | null;
  const validateRes = new Function(`${emitValidator(responseSchema as never, "validateResponse")}; return validateResponse;`)() as (v: unknown, p: string) => string | null;
  const app = new Hono();
  app.get("/health", (c: any) => c.json({ ok: true }));
  app.post("/echo", async (c: any) => {
    const len = Number(c.req.header("content-length") || 0);
    if (len > 65536) return c.json({ error: "body_too_large" }, 413);
    let input: unknown;
    try { const text = await readBodyCapped(c.req.raw); if (text === null) return c.json({ error: "body_too_large" }, 413); input = JSON.parse(text); }
    catch { return c.json({ error: "invalid_json" }, 400); }
    const err = validate(input, "$");
    if (err) return c.json({ error: "validation_failed", detail: err }, 422);
    const v = input as { name: string; age: number };
    const outBody = { greeting: "hi " + v.name, age: v.age };
    if (validateRes(outBody, "$")) return c.json({ error: "response_validation_failed" }, 500);
    return c.json(outBody);
  });
  honoFetch = (r) => app.fetch(r);
  const [honoOk, honoInvalid] = await runBenchPreflight([
    { label: "hono valid payload", expected: expectedOk, run: () => outcomeOf((r) => app.fetch(r), payload) },
    { label: "hono invalid payload", expected: expectedInvalid, run: () => outcomeOf((r) => app.fetch(r), invalid) },
  ]);
  out.honoOk = { status: honoOk!.status, body: JSON.parse(honoOk!.body) };
  out.honoInvalid = { status: honoInvalid!.status, body: JSON.parse(honoInvalid!.body) };
  out.validationParity = JSON.stringify(out.generatedInvalid) === JSON.stringify(out.honoInvalid)
    && JSON.stringify(out.generatedOk) === JSON.stringify(out.honoOk);
  // Bundle sizes: BOTH entries minified, both incl. validators + byte cap.
  const genEntry = `${import.meta.dir}/.gen-entry.js`;
  await Bun.write(genEntry, src);
  const genBuilt = await Bun.build({ entrypoints: [genEntry], minify: true, target: "browser" });
  const honoEntry = `${import.meta.dir}/.hono-entry.ts`;
  await Bun.write(honoEntry, `import { Hono } from "hono";\n${emitValidator(bodySchema as never, "validateBody")}\n${emitValidator(responseSchema as never, "validateResponse")}\nconst readBodyCapped = ${readBodyCapped.toString()};\nconst app = new Hono(); app.get("/health",(c)=>c.json({ok:true})); app.post("/echo",async(c)=>{const len=Number(c.req.header("content-length")||0); if(len>65536) return c.json({error:"body_too_large"},413); let input; try{const text=await readBodyCapped(c.req.raw); if(text===null) return c.json({error:"body_too_large"},413); input=JSON.parse(text);}catch{return c.json({error:"invalid_json"},400);} const err=validateBody(input,"$"); if(err) return c.json({error:"validation_failed",detail:err},422); const outBody={greeting:"hi "+input.name,age:input.age}; if(validateResponse(outBody,"$")) return c.json({error:"response_validation_failed"},500); return c.json(outBody);}); export default app;\n`);
  const honoBuilt = await Bun.build({ entrypoints: [honoEntry], minify: true, target: "browser" });
  out.bundleBytes = {
    generatedRaw: Buffer.byteLength(src),
    generatedMinified: genBuilt.success ? genBuilt.outputs[0]?.size : null,
    honoMinifiedInclValidatorsCap: honoBuilt.success ? honoBuilt.outputs[0]?.size : null,
  };
  await Bun.file(genEntry).delete?.().catch(() => {});
  await Bun.file(honoEntry).delete?.().catch(() => {});
}
const pair = await benchPair((r) => gen.fetch(r), honoFetch);
out.generated = pair.a;
if (pair.b) out.hono = pair.b;
out.methodology = pair.methodology;
out.schedule = pair.schedule;
console.log(JSON.stringify(out, null, 2));
