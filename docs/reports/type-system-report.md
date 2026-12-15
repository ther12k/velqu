---
type: Evidence Report
title: Type-System Report (authoring + Treaty spike)
status: complete
milestone: M0
---

# Type-system report

Sources: `packages/{schema,core,contract,treaty}`, `benchmarks/type-scale/`,
`bun run typecheck` (clean), `bun test packages` (7 pass).

## What was proven

1. **One schema, many artifacts (SCHEMA-001)**: `s.object({...})` produces
   BOTH the inferred TS type and the exact Schema IR v1 JSON node the Rust
   runtime validates with — verified by unit tests asserting the emitted IR
   (`kind`, `required` list, optional/default semantics).
2. **Route-local typing**: handler ctx (`params`, `query`, `body`,
   `session`) derives from the route's schema arguments; undeclared statuses
   are rejected at the type level (`HandlerResult` union keyed by declared
   response codes) and at runtime (contract violation outcome).
3. **Policy context flows into types (SCHEMA-004)**: `definePolicy` with
   `provides: "session"` types `ctx.session` inside the handler
   (`expectTypeOf(session).toEqualTypeOf<{userId:string}>()`).
4. **Status narrowing (TRT-003)**: Treaty errors narrow by status —
   `if (r.error.status === 401)` types `r.error.problem` as the 401 shape;
   test proves narrowing on a real 401.
5. **Non-throwing results (TRT-002)**: declared HTTP failures are values;
   network failures carry `status: 0, kind: "network"`; aborts
   `kind: "abort"` — three-way distinction tested.
6. **Published-contract mode**: `@velqu/contract` `RouteContract` shape drives
   the same Treaty client as source mode would; the compiler (M2) generates
   the `Api` type from the app — hand-written proof exists in the test.
7. **Negative typing**: the corrected scale harness first requires a clean
   compile, then requires `tsc` to reject a boolean Treaty path parameter for
   the intended reason. Treaty accepts both strings and numbers for these parameters.

## Scale results from the corrected harness

Captured at commit `23d7aa5c` on a shared 4-vCPU VM (AMD EPYC). The harness
takes one sample per size, so these are single samples rather than a verdict.
The host reported about 0.03% CPU steal over the run window, against bursty
steal during the earlier sample below.

| Routes | fresh `tsc` | peak RSS | recorded budget |
|---:|---:|---:|---:|
| 100 | 1.181 s | 253 MiB | ≤1.5 s |
| 500 | 2.713 s | 345 MiB | ≤3.0 s |
| 1,000 | 6.812 s | 527 MiB | ≤5.0 s |

Source: `benchmarks/type-scale/results.json`. Three earlier single samples on
the same host gave 2.575 s / 5.603 s / 11.836 s (captured at `cf149038`, with
bursty CPU steal; that sample's raw file is retained at commit `23d2e73e`),
2.480 s / 5.859 s / 10.925 s (a repeat), and 0.986 s / 2.788 s / 6.862 s (a
quieter run). Across the four samples the 1,000-route time exceeded its
budget every time; the 100- and 500-route times were under budget in the two
quiet samples and over it in the other two. Time more than doubles from 500
to 1,000 routes in every sample, and a fixed-cost-plus-linear fit through
this sample's 100- and 500-route points predicts 4.6 s at 1,000 routes
against 6.8 s measured. Single samples cannot establish the curve, but the
earlier "10× routes ≈ 1.3× time" reading does not hold under the corrected
harness.

### Earlier results (unverified)

The old harness read only stderr and did not require a successful compile.
Its timings and `negativeCaught` flags do not establish successful
compilation or type enforcement. It reported 2.1–4.8 s (100 routes),
2.2–2.9 s (500 routes) and 2.7–5.8 s (1,000 routes) against the same budgets,
and assessed the 500- and 1,000-route sizes as passing.

## Deviation recorded (ID-011)

Eden-exact single-segment navigation (`api.hello({name}).get()`) is
ambiguous when one first segment hosts multiple routes (`/users` POST +
`/users/:id` GET). M0 uses route-id navigation `api.hello.get({name}).get()`
— unambiguous, typed, and compiler-friendly. Owner decision open for the
final ergonomics.

## Treaty client size budget

TRT-004/≤8KiB: `packages/treaty/src/index.ts` is a single dependency-free
module (~5.5KB source, no server imports). Minified-size measurement is an
M2 packaging step (UNEXECUTED yet; source size recorded).
