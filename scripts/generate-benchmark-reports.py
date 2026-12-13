#!/usr/bin/env python3
"""Generate or check benchmark reports from the current JSON evidence."""
import json
import statistics
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]


def load(rel):
    return json.loads((ROOT / rel).read_text())


def rel_raw(value):
    path = Path(value)
    if not path.is_absolute():
        path = ROOT / path
    try:
        return str(path.resolve().relative_to(ROOT))
    except ValueError:
        return str(path)


def fmt(value):
    return f"{value:.3f}"


def profile_summary():
    data = load("benchmarks/raw/profiles/startup-10000.json")
    stages = {stage["stage"]: stage["ms"] for stage in data.get("startupStages", [])}
    allocation = data.get("allocation", {})
    counts = allocation.get("counts", {})
    return data, stages, allocation, counts


def cold_report():
    data = load("benchmarks/raw/cold-start/summary.json")
    profile, stages, allocation, counts = profile_summary()
    rows = data["results"]
    raw = rel_raw(rows[0]["raw"])
    ready = profile.get("ready", {})
    candidates = {row['candidate'] for row in rows}
    comparative = len(candidates) > 1
    failures = sum(row['failures'] for row in rows)
    if comparative:
        capture = f"Run `{data['runId']}` compares {', '.join(sorted(candidates))} with "
        outcome = f"{failures} failures/timeouts"
        scope = "This comparison covers only the classes and candidates listed above."
    else:
        capture = f"Run `{data['runId']}` is a Velqu-only gate run with "
        outcome = f"{failures or 'zero'} failures/timeouts"
        scope = "This run is gate evidence for repeatability and correctness, not a fresh competitor cold-start comparison."
    unit = "cell" if comparative else "class"
    candidate_column = " Candidate |" if comparative else ""
    candidate_separator = "---|" if comparative else ""
    if ready.get("event") == "ready" and stages:
        startup = (
            f"The ready-line-bounded capture reports {ready['startupMs']:.1f} ms total: "
            + ", ".join(f"{stage} {ms:.3f} ms" for stage, ms in stages.items()) + ". "
        )
        if allocation.get("status") == "captured":
            startup += (
                f"Allocator instrumentation captured {counts['mallocCalls']} mallocs, {counts['callocCalls']} callocs, "
                f"{counts['reallocCalls']} reallocs, and {counts['freeCalls']} frees. "
                "These counts describe startup only. "
            )
        startup += ("Linux `perf` counters were captured." if profile.get("perfStat") else
                    f"Linux `perf` counters were not captured ({profile.get('perfUnavailable', 'wall-clock capture')}).")
    else:
        startup = "The retained profile has no valid runtime readiness event. It does not establish a startup time or allocator counts."
    lines = [
        "---",
        "type: Evidence Report",
        "title: Cold-Start Report (process → first valid response)",
        "status: in_progress",
        "milestone: M0–M2.3",
        "---",
        "",
        "# Cold-start report",
        "",
        "## Current gate evidence",
        "",
        f"{capture}{data['samplesPer']} fresh-process samples "
        f"per {unit} ({len(rows)} cells, {len(rows) * data['samplesPer']} rows, {outcome}). "
        f"Raw JSONL: `{raw}`.",
        "",
        f"|{candidate_column} Class | Route | p50 total (ms) | p95 total (ms) | p99 total (ms) | failures |",
        f"|{candidate_separator}---|---|---:|---:|---:|---:|",
    ]
    for row in rows:
        total = row["total"]
        candidate = f" {row['candidate']} |" if comparative else ""
        lines.append(
            f"|{candidate} {row['class']} | {row['routeId']} | {fmt(total['p50'])} | "
            f"{fmt(total['p95'])} | {fmt(total['p99'])} | {row['failures']} |"
        )
    lines += [
        "",
        scope,
        "",
        "## Startup profile",
        "",
        f"The 10,000-route startup profile is recorded at `benchmarks/raw/profiles/startup-10000.json`. "
        f"The generated fixture contains 10,001 routes because it retains the health route plus 10,000 generated routes. "
        f"{startup}",
        "",
        "## Historical competitor comparison",
        "",
        "The following earlier comparison remains historical context only and is not part of the current repeated gate run. "
        "It must not be read as a fresh competitor sample set:",
        "",
        "| Class | Velqu p95 (ms) | Raw Rust p95 (ms) | Raw Bun p95 (ms) | Elysia 2 AOT p95 (ms) |",
        "|---|---:|---:|---:|---:|",
        "| C0 native liveness | 5.8 | 3.1 | 23.8 | 141.8 |",
        "| C1 JS plaintext | 4.2 | 4.3 | 21.6 | 155.7 |",
        "| C2 JS small JSON | 5.5 | 5.1 | 36.5 | 136.6 |",
        "| C3 validated path | 5.0 | 3.3 | 23.2 | 180.2 |",
        "| C4 policy + validation | 5.6 | 2.8 | 29.1 | 173.3 |",
        "",
        "## Route-count scaling",
        "",
        *route_count_section(),
        "",
        "## Scope",
        "",
        "These numbers describe only this host, pinned versions, release builds, loopback HTTP/1.1, and the frozen fixture workloads. G0 remains IN_PROGRESS until the current evidence packet is regenerated from the final clean commit.",
        "",
    ]
    return "\n".join(lines)


