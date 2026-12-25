/**
 * SPIKE (2026-12-25): codegen a Velqu handler directly to a native
 * Cloudflare Worker JS module — no QuickJS-in-V8, no framework runtime.
 *
 * Generated shape is deliberately the smallest thing that can beat a
 * framework on size/CPU: a static `Map` keyed by `"METHOD /path"`,
 * schema validators inlined per route from Schema IR, no middleware
 * chain and no per-request context object allocation beyond the
 * platform `Request`/`Response`.
 *
 * Spike limits (documented gaps, see examples/cloudflare-worker/README.md):
 * static paths only, JSON in/out only, no streaming, handler supplied as
 * source text, transform/file/problem/fallback IR kinds rejected.
 * Nothing here deploys anywhere.
 */

export type SchemaIr = { readonly kind: string; readonly [k: string]: unknown };

export interface CfRoute {
  readonly method: string;
  /** Static path only in this spike, e.g. "/echo". */
  readonly path: string;
  readonly body?: SchemaIr;
  readonly response?: SchemaIr;
  /** Handler source: `(input, env, ctx) => value | Promise<value>`. */
  readonly handler: string;
}

const SUPPORTED = new Set([
  "string", "integer", "number", "boolean", "literal", "enum",
  "optional", "nullable", "array", "object", "union",
]);

let uid = 0;

/** Emit one validator function source: `(v, p) => errorString | null`. */
export function emitValidator(schema: SchemaIr, name: string): string {
  const lines: string[] = [];
  const fn = genNode(schema, name, lines);
  return [...lines, `const ${name} = ${fn};`].join("\n");
}

function genNode(s: SchemaIr, hint: string, lines: string[]): string {
  if (!SUPPORTED.has(s.kind)) {
    throw new Error(`cf-worker spike: unsupported schema kind "${s.kind}" (gap, see README)`);
  }
  const id = `${hint}_${uid++}`;
  const body: string[] = [];
  const fail = (msg: string) => `return p + ": ${msg}";`;
  switch (s.kind) {
    case "string": {
      body.push(`if (typeof v !== "string") ${fail("expected string")}`);
      if (typeof s.minLength === "number") body.push(`if (v.length < ${s.minLength}) ${fail(`minLength ${s.minLength}`)}`);
      if (typeof s.maxLength === "number") body.push(`if (v.length > ${s.maxLength}) ${fail(`maxLength ${s.maxLength}`)}`);
      if (typeof s.pattern === "string") { try { new RegExp(s.pattern); } catch { throw new Error(`cf-worker spike: invalid schema pattern ${JSON.stringify(s.pattern)}`); } body.push(`if (!new RegExp(${JSON.stringify(s.pattern)}).test(v)) ${fail("pattern mismatch")}`); }
      if (s.format === "email") body.push(`if (!/^[^@\\s]+@[^@\\s]+\\.[^@\\s]+$/.test(v)) ${fail("expected email")}`);
      if (s.format === "uuid") body.push(`if (!/^[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}$/.test(v)) ${fail("expected uuid")}`);
      break;
    }
    case "integer":
    case "number": {
      body.push(s.kind === "integer"
        ? `if (!Number.isInteger(v)) ${fail("expected integer")}`
        : `if (typeof v !== "number" || !Number.isFinite(v)) ${fail("expected number")}`);
      if (typeof s.minimum === "number") body.push(`if (v < ${s.minimum}) ${fail(`minimum ${s.minimum}`)}`);
      if (typeof s.maximum === "number") body.push(`if (v > ${s.maximum}) ${fail(`maximum ${s.maximum}`)}`);
      break;
    }
    case "boolean":
      body.push(`if (typeof v !== "boolean") ${fail("expected boolean")}`);
      break;
    case "literal":
      if (!(s.value === null || typeof s.value === "string" || typeof s.value === "boolean" || (typeof s.value === "number" && Number.isFinite(s.value)))) {
        throw new Error(`cf-worker spike: literal must be string/boolean/null/finite number, got ${JSON.stringify(s.value)}`);
      }
      body.push(`if (v !== ${JSON.stringify(s.value)}) return p + ${JSON.stringify(": expected " + JSON.stringify(s.value))};`);
      break;
    case "enum":
      body.push(`if (!${JSON.stringify(s.values)}.includes(v)) ${fail("expected one of enum")}`);
      break;
    case "optional": {
      const inner = genNode(s.inner as SchemaIr, hint, lines);
      body.push(`if (v === undefined) return null;`, `return ${inner}(v, p);`);
      break;
    }
    case "nullable": {
      const inner = genNode(s.inner as SchemaIr, hint, lines);
      body.push(`if (v === null) return null;`, `return ${inner}(v, p);`);
      break;
    }
    case "array": {
      const inner = genNode(s.items as SchemaIr, hint, lines);
      body.push(`if (!Array.isArray(v)) ${fail("expected array")}`);
      if (typeof s.minItems === "number") body.push(`if (v.length < ${s.minItems}) ${fail(`minItems ${s.minItems}`)}`);
      if (typeof s.maxItems === "number") body.push(`if (v.length > ${s.maxItems}) ${fail(`maxItems ${s.maxItems}`)}`);
      body.push(`for (let i = 0; i < v.length; i++) { const e = ${inner}(v[i], p + "[" + i + "]"); if (e) return e; }`);
      break;
    }
    case "object": {
      const props = s.properties as Record<string, SchemaIr>;
      const required = new Set(s.required as string[]);
      body.push(`if (typeof v !== "object" || v === null || Array.isArray(v)) ${fail("expected object")}`);
      for (const [k, propSchema] of Object.entries(props)) {
        const inner = genNode(propSchema, hint, lines);
        if (required.has(k)) {
          body.push(`{ const e = ${inner}(v[${JSON.stringify(k)}], p + ${JSON.stringify("." + k)}); if (e) return e; }`);
        } else {
          body.push(`if (v[${JSON.stringify(k)}] !== undefined) { const e = ${inner}(v[${JSON.stringify(k)}], p + ${JSON.stringify("." + k)}); if (e) return e; }`);
        }
      }
      const known = JSON.stringify(Object.keys(props));
      body.push(`for (const k in v) if (!${known}.includes(k)) return p + "." + k + ": unknown property";`);
      break;
    }
    case "union": {
      const members = (s.members as SchemaIr[]).map((m) => genNode(m, hint, lines));
      body.push(`if (${members.map((m) => `${m}(v, p) !== null`).join(" && ")}) ${fail("no union member matched")}`);
      break;
    }
  }
  lines.push(`const ${id} = (v, p) => { ${body.join(" ")} return null; };`);
  return id;
}

