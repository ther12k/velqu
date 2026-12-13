---
type: Evidence Report
title: Warm Performance Report (Throughput and Latency)
status: in_progress
milestone: M1–M2.3
---

# Warm performance report

Current gate source: `benchmarks/raw/warm/summary.json`; raw JSONL: `benchmarks/raw/warm/warm-1797166419639.jsonl`. The run uses 10s cells, concurrency 1, 10, 50, 5 independent randomized repetitions, 300 raw cells, and 0 errors.
Environment: AMD EPYC, Linux-6.18.60-instabox-x86_64-with-glibc2.41 (kernel 6.18.60-instabox). Timed latency ends when fetch returns a 200 response; the timed loop does not consume or check response bodies.

## Current repeated-run evidence

The mean pools successful request latencies across repetitions; each percentile is the median of the corresponding repetition percentiles, excluding repetitions with no successful responses. Each repetition is a separate timed cell; the reported medians are not pooled request percentiles.

| Candidate | Route | c | successful requests | measured repetitions | pooled mean (μs) | median p50 (μs) | median p95 (μs) | median p99 (μs) | errors |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|
| elysia2 | C0 | 1 | 1470655 | 5/5 | 33.9 | 35.2 | 39.8 | 63.3 | 0 |
| elysia2 | C0 | 10 | 5984428 | 5/5 | 83.5 | 80.2 | 126.3 | 168.4 | 0 |
| elysia2 | C0 | 50 | 6643023 | 5/5 | 376.3 | 317.9 | 606.5 | 794.7 | 0 |
| elysia2 | C1 | 1 | 1385402 | 5/5 | 36.0 | 35.9 | 40.9 | 67.0 | 0 |
| elysia2 | C1 | 10 | 5867175 | 5/5 | 85.1 | 79.4 | 128.1 | 173.8 | 0 |
| elysia2 | C1 | 50 | 7151235 | 5/5 | 349.5 | 305.2 | 593.6 | 792.3 | 0 |
| elysia2 | C2 | 1 | 1398849 | 5/5 | 35.7 | 35.5 | 40.4 | 62.6 | 0 |
| elysia2 | C2 | 10 | 6333139 | 5/5 | 78.9 | 66.5 | 123.8 | 162.0 | 0 |
| elysia2 | C2 | 50 | 6697008 | 5/5 | 373.2 | 323.9 | 610.1 | 822.9 | 0 |
| elysia2 | C3 | 1 | 1368042 | 5/5 | 36.5 | 35.9 | 41.4 | 69.3 | 0 |
| elysia2 | C3 | 10 | 5736831 | 5/5 | 87.1 | 84.6 | 128.3 | 178.6 | 0 |
| elysia2 | C3 | 50 | 6861664 | 5/5 | 364.3 | 319.9 | 606.8 | 929.5 | 0 |
| lugas | C0 | 1 | 1409461 | 5/5 | 35.4 | 35.4 | 40.7 | 62.5 | 0 |
| lugas | C0 | 10 | 6131032 | 5/5 | 81.5 | 75.5 | 126.3 | 160.2 | 0 |
| lugas | C0 | 50 | 7098828 | 5/5 | 352.1 | 306.2 | 595.2 | 663.9 | 0 |
| lugas | C1 | 1 | 1352857 | 5/5 | 36.9 | 35.7 | 40.9 | 62.2 | 0 |
| lugas | C1 | 10 | 5823302 | 5/5 | 85.8 | 81.9 | 128.4 | 164.7 | 0 |
| lugas | C1 | 50 | 7185870 | 5/5 | 347.8 | 306.0 | 605.2 | 682.3 | 0 |
| lugas | C2 | 1 | 1471025 | 5/5 | 33.9 | 35.2 | 40.7 | 64.1 | 0 |
| lugas | C2 | 10 | 7245663 | 5/5 | 68.9 | 71.8 | 121.9 | 155.0 | 0 |
| lugas | C2 | 50 | 7762813 | 5/5 | 322.0 | 294.4 | 584.9 | 673.8 | 0 |
| lugas | C3 | 1 | 1372135 | 5/5 | 36.4 | 36.1 | 42.7 | 71.2 | 0 |
| lugas | C3 | 10 | 5832087 | 5/5 | 85.7 | 87.8 | 124.2 | 165.2 | 0 |
| lugas | C3 | 50 | 6769706 | 5/5 | 369.2 | 322.5 | 601.2 | 698.8 | 0 |
| raw-bun | C0 | 1 | 1498272 | 5/5 | 33.3 | 35.7 | 40.7 | 61.0 | 0 |
| raw-bun | C0 | 10 | 6089635 | 5/5 | 82.0 | 90.1 | 128.8 | 172.7 | 0 |
| raw-bun | C0 | 50 | 7111236 | 5/5 | 351.5 | 330.7 | 594.9 | 680.8 | 0 |
| raw-bun | C1 | 1 | 1356732 | 5/5 | 36.8 | 36.1 | 40.8 | 64.3 | 0 |
| raw-bun | C1 | 10 | 6303746 | 5/5 | 79.2 | 75.2 | 124.9 | 167.6 | 0 |
| raw-bun | C1 | 50 | 6959947 | 5/5 | 359.1 | 335.7 | 606.9 | 703.5 | 0 |
| raw-bun | C2 | 1 | 1415055 | 5/5 | 35.3 | 35.9 | 41.7 | 64.1 | 0 |
| raw-bun | C2 | 10 | 5707662 | 5/5 | 87.5 | 89.3 | 128.5 | 168.9 | 0 |
| raw-bun | C2 | 50 | 7040735 | 5/5 | 355.0 | 318.7 | 594.2 | 683.6 | 0 |
| raw-bun | C3 | 1 | 1434116 | 5/5 | 34.8 | 35.6 | 41.1 | 60.1 | 0 |
| raw-bun | C3 | 10 | 5643797 | 5/5 | 88.5 | 85.8 | 130.6 | 179.4 | 0 |
| raw-bun | C3 | 50 | 6955536 | 5/5 | 359.4 | 326.8 | 584.5 | 682.3 | 0 |
| raw-rust | C0 | 1 | 1918703 | 5/5 | 26.0 | 24.9 | 36.8 | 43.7 | 0 |
| raw-rust | C0 | 10 | 5960487 | 5/5 | 83.8 | 77.2 | 140.1 | 173.4 | 0 |
| raw-rust | C0 | 50 | 6662579 | 5/5 | 375.2 | 361.4 | 640.0 | 779.9 | 0 |
| raw-rust | C1 | 1 | 1577445 | 5/5 | 31.6 | 34.1 | 37.7 | 46.3 | 0 |
| raw-rust | C1 | 10 | 5736322 | 5/5 | 87.1 | 80.5 | 144.0 | 180.6 | 0 |
| raw-rust | C1 | 50 | 7420515 | 5/5 | 336.8 | 335.0 | 611.1 | 761.0 | 0 |
| raw-rust | C2 | 1 | 1690957 | 5/5 | 29.5 | 33.8 | 37.2 | 45.4 | 0 |
| raw-rust | C2 | 10 | 5846776 | 5/5 | 85.4 | 79.1 | 143.5 | 177.6 | 0 |
| raw-rust | C2 | 50 | 6747191 | 5/5 | 370.5 | 355.1 | 606.0 | 756.8 | 0 |
| raw-rust | C3 | 1 | 1828866 | 5/5 | 27.3 | 26.0 | 36.5 | 45.9 | 0 |
| raw-rust | C3 | 10 | 6091932 | 5/5 | 82.0 | 75.6 | 139.9 | 177.8 | 0 |
| raw-rust | C3 | 50 | 7294231 | 5/5 | 342.7 | 344.4 | 630.5 | 768.7 | 0 |
| velqu | C0 | 1 | 1899745 | 5/5 | 26.2 | 26.5 | 37.2 | 43.5 | 0 |
| velqu | C0 | 10 | 6368981 | 5/5 | 78.4 | 77.6 | 122.4 | 162.1 | 0 |
| velqu | C0 | 50 | 6837030 | 5/5 | 365.6 | 339.8 | 671.4 | 751.4 | 0 |
| velqu | C1 | 1 | 1086028 | 5/5 | 45.9 | 46.5 | 64.3 | 76.8 | 0 |
| velqu | C1 | 10 | 4310234 | 5/5 | 115.9 | 124.5 | 197.9 | 247.2 | 0 |
| velqu | C1 | 50 | 4906421 | 5/5 | 509.5 | 492.6 | 777.8 | 1022.9 | 0 |
| velqu | C2 | 1 | 996794 | 5/5 | 50.1 | 54.0 | 65.0 | 80.3 | 0 |
| velqu | C2 | 10 | 3907854 | 5/5 | 127.9 | 120.8 | 199.1 | 256.1 | 0 |
| velqu | C2 | 50 | 4830488 | 5/5 | 517.5 | 520.4 | 814.4 | 1071.7 | 0 |
| velqu | C3 | 1 | 993704 | 5/5 | 50.2 | 49.5 | 64.8 | 75.9 | 0 |
| velqu | C3 | 10 | 3615120 | 5/5 | 138.2 | 128.2 | 221.7 | 281.9 | 0 |
| velqu | C3 | 50 | 4224579 | 5/5 | 591.7 | 589.4 | 968.9 | 1225.3 | 0 |

## Host stability

Across the 60 cells, the slowest of 5 repetitions fell below 80% of its cell's median throughput in 1 cells and below 95% in 37 cells. A wide spread indicates interference on the host during that cell; medians limit the effect of a single slow repetition but do not remove it.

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