def route_count_section():
    """M26-010-A: the route-count ladder, generated from the committed
    summary (no hand-edited numbers). Falls back to a disclosure note
    when the summary predates the five-size ladder."""
    data = load("benchmarks/raw/route-count/summary.json")
    results = data.get("results", [])
    sizes = sorted({r.get("routes") for r in results if r.get("routes")})
    candidates = []
    for r in results:
        if r.get("candidate") not in candidates:
            candidates.append(r.get("candidate"))
    lines = [
        f"The route-count suite uses {data.get('samples')} fresh processes per cell, "
        f"randomized candidate/size order (seed {data.get('seed')}, run {data.get('runId')}), "
        f"and reports failures per cell. Raw and summary artifacts: "
        f"`{data.get('raw')}` and `benchmarks/raw/route-count/summary.json`.",
        "",
    ]
    if len(sizes) < 5:
        lines += [
            f"NOTE: this summary covers {len(sizes)} sizes ({', '.join(str(s) for s in sizes)}); "
            "the M26-010-A five-size ladder (25/100/1,000/5,000/10,000) evidence supersedes it.",
            "",
        ]
    header = "| Candidate | " + " | ".join(f"{s:,} routes p50" for s in sizes) + f" | {sizes[-1]:,} p95 | {sizes[-1]:,} RSS |"
    sep = "|---|" + "---:|" * (len(sizes) + 2)
    lines.append(header)
    lines.append(sep)
    for cand in candidates:
        cells = []
        top95 = toprss = None
        for s in sizes:
            row = next((r for r in results if r.get("candidate") == cand and r.get("routes") == s), None)
            if row is None:
                cells.append("n/a")
                continue
            cells.append(f"{row.get('p50Ms')}ms")
            if s == sizes[-1]:
                top95 = row.get("p95Ms")
                toprss = row.get("rssP50Kb")
        rss = f"{(toprss or 0) / 1024:.1f} MB" if toprss else "n/a"
        lines.append(f"| {cand} | " + " | ".join(cells) + f" | {top95}ms | {rss} |")
    lines += [
        "",
        "These are observations for this host and fixture, not universal performance claims. "
        "Binary QPack v2 remains the planned lever for reducing JSON-pack parsing cost.",
    ]
    return lines