export interface CfWorkerOptions {
  /** Max JSON body bytes. Default 64 KiB. */
  readonly maxBodyBytes?: number;
}

/** Emit a complete native Worker module source (`export default { fetch }`). */
export function emitCloudflareWorker(routes: readonly CfRoute[], opts: CfWorkerOptions = {}): string {
  uid = 0;
  const maxBody = opts.maxBodyBytes ?? 65536;
  const seen = new Set<string>();
  const chunks: string[] = [
    "// Generated by Velqu cf-worker spike. Do not edit; regenerate from schema contract.",
    `const MAX_BODY = ${maxBody};`,
    `const json = (status, value) => { try { return new Response(JSON.stringify(value), { status, headers: { "content-type": "application/json" } }); } catch { return new Response('{"error":"internal"}', { status: 500, headers: { "content-type": "application/json" } }); } };`,
    `const readBody = async (req) => { if (!req.body) { const t = await req.text(); return new TextEncoder().encode(t).length > MAX_BODY ? null : t; } const reader = req.body.getReader(); const chunks = []; let total = 0; for (;;) { const { done, value } = await reader.read(); if (done) break; total += value.byteLength; if (total > MAX_BODY) { await reader.cancel(); return null; } chunks.push(value); } const buf = new Uint8Array(total); let off = 0; for (const c of chunks) { buf.set(c, off); off += c.byteLength; } return new TextDecoder().decode(buf); };`,
  ];
  const entries: string[] = [];
  const paths = new Set<string>();
  routes.forEach((r, i) => {
    const method = r.method.toUpperCase();
    if (!r.path.startsWith("/") || r.path.includes(":") || r.path.includes("*")) {
      throw new Error(`cf-worker spike: static paths only, got "${r.path}" (gap, see README)`);
    }
    const key = `${method} ${r.path}`;
    if (seen.has(key)) throw new Error(`cf-worker spike: duplicate route ${key}`);
    seen.add(key);
    paths.add(r.path);
    const steps: string[] = [`const handler${i} = ${r.handler};`];
    if (r.body) steps.push(emitValidator(r.body, `validateBody${i}`));
    if (r.response) steps.push(emitValidator(r.response, `validateResponse${i}`));
    chunks.push(...steps);
    const logic: string[] = [];
    if (r.body) {
      logic.push(
        `const len = Number(req.headers.get("content-length") || 0);`,
        `if (len > MAX_BODY) return json(413, { error: "body_too_large" });`,
        `let input; try { const text = await readBody(req); if (text === null) return json(413, { error: "body_too_large" }); input = JSON.parse(text); } catch { return json(400, { error: "invalid_json" }); }`,
        `const err = validateBody${i}(input, "$"); if (err) return json(422, { error: "validation_failed", detail: err });`,
      );
    } else {
      logic.push(`const input = undefined;`);
    }
    logic.push(`let out; try { out = await handler${i}(input, env, ctx); } catch { return json(500, { error: "internal" }); }`);
    if (r.response) {
      logic.push(`const rerr = validateResponse${i}(out, "$"); if (rerr) return json(500, { error: "response_validation_failed" });`);
    }
    logic.push(`return json(200, out === undefined ? null : out);`);
    entries.push(`  [${JSON.stringify(key)}, async (req, env, ctx) => { ${logic.join(" ")} }],`);
  });
  chunks.push(
    `const routes = new Map([\n${entries.join("\n")}\n]);`,
    `const paths = new Set(${JSON.stringify([...paths])});`,
    `export default { async fetch(req, env, ctx) {`,
    `  const path = new URL(req.url).pathname;`,
    `  const fn = routes.get(req.method + " " + path);`,
    `  if (fn) return fn(req, env, ctx);`,
    `  return paths.has(path) ? json(405, { error: "method_not_allowed" }) : json(404, { error: "not_found" });`,
    `} };`,
  );
  return chunks.join("\n") + "\n";
}
