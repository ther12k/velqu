# Cloudflare Worker codegen spike (2026-12-25)

Question: can Velqu codegen a handler **directly** to a native Cloudflare
Worker JS module (not QuickJS-in-V8), smaller/faster than building on Hono?

Code: `packages/compiler/src/cf-worker.ts` — `emitCloudflareWorker(routes)`
emits a zero-import module: static `Map` dispatch on `"METHOD /path"`,
validators inlined from Schema IR, no middleware chain, no per-request
context object. Two example routes (`GET /health`, `POST /echo` with
body+response validation) live in `bench.ts`; behavior tests in
`packages/compiler/src/cf-worker.test.ts` (9 tests). **Nothing deploys**:
no wrangler config, no Cloudflare account touched, GA HOLD. Productizing
this target is a material design change (production is Rust + QuickJS per
AGENTS.md) and needs an ADR first.

## Measured (local Bun 1.4.4, shared VM, 2026-12-25; NOT Cloudflare CPU)

Same routes/payload, identical inlined validator source in both arms,
fresh `Request` construction included in both, n=14,000/arm, 2 runs,
raw samples retained in the job evidence (`bench-run1/2.json`).

| arm | bundle | p50 | p95 | p99 |
|---|---|---|---|---|
| generated direct-dispatch | 4,841 B raw / 3,088 B minified | 6.54–6.74 µs | 14.93–32.83 µs | 44.61–85.53 µs |
| Hono 5.0.5 baseline | 22,240 B minified | 6.64–6.77 µs | 13.99–24.85 µs | 60.80–68.15 µs |

R2 remeasure (Dot R1): both arms now do identical work — same request +
response validators, same streaming byte-cap reader — alternating rounds,
both bundles minified with validators+cap included. Earlier R1 numbers
(3.5 vs 3.9 µs, Hono bundle excl. validator) are superseded: the apparent
CPU edge was unequal work. Tail percentiles are shared-VM noise.

Validation-error parity: identical `422 {error:"validation_failed",
detail:"$.name: minLength 1"}` in both arms.

## Honest verdict

- **Size: real win.** ~7.2× smaller minified with identical validators+cap
  in both bundles. Matters for Worker size limits / cold parse, grows in
  our favor per route (validators are per-route either way; framework
  fixed cost is not).
- **CPU: parity.** p50 within 0.1 µs, tails noise-dominated and not
  consistently in our favor. Both arms are ~3 orders of magnitude under the 10 ms
  free-plan CPU cap for this payload locally — but local Bun µs are not
  Cloudflare CPU accounting, so no cap claim is made.
- **Maintenance: Hono wins today.** Params/wildcards, middleware, auth,
  streaming, ecosystem. This spike has none of those (below).
- Recommendation: keep as spike evidence. Only productize if a real
  Worker target is chosen, then budget for param routing + the gaps;
  do not build a framework to chase noise-level µs.

## Gaps before any real target

- Routing: static paths only — no `:param`, wildcard, or trie yet.
- DB: no D1/Hyperdrive binding story; handler receives `(input, env, ctx)`
  so bindings are reachable via `env`, but nothing is typed/generated.
- Env/secrets: passed through untouched; no schema, no redaction policy.
- Streaming: JSON in/out only, 64 KiB default body cap; no SSE/WS/upload.
- Schema kinds: string/integer/number/boolean/literal/enum/optional/
  nullable/array/object/union; transform/file/problem/fallback rejected
  at codegen. Unknown object properties rejected.
- Handler is source text in this spike; real target must extract handler
  bodies from the app contract like the QPack path, never eval user code
  at compile time.
- Errors: 400/404/405/413/422/500 JSON shapes are spike-local, not yet
  RFC 9457 problem values like the Rust host.

Reproduce: `bun test packages/compiler/src/cf-worker.test.ts`;
`bun examples/cloudflare-worker/bench.ts` (Hono arm needs `hono`
installed in a scratch location — it is deliberately not a repo dep).
The bench now runs on the shared paired harness
(`benchmarks/harness/paired-bench.ts`, characterization in
`paired-bench.test.ts`): alternating AB/BA rounds, interleaved warmup
excluded from samples, raw samples in execution order, and percentiles
from the warm harness definition (`summarizeWarmLatencies`) instead of
this bench's former local floor(q*n) ranks — so new p50/p95/p99 are
methodology-comparable with warm-harness numbers, while the table
above remains the historical 2026-12-25 capture under the old ranks.
Either way: shared-machine measured samples only, no perf claim beyond
the run that produced them. The bench fails closed on outcomes: each
arm must pass preflight for the valid payload (exact 200 body) and the
invalid payload (exact 422 body) before sampling, and every measured
request's status+body is asserted against the expected success outcome
— a fast 422/500 invalidates the run with no receipt instead of being
counted as a successful sample. Raw samples are emitted as exact
doubles so the summary recomputes from the receipt bit-for-bit.
