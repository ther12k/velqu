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

async function bench(label: string, fetchFn: (r: Request) => Promise<Response>, rounds = 7, per = 2000) {
  for (let i = 0; i < 500; i++) await fetchFn(mkReq(payload)); // warmup
  const samples: number[] = [];
  for (let r = 0; r < rounds; r++) {
    for (let i = 0; i < per; i++) {
      const t0 = performance.now();
      const res = await fetchFn(mkReq(payload));
      await res.text();
      samples.push((performance.now() - t0) * 1000);
    }
  }
  return { label, ...stats(samples), rawSamplesUs: samples.map((x) => +x.toFixed(2)) };
}

const src = emitCloudflareWorker(routes);
const gen = (await import("data:text/javascript;base64," + Buffer.from(src).toString("base64"))).default;
const out: Record<string, unknown> = {
  generated: { bundleBytes: Buffer.byteLength(src), ...(await bench("generated", (r) => gen.fetch(r))) },
};
const genInvalid = await gen.fetch(mkReq(invalid));
out.generatedInvalid = { status: genInvalid.status, body: await genInvalid.json() };

try {
  // @ts-expect-error optional scratch dependency, not in repo
  const { Hono } = await import("hono");
  const validate = new Function(`${emitValidator(bodySchema as never, "validateBody")}; return validateBody;`)() as (v: unknown, p: string) => string | null;
  const app = new Hono();
  app.get("/health", (c: any) => c.json({ ok: true }));
  app.post("/echo", async (c: any) => {
    let input: unknown;
    try { input = await c.req.json(); } catch { return c.json({ error: "invalid_json" }, 400); }
    const err = validate(input, "$");
    if (err) return c.json({ error: "validation_failed", detail: err }, 422);
    const v = input as { name: string; age: number };
    return c.json({ greeting: "hi " + v.name, age: v.age });
  });
  const honoInvalid = await app.fetch(mkReq(invalid));
  out.honoInvalid = { status: honoInvalid.status, body: await honoInvalid.json() };
  out.validationParity = JSON.stringify(out.generatedInvalid) === JSON.stringify(out.honoInvalid);
  out.hono = await bench("hono", (r) => app.fetch(r));
  // Bundle size: build the Hono app entry minified if Bun.build can resolve it.
  const entry = `${import.meta.dir}/.hono-entry.ts`;
  await Bun.write(entry, `import { Hono } from "hono"; const app = new Hono(); app.get("/health",(c)=>c.json({ok:true})); app.post("/echo",async(c)=>{const v=await c.req.json(); return c.json({greeting:"hi "+v.name,age:v.age});}); export default app;\n`);
  const built = await Bun.build({ entrypoints: [entry], minify: true, target: "browser" });
  if (built.success && built.outputs[0]) (out.hono as Record<string, unknown>).bundleBytesMinifiedNoValidator = built.outputs[0].size;
  await Bun.file(entry).delete?.().catch(() => {});
} catch (e) {
  out.hono = `not installed / failed: ${e instanceof Error ? e.message : String(e)}`;
}
console.log(JSON.stringify(out, null, 2));
