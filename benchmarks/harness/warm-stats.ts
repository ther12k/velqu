/** Summarize successful request latencies in microseconds, sorting samples in place.
 * An empty sample has zero successes and no mean or percentiles. */
export function summarizeWarmLatencies(latenciesUs: number[]): {
  meanUs: number | null;
  latencySumUs: number;
  successfulRequests: number;
  p50Us: number | null;
  p95Us: number | null;
  p99Us: number | null;
} {
  if (latenciesUs.length === 0) {
    return { meanUs: null, latencySumUs: 0, successfulRequests: 0, p50Us: null, p95Us: null, p99Us: null };
  }

  let latencySumUs = 0;
  for (const latencyUs of latenciesUs) {
    if (!Number.isFinite(latencyUs) || latencyUs < 0) {
      throw new Error("Latency samples must be finite and non-negative");
    }
    latencySumUs += latencyUs;
  }
  if (!Number.isFinite(latencySumUs)) {
    throw new Error("Latency sum must be finite");
  }

  const sorted = latenciesUs.sort((a, b) => a - b);
  const p = (q: number) => Math.round((sorted[Math.min(sorted.length - 1, Math.round(q * (sorted.length - 1)))] ?? 0) * 10) / 10;

  return {
    meanUs: latencySumUs / latenciesUs.length,
    latencySumUs,
    successfulRequests: latenciesUs.length,
    p50Us: p(0.5),
    p95Us: p(0.95),
    p99Us: p(0.99),
  };
}
