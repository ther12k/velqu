---
type: Evidence Report
title: Cold-Start Report (process → first valid response)
status: in_progress
milestone: M0–M2.3
---

# Cold-start report

## Current gate evidence

Run `cold-1796250436608` compares elysia2, raw-bun, raw-rust, velqu with 60 fresh-process samples per cell (28 cells, 1680 rows, 0 failures/timeouts). Raw JSONL: `benchmarks/raw/cold-start/cold-1796250436608.jsonl`.

| Candidate | Class | Route | p50 total (ms) | p95 total (ms) | p99 total (ms) | failures |
|---|---|---|---:|---:|---:|---:|
| velqu | C0 | health.live | 3.363 | 3.696 | 3.766 | 0 |
| velqu | C1 | js.text | 3.351 | 3.736 | 3.963 | 0 |
| velqu | C2 | js.json | 3.480 | 3.905 | 4.391 | 0 |
| velqu | C3 | hello.get | 3.420 | 3.795 | 3.822 | 0 |
| velqu | C3b | users.create | 3.452 | 3.807 | 3.935 | 0 |
| velqu | C4 | users.get | 3.680 | 4.228 | 4.749 | 0 |
| velqu | C5 | async.timer | 14.564 | 15.086 | 15.176 | 0 |
| raw-rust | C0 | health.live | 0.900 | 1.187 | 1.244 | 0 |
| raw-rust | C1 | js.text | 0.916 | 1.148 | 1.177 | 0 |
| raw-rust | C2 | js.json | 0.956 | 1.294 | 1.361 | 0 |
| raw-rust | C3 | hello.get | 0.923 | 1.215 | 1.228 | 0 |
| raw-rust | C3b | users.create | 0.984 | 1.345 | 1.378 | 0 |
| raw-rust | C4 | users.get | 0.943 | 1.224 | 1.241 | 0 |
| raw-rust | C5 | async.timer | 12.095 | 12.597 | 12.886 | 0 |
| raw-bun | C0 | health.live | 4.304 | 5.179 | 5.381 | 0 |
| raw-bun | C1 | js.text | 4.335 | 5.391 | 5.504 | 0 |
| raw-bun | C2 | js.json | 4.407 | 5.186 | 5.231 | 0 |
| raw-bun | C3 | hello.get | 4.410 | 5.231 | 5.480 | 0 |
| raw-bun | C3b | users.create | 4.772 | 5.569 | 5.614 | 0 |
| raw-bun | C4 | users.get | 4.481 | 5.241 | 5.390 | 0 |
| raw-bun | C5 | async.timer | 14.783 | 15.707 | 15.935 | 0 |
| elysia2 | C0 | health.live | 51.596 | 55.689 | 57.179 | 0 |
| elysia2 | C1 | js.text | 51.833 | 55.687 | 56.994 | 0 |
| elysia2 | C2 | js.json | 52.088 | 56.698 | 58.532 | 0 |
| elysia2 | C3 | hello.get | 74.877 | 82.154 | 83.349 | 0 |
| elysia2 | C3b | users.create | 75.261 | 81.224 | 82.140 | 0 |
| elysia2 | C4 | users.get | 74.292 | 80.613 | 82.437 | 0 |
| elysia2 | C5 | async.timer | 87.060 | 92.552 | 93.977 | 0 |

This comparison covers only the classes and candidates listed above.

## Startup profile

The 10,000-route startup profile is recorded at `benchmarks/raw/profiles/startup-10000.json`. The generated fixture contains 10,001 routes because it retains the health route plus 10,000 generated routes. The ready-line-bounded capture reports 1038.7 ms total: pack.load 995.574 ms, router.build 3.257 ms, config.resolve 0.036 ms, engine.spawn 0.017 ms, bundle.load 39.453 ms, listen 0.114 ms. Allocator instrumentation captured 8090809 mallocs, 20545 callocs, 516011 reallocs, and 8111297 frees. These counts describe startup only. Linux `perf` counters were not captured (wall-clock capture).

## Historical competitor comparison

The following earlier comparison remains historical context only and is not part of the current repeated gate run. It must not be read as a fresh competitor sample set:

| Class | Velqu p95 (ms) | Raw Rust p95 (ms) | Raw Bun p95 (ms) | Elysia 2 AOT p95 (ms) |
|---|---:|---:|---:|---:|
| C0 native liveness | 5.8 | 3.1 | 23.8 | 141.8 |
| C1 JS plaintext | 4.2 | 4.3 | 21.6 | 155.7 |
| C2 JS small JSON | 5.5 | 5.1 | 36.5 | 136.6 |
| C3 validated path | 5.0 | 3.3 | 23.2 | 180.2 |
| C4 policy + validation | 5.6 | 2.8 | 29.1 | 173.3 |

## Route-count scaling

The route-count suite uses 40 fresh processes per cell, randomized candidate/size order (seed 2322287708, run route-count-1796250472171), and reports failures per cell. Raw and summary artifacts: `benchmarks/raw/route-count/route-count-1796250610619.jsonl` and `benchmarks/raw/route-count/summary.json`.

| Candidate | 25 routes p50 | 100 routes p50 | 1,000 routes p50 | 5,000 routes p50 | 10,000 routes p50 | 10,000 p95 | 10,000 RSS |
|---|---:|---:|---:|---:|---:|---:|---:|
| elysia2 | 81.291ms | 81.811ms | 101.245ms | 153.631ms | 217.519ms | 235.472ms | 95.5 MB |
| velqu (bytecode) | 3.981ms | 7.813ms | 69.56ms | 394.606ms | 847.864ms | 865.572ms | 306.8 MB |
| velqu (source) | 4.65ms | 8.82ms | 71.42ms | 397.232ms | 857.378ms | 881.026ms | 307.1 MB |
| raw-bun | 4.894ms | 4.707ms | 5.005ms | 4.929ms | 4.965ms | 5.449ms | 18.9 MB |

These are observations for this host and fixture, not universal performance claims. Binary QPack v2 remains the planned lever for reducing JSON-pack parsing cost.

## Scope

These numbers describe only this host, pinned versions, release builds, loopback HTTP/1.1, and the frozen fixture workloads. G0 remains IN_PROGRESS until the current evidence packet is regenerated from the final clean commit.
