---
type: Evidence Report
title: Cold-Start Report (process → first valid response)
status: in_progress
milestone: M0–M2.3
---

# Cold-start report

## Current gate evidence

Run `cold-1797166254399` compares elysia2, raw-bun, raw-rust, velqu with 60 fresh-process samples per cell (28 cells, 1680 rows, 0 failures/timeouts). Raw JSONL: `benchmarks/raw/cold-start/cold-1797166254399.jsonl`.

| Candidate | Class | Route | p50 total (ms) | p95 total (ms) | p99 total (ms) | failures |
|---|---|---|---:|---:|---:|---:|
| velqu | C0 | health.live | 3.060 | 3.591 | 3.743 | 0 |
| velqu | C1 | js.text | 3.133 | 3.592 | 3.764 | 0 |
| velqu | C2 | js.json | 3.143 | 3.665 | 3.764 | 0 |
| velqu | C3 | hello.get | 3.129 | 3.567 | 3.675 | 0 |
| velqu | C3b | users.create | 3.229 | 3.709 | 3.908 | 0 |
| velqu | C4 | users.get | 3.358 | 3.957 | 4.755 | 0 |
| velqu | C5 | async.timer | 14.295 | 14.829 | 15.098 | 0 |
| raw-rust | C0 | health.live | 0.846 | 1.317 | 1.403 | 0 |
| raw-rust | C1 | js.text | 0.827 | 1.304 | 1.418 | 0 |
| raw-rust | C2 | js.json | 0.919 | 1.192 | 1.247 | 0 |
| raw-rust | C3 | hello.get | 0.922 | 1.187 | 1.453 | 0 |
| raw-rust | C3b | users.create | 0.916 | 1.235 | 1.470 | 0 |
| raw-rust | C4 | users.get | 0.899 | 1.238 | 1.262 | 0 |
| raw-rust | C5 | async.timer | 12.033 | 12.352 | 12.413 | 0 |
| raw-bun | C0 | health.live | 4.067 | 4.811 | 4.958 | 0 |
| raw-bun | C1 | js.text | 3.937 | 5.069 | 5.345 | 0 |
| raw-bun | C2 | js.json | 4.332 | 5.514 | 5.652 | 0 |
| raw-bun | C3 | hello.get | 4.348 | 4.988 | 5.125 | 0 |
| raw-bun | C3b | users.create | 4.093 | 4.985 | 5.098 | 0 |
| raw-bun | C4 | users.get | 4.012 | 4.898 | 5.001 | 0 |
| raw-bun | C5 | async.timer | 14.201 | 15.253 | 15.700 | 0 |
| elysia2 | C0 | health.live | 46.710 | 49.367 | 50.458 | 0 |
| elysia2 | C1 | js.text | 45.353 | 50.911 | 51.754 | 0 |
| elysia2 | C2 | js.json | 45.945 | 49.999 | 51.830 | 0 |
| elysia2 | C3 | hello.get | 67.734 | 72.361 | 73.984 | 0 |
| elysia2 | C3b | users.create | 66.703 | 73.246 | 74.077 | 0 |
| elysia2 | C4 | users.get | 68.193 | 73.907 | 76.206 | 0 |
| elysia2 | C5 | async.timer | 81.070 | 85.765 | 86.725 | 0 |

This comparison covers only the classes and candidates listed above.

## Startup profile

The 10,000-route startup profile is recorded at `benchmarks/raw/profiles/startup-10000.json`. The generated fixture contains 10,001 routes because it retains the health route plus 10,000 generated routes. The ready-line-bounded capture reports 881.8 ms total: pack.load 844.512 ms, router.build 2.791 ms, config.resolve 0.033 ms, engine.spawn 0.026 ms, bundle.load 34.160 ms, listen 0.054 ms. Allocator instrumentation captured 8090833 mallocs, 20545 callocs, 516011 reallocs, and 8111321 frees. These counts describe startup only. Linux `perf` counters were not captured (wall-clock capture).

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

The route-count suite uses 40 fresh processes per cell, randomized candidate/size order (seed 3670655164, run route-count-1797166286795), and reports failures per cell. Raw and summary artifacts: `benchmarks/raw/route-count/route-count-1797166419576.jsonl` and `benchmarks/raw/route-count/summary.json`.

| Candidate | 25 routes p50 | 100 routes p50 | 1,000 routes p50 | 5,000 routes p50 | 10,000 routes p50 | 10,000 p95 | 10,000 RSS |
|---|---:|---:|---:|---:|---:|---:|---:|
| raw-bun | 4.74ms | 4.737ms | 4.464ms | 4.725ms | 4.828ms | 5.343ms | 18.9 MB |
| velqu (source) | 4.376ms | 8.189ms | 67.584ms | 384.009ms | 830.711ms | 857.107ms | 307.3 MB |
| velqu (bytecode) | 3.689ms | 7.477ms | 66.898ms | 384.794ms | 817.575ms | 849.644ms | 306.9 MB |
| elysia2 | 73.596ms | 74.49ms | 91.5ms | 139.857ms | 194.783ms | 210.256ms | 95.7 MB |

These are observations for this host and fixture, not universal performance claims. Binary QPack v2 remains the planned lever for reducing JSON-pack parsing cost.

## Scope

These numbers describe only this host, pinned versions, release builds, loopback HTTP/1.1, and the frozen fixture workloads. G0 remains IN_PROGRESS until the current evidence packet is regenerated from the final clean commit.
