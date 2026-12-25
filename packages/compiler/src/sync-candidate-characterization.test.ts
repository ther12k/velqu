/**
 * #1408 Slice 1 follow-up — candidate population characterization.
 *
 * Pins the measured candidate population across the repo's own example /
 * fixture apps so population drift is a conscious, reviewed change.
 * Candidate ≠ proven: these counts size the syntactic candidate class
 * only (pristine-intrinsics assumption unproven); Slice 2 stays HOLD.
 */
import { describe, it, expect } from "bun:test";
import { join } from "node:path";
import { extractApp } from "./extract";
import { characterizeSyncCandidates } from "./sync-candidate-characterization";

const repoRoot = join(import.meta.dir, "..", "..", "..");
const APPS: Array<[string, string]> = [
  ["examples/proof", "examples/proof/src/app.ts"],
  ["examples/c1-probe", "examples/c1-probe/src/app.ts"],
  ["examples/browser-demo", "examples/browser-demo/src/app.ts"],
  ["conformance/browser/fixture-app", "conformance/browser/fixture-app/src/app.ts"],
];

describe("#1408 sync-candidate characterization (repo apps)", () => {
  const result = characterizeSyncCandidates(
    APPS.map(([label, rel]) => ({ label, routes: extractApp(join(repoRoot, rel)).routes })),
  );

  it("candidate is explicitly not proof", () => {
    expect(result.candidateIsProof).toBe(false);
    expect(result.schema).toBe("velqu-sync-candidate-characterization/1");
  });

  it("measured population: 7 candidates of 38 routes", () => {
    expect(result.totals.routes).toBe(38);
    expect(result.totals.candidates).toBe(7);
    expect(result.totals.candidateShare).toBeCloseTo(7 / 38, 10);
    expect(result.totals.byMethod).toEqual({ DELETE: 1, GET: 30, PATCH: 1, POST: 6 });
    expect(result.totals.candidatesByMethod).toEqual({ GET: 6, POST: 1 });
  });

  it("per-app counts and candidate routes", () => {
    expect(result.apps).toEqual([
      {
        label: "examples/proof",
        routes: 24,
        candidates: 2,
        candidateRoutes: ["GET /js-text", "GET /js-json"],
      },
      {
        label: "examples/c1-probe",
        routes: 5,
        candidates: 2,
        candidateRoutes: ["GET /diag/text-async", "GET /diag/json-async"],
      },
      { label: "examples/browser-demo", routes: 2, candidates: 0, candidateRoutes: [] },
      {
        label: "conformance/browser/fixture-app",
        routes: 7,
        candidates: 3,
        candidateRoutes: ["POST /echo", "GET /param/:name", "GET /query-echo"],
      },
    ]);
  });

  it("policy and capability routes are never candidates (by construction)", () => {
    expect(result.totals.policyRoutes).toBe(2);
    expect(result.totals.policyCandidates).toBe(0);
    expect(result.totals.capabilityRoutes).toBe(3);
    expect(result.totals.capabilityCandidates).toBe(0);
    expect(result.totals.livenessRoutes).toBe(9);
    // Literal-response routes can be both native-liveness and candidate;
    // the receipt is still inert metadata either way.
    expect(result.totals.livenessCandidates).toBe(4);
  });

  it("empty input is a zero population, not NaN", () => {
    const empty = characterizeSyncCandidates([]);
    expect(empty.totals.routes).toBe(0);
    expect(empty.totals.candidateShare).toBe(0);
  });
});
