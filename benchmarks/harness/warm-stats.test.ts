/**
 * Warm latency statistics unit tests — deterministic samples, with no servers.
 */
import { describe, expect, test } from "bun:test";
import { summarizeWarmLatencies } from "./warm-stats";

describe("warm latency statistics", () => {
  test("summarizes unsorted samples using the arithmetic mean and rounded ranks", () => {
    const summary = summarizeWarmLatencies([5.125, 1.125, 3.125, 2.125]);

    expect(summary).toMatchObject({
      meanUs: 2.875,
      latencySumUs: 11.5,
      successfulRequests: 4,
      p50Us: 3.1,
      p95Us: 5.1,
      p99Us: 5.1,
    });
  });

  test("selects percentile ranks numerically across a larger unsorted distribution", () => {
    // Multiplication by 37 permutes the integers from 0 to 99.
    const latencies = Array.from({ length: 100 }, (_, i) => (i * 37) % 100);
    const summary = summarizeWarmLatencies(latencies);

    expect(summary).toMatchObject({
      meanUs: 49.5,
      latencySumUs: 4950,
      successfulRequests: 100,
      p50Us: 50, // round(0.5 * 99) = 50, not the arithmetic mean or lower median
      p95Us: 94, // round(0.95 * 99) = 94
      p99Us: 98, // round(0.99 * 99) = 98, not the maximum
    });
  });

  test("rounds percentile rank ties upward", () => {
    const latencies = Array.from({ length: 51 }, (_, i) => 50 - i);
    const summary = summarizeWarmLatencies(latencies);

    expect(summary.p50Us).toBe(25);
    expect(summary.p95Us).toBe(48); // round(0.95 * 50) = round(47.5)
    expect(summary.p99Us).toBe(50); // round(0.99 * 50) = round(49.5)
  });

  test("preserves fractional sum and unrounded mean", () => {
    const summary = summarizeWarmLatencies([0.0625, 0.25, 0.125]);

    expect(summary).toMatchObject({
      meanUs: 0.4375 / 3,
      latencySumUs: 0.4375,
      successfulRequests: 3,
      p50Us: 0.1,
      p95Us: 0.3,
      p99Us: 0.3,
    });
  });

  for (const { sample, rounded } of [
    { sample: 0.04, rounded: 0 },
    { sample: 1.24, rounded: 1.2 },
    { sample: 1.25, rounded: 1.3 },
    { sample: 1.26, rounded: 1.3 },
  ]) {
    test(`rounds all percentiles for the singleton ${sample} to ${rounded}µs`, () => {
      const summary = summarizeWarmLatencies([sample]);

      expect(summary).toMatchObject({
        meanUs: sample,
        latencySumUs: sample,
        successfulRequests: 1,
        p50Us: rounded,
        p95Us: rounded,
        p99Us: rounded,
      });
    });
  }

  test("accepts an all-zero distribution and counts every request", () => {
    expect(summarizeWarmLatencies([0, 0, 0])).toMatchObject({
      meanUs: 0,
      latencySumUs: 0,
      successfulRequests: 3,
      p50Us: 0,
      p95Us: 0,
      p99Us: 0,
    });
  });

  test("retains an empty distribution without fabricating latency statistics", () => {
    expect(summarizeWarmLatencies([])).toEqual({
      meanUs: null, latencySumUs: 0, successfulRequests: 0, p50Us: null, p95Us: null, p99Us: null,
    });
  });

  test("rejects finite samples whose sum overflows", () => {
    expect(() => summarizeWarmLatencies([Number.MAX_VALUE, Number.MAX_VALUE])).toThrow();
  });

  for (const { name, sample } of [
    { name: "NaN", sample: NaN },
    { name: "positive infinity", sample: Infinity },
    { name: "negative infinity", sample: -Infinity },
    { name: "a negative value", sample: -1 },
    { name: "the smallest negative nonzero value", sample: -Number.MIN_VALUE },
  ]) {
    test(`rejects ${name} among otherwise valid samples`, () => {
      expect(() => summarizeWarmLatencies([1, sample, 0])).toThrow();
    });
  }
});
