/**
 * Spike bench: generated direct-dispatch Worker vs Hono baseline.
 * Same routes, same payload, same inlined validator source in both —
 * the only difference is dispatch/context/framework overhead.
 * Hono is NOT a repo dependency: install it in a scratch dir and run
 * with that dir on the module path, or this prints hono: "not installed".
 * Local Bun numbers are NOT Cloudflare CPU; see README.
 */
import { emitCloudflareWorker, emitValidator, type CfRoute } from "../../packages/compiler/src/cf-worker";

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
const mkReq = (body: string) => new Request("http://x/echo", { method: "POST", body, headers: { "content-type": "application/json" } });

function stats(samplesUs: number[]) {
  const s = [...samplesUs].sort((a, b) => a - b);
  const at = (q: number) => s[Math.min(s.length - 1, Math.floor(q * s.length))]!;
  return { n: s.length, p50Us: +at(0.5).toFixed(2), p95Us: +at(0.95).toFixed(2), p99Us: +at(0.99).toFixed(2) };
}

type FetchFn = (r: Request) => Promise<Response>;
async function timed(fetchFn: FetchFn, per: number, samples: number[]) {
  for (let i = 0; i < per; i++) {
    const t0 = performance.now();
    const res = await fetchFn(mkReq(payload));
    await res.text();
    samples.push((performance.now() - t0) * 1000);
  }
}
/** Alternating rounds so drift/noise hits both arms (Dot R1 P2-3). */
async function benchPair(a: FetchFn, b: FetchFn | null, rounds = 7, per = 2000) {
  for (let i = 0; i < 500; i++) { await a(mkReq(payload)); if (b) await b(mkReq(payload)); }
  const sa: number[] = [], sb: number[] = [];
  for (let r = 0; r < rounds; r++) {
    if (r % 2 === 0) { await timed(a, per, sa); if (b) await timed(b, per, sb); }
    else { if (b) await timed(b, per, sb); await timed(a, per, sa); }
  }
  const wrap = (label: string, s: number[]) => ({ label, ...stats(s), rawSamplesUs: s.map((x) => +x.toFixed(2)) });
  return { a: wrap("generated", sa), b: b ? wrap("hono", sb) : null };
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
const genOk = await gen.fetch(mkReq(payload));
out.generatedOk = { status: genOk.status, body: await genOk.json() };
const genInvalid = await gen.fetch(mkReq(invalid));
out.generatedInvalid = { status: genInvalid.status, body: await genInvalid.json() };

let honoFetch: FetchFn | null = null;
try {
  // @ts-expect-error optional scratch dependency, not in repo
  const { Hono } = await import("hono");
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
  const honoOk = await app.fetch(mkReq(payload));
  out.honoOk = { status: honoOk.status, body: await honoOk.json() };
  const honoInvalid = await app.fetch(mkReq(invalid));
  out.honoInvalid = { status: honoInvalid.status, body: await honoInvalid.json() };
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
} catch (e) {
  out.hono = `not installed / failed: ${e instanceof Error ? e.message : String(e)}`;
}
const pair = await benchPair((r) => gen.fetch(r), honoFetch);
out.generated = pair.a;
if (pair.b) out.hono = pair.b;
console.log(JSON.stringify(out, null, 2));
