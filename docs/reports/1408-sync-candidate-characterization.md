# #1408 Slice 1 follow-up — sync-candidate characterization + receipt overhead

Measurement only. No behavior change, no Slice 2 de-async (HOLD), no
runtime/cold/warm claim. Builds on the inert receipt merged in #1470
(master `356345aa`).

**Candidate ≠ proven.** A candidate is a syntactic classification under
the fail-closed whitelist in `classifySyncCandidate`; it assumes pristine
intrinsics, which neither the classifier nor this characterization
establishes. Counts below size the candidate population for a future
Slice 2 decision; they are never proven-eligible counts.

## Candidate population across repo apps

Measured by `characterizeSyncCandidates`
(`packages/compiler/src/sync-candidate-characterization.ts`), pinned by
its test so population drift is a conscious, reviewed change:

| App | Routes | Candidates | Candidate routes |
| --- | ---: | ---: | --- |
| examples/proof | 24 | 2 | GET /js-text, GET /js-json |
| examples/c1-probe | 5 | 2 | GET /diag/text-async, GET /diag/json-async |
| examples/browser-demo | 2 | 0 | — |
| conformance/browser/fixture-app | 7 | 3 | POST /echo, GET /param/:name, GET /query-echo |
| **Total** | **38** | **7 (18.4%)** | GET 6, POST 1 |

Shapes: policy routes 2 (0 candidates, by construction), capability
routes 3 (0 candidates), native-liveness routes 9 (4 also candidates —
literal-response routes can be both; the receipt stays inert metadata).
The candidate class in this repo is exactly the echo/literal/computed
shape #1408 targets; awaiting and policy handlers are excluded by
construction. This is a repo-fixture population, not a claim about
real-world apps.

## Receipt overhead bench

`scripts/bench-sync-candidate-receipt.ts` compares a synthetic 100-route
app with candidate (async-authored) handlers vs the identical app with
sync handlers (no receipt key). Verdict scope is compile-side `buildPack`
carriage + pack bytes; extract timing is a raw diagnostic only (TS
program creation dominates). Interleaved present/absent/absent rounds,
second absent arm = A/A noise control, paired-delta verdict rule, raw
samples retained in `1408-sync-candidate-receipt-bench.json`
(schema `velqu-sync-candidate-receipt-bench/1`, fixture SHA-256s,
toolchain, and git SHA in the receipt).

Run recorded 2026-12-25 on the shared dispatcher VM (Bun 1.4.4 local,
diagnostic only — pinned CI Bun is the proof environment):

- **Pack size: +44 bytes per candidate route, exact** (173,724 vs
  169,324 bytes for 100 candidate routes; the receipt key/value in JSON
  pack form).
- **Compile-side time: inconclusive within A/A noise.** Median
  buildPack 6.36 ms (present) vs 6.35 ms (absent) per 100-route pack;
  paired median delta +0.10 ms vs A/A median absolute paired delta
  0.81 ms. No compile-time overhead is claimed or excluded at this
  resolution on this host; a quiet-host rerun would be needed to resolve
  a sub-millisecond delta.
- Runtime completion remains inert by construction (#1470 engine
  tests: identical outcome/watch/drain/scan present vs absent). Prior
  measured baseline (#1465, not re-measured here): binary 8.26 MiB,
  first-handler p50 9.5 ms, warm 50.6k req/s.

## Non-claims

- No Slice 2 eligibility, saving, or safety claim; Slice 2 remains HOLD
  pending owner risk/benefit acceptance and runtime thenable
  qualification.
- No cold-start, RSS, or warm-throughput measurement in this packet.
- GA/deploy/publish HOLD. Stale #1436/#1437/#1446 untouched.