def warm_report():
    data = load("benchmarks/raw/warm/summary.json")
    rows = data["results"]
    grouped = {}
    for row in rows:
        key = (row["candidate"], row["routeId"], row["concurrency"])
        grouped.setdefault(key, []).append(row)
    errors = sum(row.get("errors", 0) for row in rows)
    has_mean = data["format"] == "velqu-warm-load-v5-latency-mean"
    legacy = data["format"] not in (
        "velqu-warm-load-v4-randomized-repetitions", "velqu-warm-load-v5-latency-mean",
    )
    if legacy:
        host = "13th Gen Intel Core i5-13420H, Linux 7.0.0-28-generic x86_64"
        scope = "Velqu executes on exactly one QuickJS worker for this milestone; multi-worker scaling is scheduled for M3. "
        duration_note = (
            f"Each repetition is a separate {data['durationSec']}s timed cell; the reported medians are not pooled request percentiles."
        )
    else:
        environment = load("benchmarks/manifest.json")["environment"]
        host = f"{environment['cpu']}, {environment['platform']} (kernel {environment['kernel']})"
        scope = ""
        duration_note = "Each repetition is a separate timed cell; the reported medians are not pooled request percentiles."
    if has_mean:
        description = (
            "The mean pools successful request latencies across repetitions; each percentile is the "
            "median of the corresponding repetition percentiles, excluding repetitions with no successful responses. "
            + duration_note
        )
        measurement = (
            "Environment: " + host + ". Timed latency ends when fetch returns a 200 response; "
            "the timed loop does not consume or check response bodies."
        )
        mean_header = " successful requests | measured repetitions | pooled mean (μs) |"
        mean_separator = "---:|---:|---:|"
    else:
        description = "The table reports the median across repetitions for each candidate/route/concurrency cell. " + duration_note
        measurement = f"Environment: {host}. Release builds. Logging disabled across all candidates."
        mean_header = mean_separator = ""
    empty_repetitions = sum(r["successfulRequests"] == 0 for r in rows) if has_mean else 0
    noun = "repetition has" if empty_repetitions == 1 else "repetitions have"
    warning = ([f"WARNING: {empty_repetitions} {noun} no successful response; "
                "this run is not valid benchmark evidence.", ""] if empty_repetitions else [])
    lines = [
        "---",
        "type: Evidence Report",
        "title: Warm Performance Report (Throughput and Latency)",
        "status: in_progress",
        "milestone: M1–M2.3",
        "---",
        "",
        "# Warm performance report",
        "",
        f"Current gate source: `benchmarks/raw/warm/summary.json`; raw JSONL: `{rel_raw(data['raw'])}`. "
        f"The run uses {data['durationSec']}s cells, concurrency {', '.join(map(str, data['concurrencyLevels']))}, "
        f"{data['repetitions']} independent randomized repetitions, {len(rows)} raw cells, and {errors} errors.",
        measurement,
        "",
        *warning,
        "## Current repeated-run evidence",
        "",
        description,
        "",
        f"| Candidate | Route | c |{mean_header} median p50 (μs) | median p95 (μs) | median p99 (μs) | errors |",
        f"|---|---|---:|{mean_separator}---:|---:|---:|---:|",
    ]
    for key in sorted(grouped):
        candidate, route, concurrency = key
        group = grouped[key]
        if has_mean:
            measured = [r for r in group if r["successfulRequests"] > 0]
            successes = sum(r["successfulRequests"] for r in measured)
            mean = f"{sum(r['latencySumUs'] for r in measured) / successes:.1f}" if successes else "n/a"
            mean_values = f"{successes} | {len(measured)}/{len(group)} | {mean} | "
        else:
            measured = group
            mean_values = ""
        percentiles = [f"{statistics.median(r[field] for r in measured):.1f}" if measured else "n/a"
                       for field in ("p50Us", "p95Us", "p99Us")]
        lines.append(
            f"| {candidate} | {route} | {concurrency} | {mean_values}"
            f"{' | '.join(percentiles)} | {sum(r['errors'] for r in group)} |"
        )
    spreads = [
        min(r["rps"] for r in group) / statistics.median(r["rps"] for r in group)
        for group in grouped.values() if group
    ]
    lines += [
        "",
        "## Host stability",
        "",
        f"Across the {len(spreads)} cells, the slowest of {data['repetitions']} repetitions fell below 80% of its cell's "
        f"median throughput in {sum(s < 0.8 for s in spreads)} cells and below 95% in {sum(s < 0.95 for s in spreads)} cells. "
        "A wide spread indicates interference on the host during that cell; medians limit the effect of a single slow "
        "repetition but do not remove it.",
        "",
        "## Historical 10-second comparison",
        "",
        "The following figures are retained as historical context from the prior single-pass 10-second run. They are not the current five-repetition gate measurements:",
        "",
        "| Candidate | C0 c=10 | C1 c=10 | C2 c=10 | C3 c=10 |",
        "|---|---:|---:|---:|---:|",
        "| velqu | 125,185 req/s | 62,381 req/s | 60,231 req/s | 58,857 req/s |",
        "| raw-rust (prebuilt) | 95,801 req/s | 102,265 req/s | 104,399 req/s | 91,990 req/s |",
        "| raw-bun | 80,132 req/s | 97,322 req/s | 96,746 req/s | 92,672 req/s |",
        "| elysia2 AOT | 72,049 req/s | 80,810 req/s | 81,632 req/s | 48,294 req/s |",
        "",
        "## Architecture and scope",
        "",
        f"{scope}The repeated run reported {errors or 'zero'} errors across all cells. "
        "These measurements describe only this host, pinned versions, release builds, loopback HTTP/1.1, and the frozen fixture workloads. "
        "G0 remains IN_PROGRESS until the current evidence packet is regenerated from the final clean commit.",
        "",
    ]
    return "\n".join(lines)


def write_or_check(path, content, check):
    current = path.read_text() if path.exists() else None
    if check:
        if current != content:
            raise SystemExit(f"report out of date: {path.relative_to(ROOT)}")
    else:
        path.write_text(content)

check = "--check" in sys.argv
write_or_check(ROOT / "docs/reports/cold-start-report.md", cold_report(), check)
write_or_check(ROOT / "docs/reports/warm-performance-report.md", warm_report(), check)
print("benchmark reports are current" if check else "generated benchmark reports")
