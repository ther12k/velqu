# canary-shadow self-test transcript (#1419)

Captured 2026-10-04T06:59:47Z. Harness correctness proof only — NOT canary evidence (Phase 0 requires the owner-named baseline/candidate pair per CANARY_PROGRAM §1; assignment = #1321 item 2).

## Identity test (two velqu-runtime instances, same proof pack, ephemeral ports)

```
canary-shadow: 14 comparisons, 0 divergences (0 unhandled-5xx) over 2 pass(es)
IDENTITY_EXIT=0
```

Manifest covers 200 liveness, param routes, authorized 200, typed 401, typed 404 problem, and a POST — the RFC 9457 instance-member mask verified on problem bodies.

## Divergence test (candidate = stub returning 200 {\"stub\":true})

```
DIVERGENCE GET /users/usr_1: status 401 vs 200; ctype application/problem+json vs application/json; body {…instance:"*"…} vs {"stub":true}
canary-shadow: 1 comparisons, 1 divergences (0 unhandled-5xx) over 1 pass(es)
DIVERGENCE_EXIT=1
```

Dead-candidate case (stub crashed pre-listen) was also observed live: reported as transport-error divergence, exit 1 — the fail-closed abort CANARY_PROGRAM §4 requires.

## Addendum — #1426: mask scope narrowed (2026-10-25)

The original body-wide `"instance"` regex masked every `instance` member in
every response, so a candidate changing an APPLICATION-level `instance`
field in ordinary `application/json` compared equal to the baseline
(reproduced: `{"instance":"tenant-A",...}` vs `{"instance":"tenant-B",...}`
→ 0 divergences, exit 0). The mask now applies ONLY to the top-level RFC
9457 `instance` member of `application/problem+json` responses.

The original self-test results above remain valid: the problem-body mask
behavior they verify is unchanged. Regression coverage for the narrowed
scope is automated in `scripts/beta-external/canary-shadow.test.ts`, wired
into the CI verify lane alongside the release-packet suite.

## Addendum — Packet 3C: explicit verdict, lossless mask (2026-12-15)

The transcript above is HISTORICAL. Its captured output format and exit
codes are superseded and must not be quoted as current harness behavior:

- Every run now ends with an explicit verdict —
  `verdict=PASS` (exit 0), `verdict=FAIL` (exit 1), or
  `verdict=INCONCLUSIVE` (exit 3) — with precedence
  FAIL > INCONCLUSIVE > PASS. Only an explicit PASS may promote.
- Missing or incomparable data (transport error, empty/incomplete
  manifest, incomplete sample) is INCONCLUSIVE and fail-closed. In
  particular the dead-candidate case captured above as a transport-error
  divergence with exit 1 now reports INCONCLUSIVE with exit 3.
- The problem-body mask is lossless and textual: only the top-level
  `instance` string value span is replaced; every other member is
  preserved byte-for-byte. The earlier parse-and-re-serialize mask
  collapsed values JS numbers cannot represent (integers beyond 2^53,
  exponent overflow such as `1e999`, duplicate members), so different
  problem bodies could compare equal — a false PASS.
- Bodies are compared as raw bytes; the textual mask runs only on a
  strictly decoded UTF-8 problem body. Invalid UTF-8 in a problem body
  or a declared non-UTF-8 charset is INCONCLUSIVE, never a lossy
  comparison that could collapse distinct byte sequences into equality.
- Redirects are not followed (`redirect: "manual"`) and the `Location`
  header is compared exactly, so differing redirect status/target is a
  divergence even when both landing pages are equivalent. A confirmed
  status/content-type/Location mismatch is FAIL and takes precedence
  over body-encoding INCONCLUSIVE; encoding only decides when the
  metadata matches.
- Regression coverage is now twenty-two cases in
  `scripts/beta-external/canary-shadow.test.ts`: five mask-scope cases,
  four lossless-mask cases (differing >2^53 integer, differing
  exponent-overflow number, identical unrepresentable numbers still
  passing with only `instance` masked, duplicate members preserved),
  five byte-level cases (differing/identical invalid UTF-8, invalid
  UTF-8 problem body, unsupported charset, explicit charset=utf-8),
  four verdict cases (empty manifest, transport error, PASS/FAIL, and
  FAIL taking precedence over INCONCLUSIVE in the same run), and four
  redirect/metadata-precedence cases (differing/identical redirect
  targets, status and content-type mismatch under unsupported
  encoding).

