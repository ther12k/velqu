---
type: Evidence Report
title: Warm Performance Report (Throughput and Latency)
status: in_progress
milestone: M1–M2.3
---

# Warm performance report

Current gate source: `benchmarks/raw/warm/summary.json`; raw JSONL: `benchmarks/raw/warm/warm-1796250610686.jsonl`. The run uses 10s cells, concurrency 1, 10, 50, 5 independent randomized repetitions, 300 raw cells, and 0 errors.
Environment: AMD EPYC, Linux-6.18.60-instabox-x86_64-with-glibc2.41 (kernel 6.18.60-instabox). Release builds. Logging disabled across all candidates.

## Current repeated-run evidence

The table reports the median across repetitions for each candidate/route/concurrency cell. Each repetition is a separate timed cell; the reported medians are not pooled request percentiles.

| Candidate | Route | c | median p50 (μs) | median p95 (μs) | median p99 (μs) | errors |
|---|---|---:|---:|---:|---:|---:|
| elysia2 | C0 | 1 | 36.9 | 43.2 | 77.7 | 0 |
| elysia2 | C0 | 10 | 86.1 | 135.1 | 207.2 | 0 |
| elysia2 | C0 | 50 | 332.8 | 656.1 | 857.9 | 0 |
| elysia2 | C1 | 1 | 37.2 | 43.0 | 75.7 | 0 |
| elysia2 | C1 | 10 | 94.8 | 138.0 | 224.1 | 0 |
| elysia2 | C1 | 50 | 339.1 | 645.0 | 913.4 | 0 |
| elysia2 | C2 | 1 | 37.4 | 44.1 | 75.9 | 0 |
| elysia2 | C2 | 10 | 98.2 | 139.8 | 226.6 | 0 |
| elysia2 | C2 | 50 | 330.5 | 647.2 | 912.8 | 0 |
| elysia2 | C3 | 1 | 37.9 | 44.9 | 76.8 | 0 |
| elysia2 | C3 | 10 | 92.5 | 138.2 | 255.6 | 0 |
| elysia2 | C3 | 50 | 340.1 | 653.6 | 1067.8 | 0 |
| lugas | C0 | 1 | 36.8 | 43.5 | 67.4 | 0 |
| lugas | C0 | 10 | 83.3 | 132.2 | 190.8 | 0 |
| lugas | C0 | 50 | 334.6 | 659.3 | 798.9 | 0 |
| lugas | C1 | 1 | 36.8 | 44.6 | 71.7 | 0 |
| lugas | C1 | 10 | 84.7 | 133.9 | 188.6 | 0 |
| lugas | C1 | 50 | 322.4 | 640.0 | 720.7 | 0 |
| lugas | C2 | 1 | 36.7 | 43.3 | 69.7 | 0 |
| lugas | C2 | 10 | 80.1 | 133.1 | 208.0 | 0 |
| lugas | C2 | 50 | 331.7 | 659.8 | 789.0 | 0 |
| lugas | C3 | 1 | 37.3 | 44.6 | 71.5 | 0 |
| lugas | C3 | 10 | 86.8 | 134.1 | 231.8 | 0 |
| lugas | C3 | 50 | 340.7 | 649.5 | 852.9 | 0 |
| raw-bun | C0 | 1 | 37.6 | 43.5 | 75.9 | 0 |
| raw-bun | C0 | 10 | 98.6 | 138.7 | 212.9 | 0 |
| raw-bun | C0 | 50 | 340.9 | 649.1 | 801.8 | 0 |
| raw-bun | C1 | 1 | 37.1 | 43.0 | 74.2 | 0 |
| raw-bun | C1 | 10 | 100.9 | 137.6 | 215.0 | 0 |
| raw-bun | C1 | 50 | 332.8 | 648.9 | 755.4 | 0 |
| raw-bun | C2 | 1 | 37.1 | 44.3 | 78.6 | 0 |
| raw-bun | C2 | 10 | 96.5 | 136.7 | 204.6 | 0 |
| raw-bun | C2 | 50 | 349.4 | 640.6 | 799.4 | 0 |
| raw-bun | C3 | 1 | 37.0 | 43.9 | 74.4 | 0 |
| raw-bun | C3 | 10 | 95.4 | 135.2 | 214.5 | 0 |
| raw-bun | C3 | 50 | 348.5 | 629.6 | 819.3 | 0 |
| raw-rust | C0 | 1 | 35.7 | 39.7 | 53.6 | 0 |
| raw-rust | C0 | 10 | 85.7 | 154.6 | 202.5 | 0 |
| raw-rust | C0 | 50 | 365.8 | 689.7 | 832.5 | 0 |
| raw-rust | C1 | 1 | 35.3 | 40.3 | 55.2 | 0 |
| raw-rust | C1 | 10 | 84.0 | 153.3 | 200.3 | 0 |
| raw-rust | C1 | 50 | 373.8 | 687.4 | 835.9 | 0 |
| raw-rust | C2 | 1 | 35.7 | 40.3 | 54.0 | 0 |
| raw-rust | C2 | 10 | 76.4 | 141.3 | 185.7 | 0 |
| raw-rust | C2 | 50 | 376.3 | 672.9 | 812.8 | 0 |
| raw-rust | C3 | 1 | 35.4 | 39.5 | 50.8 | 0 |
| raw-rust | C3 | 10 | 83.2 | 151.2 | 199.2 | 0 |
| raw-rust | C3 | 50 | 360.2 | 676.5 | 819.2 | 0 |
| velqu | C0 | 1 | 36.6 | 40.6 | 50.2 | 0 |
| velqu | C0 | 10 | 81.7 | 132.5 | 179.2 | 0 |
| velqu | C0 | 50 | 376.1 | 715.2 | 840.2 | 0 |
| velqu | C1 | 1 | 59.5 | 70.9 | 95.0 | 0 |
| velqu | C1 | 10 | 126.7 | 209.5 | 296.6 | 0 |
| velqu | C1 | 50 | 567.5 | 901.2 | 1237.3 | 0 |
| velqu | C2 | 1 | 60.2 | 72.9 | 103.5 | 0 |
| velqu | C2 | 10 | 129.9 | 215.1 | 304.1 | 0 |
| velqu | C2 | 50 | 592.7 | 934.5 | 1229.4 | 0 |
| velqu | C3 | 1 | 64.4 | 74.7 | 112.5 | 0 |
| velqu | C3 | 10 | 151.9 | 247.2 | 341.1 | 0 |
| velqu | C3 | 50 | 670.5 | 1071.1 | 1372.2 | 0 |

## Host stability

Across the 60 cells, the slowest of 5 repetitions fell below 80% of its cell's median throughput in 9 cells and below 95% in 32 cells. A wide spread indicates interference on the host during that cell; medians limit the effect of a single slow repetition but do not remove it.

## Historical 10-second comparison

The following figures are retained as historical context from the prior single-pass 10-second run. They are not the current five-repetition gate measurements:

| Candidate | C0 c=10 | C1 c=10 | C2 c=10 | C3 c=10 |
|---|---:|---:|---:|---:|
| velqu | 125,185 req/s | 62,381 req/s | 60,231 req/s | 58,857 req/s |
| raw-rust (prebuilt) | 95,801 req/s | 102,265 req/s | 104,399 req/s | 91,990 req/s |
| raw-bun | 80,132 req/s | 97,322 req/s | 96,746 req/s | 92,672 req/s |
| elysia2 AOT | 72,049 req/s | 80,810 req/s | 81,632 req/s | 48,294 req/s |

## Architecture and scope

The repeated run reported zero errors across all cells. These measurements describe only this host, pinned versions, release builds, loopback HTTP/1.1, and the frozen fixture workloads. G0 remains IN_PROGRESS until the current evidence packet is regenerated from the final clean commit.
