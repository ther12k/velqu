/**
 * #1408 Slice 1 follow-up — sync-candidate population characterization.
 *
 * Measurement only: summarizes how many routes in a set of extracted apps
 * carry the inert `sync-candidate-v1` receipt, and their shapes. This is
 * NOT wired into the compiler pipeline and changes no behavior.
 *
 * Honest scope: a candidate is a syntactic classification under a
 * fail-closed whitelist (see classifySyncCandidate in extract.ts). It is
 * NOT proof of a non-thenable result and NOT proven Slice 2 eligibility:
 * it assumes pristine intrinsics, which this characterization does not
 * establish. Counts size the candidate population for a future Slice 2
 * decision (still HOLD); they must never be read as eligible counts.
 */
import type { RouteInfo } from "./extract";

export interface CharacterizationInput {
  label: string;
  routes: Pick<
    RouteInfo,
    "method" | "path" | "policyId" | "capabilities" | "liveness" | "syncCandidate"
  >[];
}

export interface AppCharacterization {
  label: string;
  routes: number;
  candidates: number;
  candidateRoutes: string[];
}

export interface SyncCandidateCharacterization {
  schema: "velqu-sync-candidate-characterization/1";
  /** Candidate is syntactic only; never proven-eligible (Slice 2 HOLD). */
  candidateIsProof: false;
  apps: AppCharacterization[];
  totals: {
    routes: number;
    candidates: number;
    /** candidates / routes, 0 when there are no routes. */
    candidateShare: number;
    byMethod: Record<string, number>;
    candidatesByMethod: Record<string, number>;
    policyRoutes: number;
    policyCandidates: number;
    capabilityRoutes: number;
    capabilityCandidates: number;
    livenessRoutes: number;
    livenessCandidates: number;
  };
}

function countBy(values: string[]): Record<string, number> {
  const out: Record<string, number> = {};
  for (const v of [...values].sort()) out[v] = (out[v] ?? 0) + 1;
  return out;
}

export function characterizeSyncCandidates(
  inputs: CharacterizationInput[],
): SyncCandidateCharacterization {
  const all = inputs.flatMap((i) => i.routes);
  const candidates = all.filter((r) => r.syncCandidate === "sync-candidate-v1");
  return {
    schema: "velqu-sync-candidate-characterization/1",
    candidateIsProof: false,
    apps: inputs.map((i) => ({
      label: i.label,
      routes: i.routes.length,
      candidates: i.routes.filter((r) => r.syncCandidate === "sync-candidate-v1").length,
      candidateRoutes: i.routes
        .filter((r) => r.syncCandidate === "sync-candidate-v1")
        .map((r) => `${r.method} ${r.path}`),
    })),
    totals: {
      routes: all.length,
      candidates: candidates.length,
      candidateShare: all.length === 0 ? 0 : candidates.length / all.length,
      byMethod: countBy(all.map((r) => r.method)),
      candidatesByMethod: countBy(candidates.map((r) => r.method)),
      policyRoutes: all.filter((r) => r.policyId !== null).length,
      policyCandidates: candidates.filter((r) => r.policyId !== null).length,
      capabilityRoutes: all.filter((r) => r.capabilities.length > 0).length,
      capabilityCandidates: candidates.filter((r) => r.capabilities.length > 0).length,
      livenessRoutes: all.filter((r) => r.liveness !== null).length,
      livenessCandidates: candidates.filter((r) => r.liveness !== null).length,
    },
  };
}
